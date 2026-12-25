//! ONVIF events: the topic table (`research/cameras-and-events.md` §4.2) and the PullPoint
//! subscription loop.
//!
//! **Owner: work package B.**
//!
//! One subscription per camera: `CreatePullPointSubscription` (termination PT600S), long-poll
//! `PullMessages` (PT60S, limit 100, cut so that `Renew` happens at half the granted
//! termination), events normalized with the NAS receive time. As Home Assistant's onvif
//! integration (`homeassistant/components/onvif/event_manager.py`) and onvif-zeep-async
//! (`onvif/managers.py`) do it:
//! - any SOAP fault on a pull or a renew means the subscription is gone (camera restarted):
//!   subscribe again at once (one that may still exist is unsubscribed first);
//! - a closed connection on an idle long poll is normal for some cameras: pull again at once;
//!   further transport errors back off (1 s → 60 s) and keep the subscription (the camera keeps
//!   the queued messages) until three failures in a row give it up;
//! - a camera that cuts the relative termination gets absolute times;
//! - refused logins and a lock-out are reported but never end the source: the shared login
//!   gate of `http.rs` keeps the camera unasked until its next allowed try;
//! - a stop during `CreatePullPointSubscription` waits for its answer, so that pull point is
//!   unsubscribed too;
//! - `Initialized` messages (sent on every subscribe and renew) are delivered like changes: they
//!   carry the current state.
//!
//! On stop the subscription is always unsubscribed: cameras have few pull points (10 on the
//! ABUS) and ONVIF cannot list them.

use std::time::{Duration, Instant};

use rynas_api_types::surveillance::EventKind;
use tokio::sync::watch;

use super::soap::{self, Node};
use super::{OnvifError, Session};
use crate::drivers::http::{HttpClient, LoginUse};
use crate::drivers::{CameraTarget, DriverError, EventSink, NormalizedEvent, now_ms};

const ACT_CREATE: &str = "http://www.onvif.org/ver10/events/wsdl/EventPortType/CreatePullPointSubscriptionRequest";
const ACT_PULL: &str = "http://www.onvif.org/ver10/events/wsdl/PullPointSubscription/PullMessagesRequest";
const ACT_RENEW: &str = "http://docs.oasis-open.org/wsn/bw-2/SubscriptionManager/RenewRequest";
const ACT_UNSUBSCRIBE: &str = "http://docs.oasis-open.org/wsn/bw-2/SubscriptionManager/UnsubscribeRequest";
const MESSAGE_LIMIT: u32 = 100;
/// Failures in a row on one subscription before it is given up for a new one.
const SUB_FAILURES: u32 = 3;

/// Timings of the subscription (shorter in tests).
#[derive(Debug, Clone)]
pub(super) struct Tuning {
    /// Asked termination of a subscription and of each renew, seconds. Ten minutes as Home
    /// Assistant (`homeassistant/components/onvif/event_manager.py` `SUBSCRIPTION_TIME`): short
    /// enough that a pull point we could not unsubscribe frees itself soon (ONVIF cannot list
    /// subscriptions), long enough not to renew often (some cameras, Tapo above all, misbehave).
    pub termination_s: u64,
    /// A granted termination shorter than this counts as this long when planning the renew
    /// (onvif-zeep-async `onvif/managers.py` `MINIMUM_SUBSCRIPTION_SECONDS`: no re-subscribe
    /// storm on cameras answering odd times).
    pub min_granted_s: u64,
    /// Longest `PullMessages` wait, seconds (PT60S, limit 100: Home Assistant's
    /// `PULLPOINT_POLL_TIME`, `PULLPOINT_MESSAGE_LIMIT`).
    pub pull_s: u64,
    /// Pause after a pull that came back empty long before its timeout (a camera that does not
    /// long-poll would be asked in a loop; Home Assistant waits `PULLPOINT_COOLDOWN_TIME`
    /// 0.75 s between pulls).
    pub cooldown: Duration,
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    /// Time allowed to `Unsubscribe` on the way out.
    pub unsubscribe_budget: Duration,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning {
            termination_s: 600,
            min_granted_s: 60,
            pull_s: 60,
            cooldown: Duration::from_millis(750),
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            unsubscribe_budget: Duration::from_secs(3),
        }
    }
}

// --- topics ------------------------------------------------------------------------------------

/// Topic path fragments (lower case, prefixes removed) → kind and the data items holding the
/// state, most specific first. Topics and items as the mature parsers read them:
/// openvideolibs/onvif-parsers (Apache-2.0, used by Home Assistant's onvif integration)
/// `src/onvif_parsers/parsers/{uncategorized,hikvision,foscam,tapo,ajax}.py`; Axis VMD from
/// `docs/surveillance/research/cameras-and-events.md` §4.2.
const TOPICS: &[(&str, EventKind, &[&str])] = &[
    ("cellmotiondetector/motion", EventKind::Motion, &["IsMotion"]),
    ("videosource/motionalarm", EventKind::Motion, &["State"]),
    // values "1" or "true" (onvif-parsers uncategorized.py)
    ("motionregiondetector/motion", EventKind::Motion, &["State", "IsMotion"]),
    // Ajax PIR (ajax.py)
    ("pirmotiondetector", EventKind::Pir, &[]),
    // no state: an event per crossing (uncategorized.py)
    ("linedetector/crossed", EventKind::Line, &[]),
    ("linecrossdetector/linecross", EventKind::Line, &["IsLineCross"]),
    ("fielddetector/objectsinside", EventKind::Field, &["IsInside"]),
    ("tamperdetector/tamper", EventKind::Tamper, &["IsTamper"]),
    ("videosource/globalscenechange", EventKind::Tamper, &["State"]),
    ("videosource/imagetooblurry", EventKind::Tamper, &["State"]),
    ("videosource/imagetoodark", EventKind::Tamper, &["State"]),
    ("videosource/imagetoobright", EventKind::Tamper, &["State"]),
    ("trigger/digitalinput", EventKind::Io, &["LogicalState"]),
    // Hikvision alarm input `tns1:Device/Trigger/tnshik:AlarmIn` (hikvision.py)
    ("trigger/alarmin", EventKind::Io, &["State"]),
    ("/vmd/", EventKind::Motion, &["active", "State"]),
];

/// Tapo sends its smart events under `RuleEngine/CellMotionDetector/<X>` and names the kind in
/// the data item (onvif-parsers tapo.py): read by item name when no topic above matched.
const DATA_ITEMS: &[(&[&str], EventKind)] = &[
    (&["IsMotion"], EventKind::Motion),
    (&["IsLineCross"], EventKind::Line),
    (&["IsIntrusion"], EventKind::Field),
    (&["IsInside"], EventKind::Field),
    (&["IsTamper"], EventKind::Tamper),
];

/// `tns1:RuleEngine/CellMotionDetector/Motion//.` → `RuleEngine/CellMotionDetector/Motion`.
pub(super) fn topic_path(topic: &str) -> String {
    let t = topic.trim().trim_end_matches(['.', '/']);
    t.split('/').filter(|s| !s.is_empty()).map(soap::local).collect::<Vec<_>>().join("/")
}

/// The kind of a topic path and the data items that carry its state; `data` (the message's
/// items, may be empty) decides for topics the table does not know. Other topics with
/// "motion" in their path (Foscam `Device/Trigger/MotionDetector`, onvif-parsers foscam.py)
/// are motion.
pub(super) fn classify(path: &str, data: &[(String, String)]) -> (EventKind, &'static [&'static str]) {
    let p = format!("/{}/", path.to_ascii_lowercase());
    if let Some((_, k, items)) = TOPICS.iter().find(|(frag, _, _)| p.contains(frag)) {
        return (*k, items);
    }
    if let Some((items, k)) = DATA_ITEMS.iter().find(|(items, _)| data.iter().any(|(n, _)| n.eq_ignore_ascii_case(items[0]))) {
        return (*k, items);
    }
    if p.contains("motion") {
        return (EventKind::Motion, &["IsMotion", "State"]);
    }
    (EventKind::Other, &[])
}

fn rank(k: EventKind) -> u8 {
    match k {
        EventKind::Motion => 0,
        EventKind::Pir => 1,
        EventKind::Line => 2,
        EventKind::Field => 3,
        EventKind::Tamper => 4,
        EventKind::Io => 5,
        EventKind::VideoLoss => 6,
        EventKind::Other | EventKind::Manual => 7,
    }
}

/// The kinds a `GetEventPropertiesResponse` topic set offers (elements marked `topic="true"`,
/// their path made of the element names).
pub(super) fn topic_kinds(resp: &Node) -> Vec<EventKind> {
    fn walk(n: &Node, path: &str, out: &mut Vec<EventKind>) {
        for c in &n.children {
            if c.name == "MessageDescription" {
                continue;
            }
            let p = if path.is_empty() { c.name.clone() } else { format!("{path}/{}", c.name) };
            if c.attr("topic").is_some_and(|v| v.eq_ignore_ascii_case("true")) {
                out.push(classify(&p, &[]).0);
            }
            walk(c, &p, out);
        }
    }
    let mut out = Vec::new();
    if let Some(set) = resp.find("TopicSet") {
        walk(set, "", &mut out);
    }
    out.sort_by_key(|k| rank(*k));
    out.dedup();
    out
}

fn parse_bool(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "active" | "on" | "yes" => Some(true),
        "false" | "0" | "inactive" | "off" | "no" => Some(false),
        _ => None,
    }
}

/// The state of a message: the topic's own data items first, then any boolean-looking item;
/// `None` (line crossing, counters) is a pulse.
fn state(data: &[(String, String)], wanted: &[&str]) -> Option<bool> {
    wanted
        .iter()
        .find_map(|w| data.iter().find(|(k, _)| k.eq_ignore_ascii_case(w)).and_then(|(_, v)| parse_bool(v)))
        .or_else(|| data.iter().find_map(|(_, v)| parse_bool(v)))
}

fn simple_items(n: Option<&Node>) -> Vec<(String, String)> {
    n.map(|d| d.children_named("SimpleItem").filter_map(|i| Some((i.attr("Name")?.to_string(), i.attr("Value").unwrap_or("").to_string()))).collect()).unwrap_or_default()
}

/// The notifications of a `PullMessagesResponse` (or a `Notify`), `Deleted` properties skipped.
pub(super) fn notifications(resp: &Node, camera: u64, received_at_ms: u64) -> Vec<NormalizedEvent> {
    let mut msgs = Vec::new();
    resp.find_all("NotificationMessage", &mut msgs);
    let mut out = Vec::new();
    for m in msgs {
        let topic = m.child("Topic").map_or("", |t| t.text.as_str());
        let Some(wrapper) = m.child("Message") else { continue };
        let msg = wrapper.child("Message").unwrap_or(wrapper);
        let op = msg.attr("PropertyOperation").unwrap_or("");
        if op.eq_ignore_ascii_case("Deleted") {
            continue;
        }
        let source = simple_items(msg.child("Source"));
        let data = simple_items(msg.child("Data"));
        let (kind, wanted) = classify(&topic_path(topic), &data);
        let list = |items: &[(String, String)]| items.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(",");
        let camera_time = msg.attr("UtcTime").map(str::to_string);
        let raw = format!(
            "{topic}{}{} source[{}] data[{}]",
            if op.is_empty() { String::new() } else { format!(" {op}") },
            camera_time.as_deref().map(|t| format!(" {t}")).unwrap_or_default(),
            list(&source),
            list(&data)
        );
        let state = state(&data, wanted);
        out.push(NormalizedEvent { camera, kind, active: state.unwrap_or(true), topic: topic.to_string(), raw, received_at_ms, camera_time, pulse: state.is_none() });
    }
    out
}

// --- subscription ------------------------------------------------------------------------------

/// A live pull point: its URL on the typed host, the reference parameters to echo, when to
/// renew, and how the camera wants termination times.
#[derive(Debug, Clone)]
struct Sub {
    url: String,
    refs: String,
    renew_at: Instant,
    renew_unsupported: bool,
    /// The camera ignored the relative `PT…S` termination: send absolute times (camera clock).
    absolute: bool,
}

/// `CurrentTime` and `TerminationTime` of an answer (camera clock, ms).
fn times(r: &Node) -> (Option<i64>, Option<i64>) {
    let t = |name: &str| r.find(name).and_then(|n| soap::parse_datetime(&n.text));
    (t("CurrentTime"), t("TerminationTime"))
}

/// When to renew: at half the granted termination, which counts as at least
/// [`Tuning::min_granted_s`].
fn renew_at(r: &Node, tune: &Tuning) -> Instant {
    let granted = match times(r) {
        (Some(c), Some(t)) if t > c => (t - c) as u64,
        _ => tune.termination_s * 1000,
    };
    Instant::now() + Duration::from_millis(granted.max(tune.min_granted_s * 1000) / 2)
}

/// A camera granting less than half of the asked relative termination does not understand
/// relative times (onvif-zeep-async `onvif/client.py` `_has_broken_relative_timestamps`, then
/// `get_next_termination_time` sends an absolute one).
pub(super) fn broken_relative(r: &Node, tune: &Tuning) -> bool {
    match times(r) {
        (Some(c), Some(t)) => ((t - c).unsigned_abs()) < tune.termination_s * 1000 / 2,
        _ => false,
    }
}

fn ended(r: &Node) -> bool {
    matches!(times(r), (Some(c), Some(t)) if t <= c)
}

impl Session<'_> {
    fn termination(&self, sub_absolute: bool, tune: &Tuning) -> String {
        if sub_absolute {
            soap::format_datetime(now_ms() as i64 + self.offset_ms + tune.termination_s as i64 * 1000)
        } else {
            format!("PT{}S", tune.termination_s)
        }
    }

    async fn create_pull_point(&mut self, events_path: &str, tune: &Tuning) -> Result<Sub, OnvifError> {
        let url = self.url(events_path);
        let headers = soap::addressing(ACT_CREATE, &url, "");
        let body = format!(
            "<tev:CreatePullPointSubscription><tev:InitialTerminationTime>{}</tev:InitialTerminationTime></tev:CreatePullPointSubscription>",
            self.termination(false, tune)
        );
        let r = self.call(&url, &headers, &body, self.auth(), None).await?;
        let reference = r.find("SubscriptionReference").ok_or_else(|| DriverError::Protocol("no SubscriptionReference".into()))?;
        let address = reference.text_at(&["Address"]).ok_or_else(|| DriverError::Protocol("no subscription address".into()))?;
        let mut refs = String::new();
        if let Some(rp) = reference.child("ReferenceParameters") {
            for c in &rp.children {
                c.to_xml(&mut refs);
            }
        }
        let absolute = broken_relative(&r, tune);
        // a camera that cut the asked time gets its termination fixed by an absolute renew now
        let renew_at = if absolute { Instant::now() } else { renew_at(&r, tune) };
        Ok(Sub { url: self.url(address), refs, renew_at, renew_unsupported: false, absolute })
    }

    async fn renew(&mut self, sub: &mut Sub, tune: &Tuning) -> Result<(), OnvifError> {
        let headers = soap::addressing(ACT_RENEW, &sub.url, &sub.refs);
        let body = format!("<wsnt:Renew><wsnt:TerminationTime>{}</wsnt:TerminationTime></wsnt:Renew>", self.termination(sub.absolute, tune));
        let url = sub.url.clone();
        let r = self.call(&url, &headers, &body, self.auth(), None).await?;
        sub.renew_at = renew_at(&r, tune);
        Ok(())
    }

    /// One long poll: the events and whether the camera says the subscription has ended.
    async fn pull(&mut self, sub: &Sub, wait_s: u64, camera: u64) -> Result<(Vec<NormalizedEvent>, bool), OnvifError> {
        let headers = soap::addressing(ACT_PULL, &sub.url, &sub.refs);
        let body = format!("<tev:PullMessages><tev:Timeout>PT{wait_s}S</tev:Timeout><tev:MessageLimit>{MESSAGE_LIMIT}</tev:MessageLimit></tev:PullMessages>");
        let url = sub.url.clone();
        let r = self.call(&url, &headers, &body, self.auth(), Some(Duration::from_secs(wait_s + 10))).await?;
        Ok((notifications(&r, camera, now_ms()), ended(&r)))
    }

    async fn unsubscribe(&mut self, sub: &Sub) -> Result<(), OnvifError> {
        let headers = soap::addressing(ACT_UNSUBSCRIBE, &sub.url, &sub.refs);
        let url = sub.url.clone();
        self.call(&url, &headers, "<wsnt:Unsubscribe/>", self.auth(), None).await.map(|_| ())
    }
}

fn alive(sink: &EventSink) {
    let now = now_ms();
    sink.status.send_modify(|s| {
        s.subscribed = true;
        s.last_alive_ms = Some(now);
        s.down_since_ms = None;
        s.error = None;
    });
}

fn down(sink: &EventSink, e: &DriverError) {
    let now = now_ms();
    sink.status.send_modify(|s| {
        s.subscribed = false;
        if s.down_since_ms.is_none() {
            s.down_since_ms = Some(s.last_alive_ms.unwrap_or(now));
        }
        s.error = Some(e.to_api());
    });
}

/// What one step decided besides delivering.
enum Next {
    /// Pull again at once.
    Go,
    /// Wait a little first (a pull that came back empty at once).
    Cooldown,
}

/// The loop's state for one camera.
struct Puller<'a> {
    s: Session<'a>,
    sub: Option<Sub>,
    events_path: Option<String>,
    camera: u64,
    tune: Tuning,
    failures: u32,
    gone_in_row: u32,
    backoff: Duration,
}

impl Puller<'_> {
    /// Before subscribing: the clock offset and the event service's path.
    async fn prepare(&mut self) -> Result<String, OnvifError> {
        // while backing off or locked out the camera is not asked at all
        self.s.http.login_gate(self.s.target, LoginUse::OnvifToken)?;
        self.s.measure_clock().await?;
        if let Some(p) = &self.events_path {
            return Ok(p.clone());
        }
        let svc = self.s.services().await?;
        let p = svc.events.ok_or_else(|| DriverError::Unsupported("the camera has no ONVIF event service".into()))?;
        self.events_path = Some(p.clone());
        Ok(p)
    }

    /// `CreatePullPointSubscription`; never cut by a stop (the pull point it makes must be
    /// unsubscribed on the way out).
    async fn create(&mut self, path: &str, sink: &EventSink) -> Result<Next, OnvifError> {
        let sub = self.s.create_pull_point(path, &self.tune).await?;
        self.sub = Some(sub);
        alive(sink);
        Ok(Next::Go)
    }

    /// Renews when due, pulls once and delivers.
    async fn step(&mut self, sink: &EventSink) -> Result<Next, OnvifError> {
        let Some(sub) = self.sub.as_mut() else { return Ok(Next::Go) };
        if !sub.renew_unsupported && Instant::now() >= sub.renew_at {
            match self.s.renew(sub, &self.tune).await {
                Ok(()) => alive(sink),
                Err(OnvifError::Fault(f)) if f.is_unsupported() => sub.renew_unsupported = true,
                Err(e) => return Err(e),
            }
        }
        let until_renew = if sub.renew_unsupported { self.tune.pull_s } else { sub.renew_at.saturating_duration_since(Instant::now()).as_secs() };
        let wait = until_renew.clamp(1, self.tune.pull_s.max(1));
        let started = Instant::now();
        let (events, ended) = self.s.pull(sub, wait, self.camera).await?;
        alive(sink);
        self.failures = 0;
        self.gone_in_row = 0;
        self.backoff = self.tune.backoff_min;
        let quick_empty = events.is_empty() && started.elapsed() < Duration::from_secs(wait) / 4;
        for e in events {
            if sink.events.try_send(e).is_err() {
                tracing::warn!("camera {}: event channel full, an ONVIF event was dropped", self.camera);
            }
        }
        if ended {
            self.sub = None;
        }
        Ok(if quick_empty { Next::Cooldown } else { Next::Go })
    }

    fn next_backoff(&mut self) -> Duration {
        let d = self.backoff;
        self.backoff = (self.backoff * 2).min(self.tune.backoff_max);
        d
    }

    /// What to report (`None`: nothing worth reporting) and how long to wait, or the error
    /// that ends the source.
    async fn on_error(&mut self, e: OnvifError) -> Result<(Option<DriverError>, Duration), DriverError> {
        let creds = self.s.creds();
        match e {
            OnvifError::Fault(f) if f.is_unsupported() && self.sub.is_none() => Err(OnvifError::Fault(f).into_driver(creds)),
            OnvifError::Fault(f) => {
                // Home Assistant treats any fault on PullMessages as a camera restart: the
                // subscription is no longer valid (event_manager.py `_pull_messages`). One that
                // may still exist on the camera is unsubscribed first (no leaked pull points).
                if let Some(sub) = self.sub.take()
                    && !f.is_unknown_resource()
                {
                    let _ = tokio::time::timeout(self.tune.unsubscribe_budget, self.s.unsubscribe(&sub)).await;
                }
                self.gone_in_row += 1;
                let wait = if self.gone_in_row == 1 { Duration::ZERO } else { self.next_backoff() };
                Ok((Some(OnvifError::Fault(f).into_driver(creds)), wait))
            }
            OnvifError::Driver(e @ (DriverError::Unsupported(_) | DriverError::NoCredentials | DriverError::NotImplemented(_))) => Err(e),
            // refused or locked out: not the end. The shared login gate (http.rs) answers
            // `LockedOut` without asking the camera until its next allowed try (one per
            // `LOCKED_RETRY`), so retrying on the back-off costs the camera nothing; as isapi.rs's
            // AlertStream does.
            OnvifError::Driver(e @ (DriverError::BadCredentials | DriverError::LockedOut)) => Ok((Some(e), self.next_backoff())),
            OnvifError::Driver(other) => {
                self.failures += 1;
                // a camera may close an idle long poll: normal for some (event_manager.py,
                // ServerDisconnectedError), so the first one only pulls again
                if self.failures == 1 && self.sub.is_some() {
                    return Ok((None, Duration::ZERO));
                }
                if self.failures >= SUB_FAILURES
                    && let Some(sub) = self.sub.take()
                {
                    let _ = tokio::time::timeout(self.tune.unsubscribe_budget, self.s.unsubscribe(&sub)).await;
                }
                Ok((Some(other), self.next_backoff()))
            }
        }
    }
}

/// Sleeps `wait` unless told to stop; `false` when the source must end.
async fn pause(wait: Duration, stop: &mut watch::Receiver<bool>) -> bool {
    if wait.is_zero() {
        return true;
    }
    tokio::select! {
        _ = tokio::time::sleep(wait) => true,
        changed = stop.changed() => changed.is_ok() && !*stop.borrow(),
    }
}

/// The PullPoint source of one camera (see the module doc).
pub(super) async fn run(target: &CameraTarget, sink: &EventSink, mut stop: watch::Receiver<bool>, tune: Tuning) -> Result<(), DriverError> {
    let http = HttpClient::new()?;
    let backoff = tune.backoff_min;
    let mut p = Puller { s: Session::new(&http, target), sub: None, events_path: None, camera: target.camera_id.unwrap_or(0), tune, failures: 0, gone_in_row: 0, backoff };
    let result = loop {
        if *stop.borrow_and_update() {
            break Ok(());
        }
        let r = if p.sub.is_none() {
            // the clock and the service path may be cut by a stop; the create is not
            let prepared = tokio::select! {
                r = p.prepare() => r,
                changed = stop.changed() => {
                    if changed.is_err() {
                        break Ok(());
                    }
                    continue;
                }
            };
            match prepared {
                Ok(path) => p.create(&path, sink).await,
                Err(e) => Err(e),
            }
        } else {
            tokio::select! {
                r = p.step(sink) => r,
                changed = stop.changed() => {
                    if changed.is_err() {
                        break Ok(());
                    }
                    continue;
                }
            }
        };
        let wait = match r {
            Ok(Next::Go) => Duration::ZERO,
            Ok(Next::Cooldown) => p.tune.cooldown,
            Err(e) => match p.on_error(e).await {
                Err(fatal) => {
                    down(sink, &fatal);
                    break Err(fatal);
                }
                Ok((reported, wait)) => {
                    if let Some(reported) = reported {
                        tracing::debug!("camera {}: ONVIF events: {reported}", p.camera);
                        down(sink, &reported);
                    }
                    wait
                }
            },
        };
        if !pause(wait, &mut stop).await {
            break Ok(());
        }
    };
    if let Some(sub) = p.sub.take() {
        let _ = tokio::time::timeout(p.tune.unsubscribe_budget, p.s.unsubscribe(&sub)).await;
    }
    sink.status.send_modify(|s| s.subscribed = false);
    result
}
