//! Camera restart (maintainer's decision 2026-12-15, `docs/surveillance/04-decisions.md`
//! D-SV-RESTART; health in `docs/surveillance/01-architecture.md` §4.2).
//!
//! **By hand:** `POST cameras/{id}/restart` (`manage`) sends the camera's control protocol its
//! restart command ([`crate::drivers::reboot`]: ONVIF `SystemReboot`, ISAPI
//! `PUT /ISAPI/System/reboot`, Foscam CGI `rebootSystem`), with the stored credentials, and
//! writes an audit entry. A camera whose protocol has none ([`CameraDriver::can_restart`]),
//! without credentials or disabled is not restarted.
//!
//! **Automatic** (`Camera::auto_restart`, on by default): an enabled camera whose control
//! interface answers (its event source is subscribed) while its video stream has been missing
//! for [`MISSING_MS`] is restarted, at most once every [`EVERY_MS`] (counted from its last
//! restart, by hand or automatic, kept in the index: a restart of the plugin does not reset
//! it). A camera that is merely unreachable (the event source down too) is never restarted:
//! that is the `offline` alert's case. A stream whose failure a restart cannot fix (a refused
//! login, a stream the camera does not have) does not count as missing. A camera with no
//! stream running (recording off and nobody watching) has nothing missing.
//!
//! **After a restart** the outcome waits for the video: back → `video_back`; the camera
//! answers again but the video is still missing [`VERIFY_MS`] later → `no_video`, automatic
//! restarts pause until the video has come back once or a user restarts the camera. A refused
//! or unreachable command → `failed` (the next automatic attempt waits the [`EVERY_MS`] too).
//!
//! **Alerts** (V5 machinery, problems [`AlertProblem::CameraRestarted`] and
//! [`AlertProblem::RestartFailed`], which a rule gets by naming `camera_restarted`, the
//! default "Camera problems" rule does): one when rynas restarts a camera, one when that
//! restart failed or did not bring the video back. Restarts by hand alert nobody (the user
//! sees the outcome on the camera page, the audit has the entry).
//!
//! **No polling:** [`tick`] runs on the camera problems' watch tick (`crate::alerts::watch`)
//! and reads only RAM (health, the streams' state); the index is written only when a state
//! changes. Nothing ever logs a credential: commands go through the drivers, whose errors are
//! redacted.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use rynas_api_types::surveillance::{AlertProblem, CameraErrorCode, CameraRestart, CameraState, EventDriver, RestartOutcome};
use serde::{Deserialize, Serialize};

use crate::camera::store;
use crate::camera::supervisor::target_of;
use crate::drivers::{DriverError, now_ms};
use crate::server::Ctx;

/// The video missing this long (while the camera answers) restarts the camera.
pub const MISSING_MS: u64 = 10 * 60_000;
/// At most one automatic restart per camera in this long.
pub const EVERY_MS: u64 = 6 * 3_600_000;
/// After a restart, the video must be back this long after the camera answers again.
pub const VERIFY_MS: u64 = 10 * 60_000;

/// The timers (shorter only on a test bench: `--test-restart-timers`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timers {
    pub missing_ms: u64,
    pub every_ms: u64,
    pub verify_ms: u64,
    /// How often the camera problems' watch (and [`tick`]) looks.
    pub tick: Duration,
}

impl Default for Timers {
    fn default() -> Self {
        Self { missing_ms: MISSING_MS, every_ms: EVERY_MS, verify_ms: VERIFY_MS, tick: crate::alerts::watch::TICK }
    }
}

static TIMERS: OnceLock<Timers> = OnceLock::new();

/// The timers in force.
pub fn timers() -> Timers {
    TIMERS.get().copied().unwrap_or_default()
}

/// Test bench only: shorter timers, from `missing_s,every_s,verify_s,tick_s` (once, at the
/// start).
pub fn set_test_timers(spec: &str) -> Result<Timers, String> {
    let n: Vec<u64> = spec.split(',').map(|v| v.trim().parse::<u64>()).collect::<Result<_, _>>().map_err(|_| format!("--test-restart-timers: four numbers of seconds, not {spec:?}"))?;
    let [missing, every, verify, tick] = n[..] else { return Err(format!("--test-restart-timers: four numbers of seconds, not {spec:?}")) };
    let t = Timers { missing_ms: missing * 1000, every_ms: every * 1000, verify_ms: verify * 1000, tick: Duration::from_secs(tick.max(1)) };
    let _ = TIMERS.set(t);
    Ok(t)
}

/// A camera's restart state as the index keeps it (`camera.restart`, JSON).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stored {
    /// The last restart (shown as `Camera::restart`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<CameraRestart>,
    /// While the last one waits for the video: when the camera answered again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub back_ms: Option<u64>,
}

impl Stored {
    /// From the index's column (empty or unreadable: never restarted).
    pub fn parse(s: Option<&str>) -> Stored {
        s.and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default()
    }

    fn paused(&self) -> bool {
        self.last.as_ref().is_some_and(|l| l.auto_paused)
    }

    fn waiting(&self) -> Option<&CameraRestart> {
        self.last.as_ref().filter(|l| l.outcome == RestartOutcome::Waiting)
    }

    /// A restart sent at `at_ms`, by `user` (`None`: automatic), waiting for the video.
    pub fn sent(at_ms: u64, user: Option<&str>) -> Stored {
        let last = CameraRestart { at_ms, automatic: user.is_none(), user: user.unwrap_or_default().to_string(), outcome: RestartOutcome::Waiting, ..Default::default() };
        Stored { last: Some(last), back_ms: None }
    }
}

/// A camera as [`Detector::step`] sees it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Seen {
    pub id: u64,
    /// Automatic restart allowed now: enabled, `auto_restart` on, a protocol that can restart
    /// it, credentials delivered.
    pub auto: bool,
    /// Its control interface answers (the event source is subscribed).
    pub answers: bool,
    /// `None`: no stream of it runs; else whether its video arrives.
    pub video: Option<bool>,
    /// The stream's failure is one a restart may fix (not a refused login, not a stream the
    /// camera does not have).
    pub fixable: bool,
}

/// What [`Detector::step`] decided for a camera.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Nothing,
    /// The state changed (to be written); `alert`: one to fire.
    Save { state: Stored, alert: Option<AlertProblem> },
    /// Restart it now (automatic).
    Restart,
}

/// The automatic restart's RAM (pure: no clock, no index).
#[derive(Debug, Default)]
pub struct Detector {
    /// Since when each camera's video has been missing while it answers.
    missing: HashMap<u64, u64>,
    /// Cameras seen not answering since their last restart (the restart took them down).
    went_down: HashSet<u64>,
}

impl Detector {
    /// One camera at `now` (`stored`: its state in the index).
    pub fn step(&mut self, t: &Timers, cam: &Seen, stored: &Stored, now: u64) -> Step {
        let id = cam.id;
        let video_ok = cam.video == Some(true);
        if let Some(last) = stored.waiting() {
            self.missing.remove(&id);
            let mut s = stored.clone();
            if video_ok {
                self.went_down.remove(&id);
                if let Some(l) = s.last.as_mut() {
                    l.outcome = RestartOutcome::VideoBack;
                    l.auto_paused = false;
                }
                s.back_ms = None;
                return Step::Save { state: s, alert: None };
            }
            if !cam.answers {
                // still restarting, or unreachable (the offline alert's case)
                self.went_down.insert(id);
                return Step::Nothing;
            }
            match stored.back_ms {
                // answering again: after it was seen down, or long enough after the command
                // for it to have restarted unseen (a plugin restart in between)
                None if self.went_down.contains(&id) || now.saturating_sub(last.at_ms) >= t.verify_ms => {
                    self.went_down.remove(&id);
                    s.back_ms = Some(now);
                    Step::Save { state: s, alert: None }
                }
                // nothing runs that could show the video: wait until something does
                Some(back) if cam.video.is_some() && now.saturating_sub(back) >= t.verify_ms => {
                    let automatic = last.automatic;
                    if let Some(l) = s.last.as_mut() {
                        l.outcome = RestartOutcome::NoVideo;
                        l.auto_paused = true;
                    }
                    s.back_ms = None;
                    Step::Save { state: s, alert: automatic.then_some(AlertProblem::RestartFailed) }
                }
                _ => Step::Nothing,
            }
        } else if video_ok {
            self.missing.remove(&id);
            // the video came back after a restart that did not help: automatic restarts resume
            if stored.paused() {
                let mut s = stored.clone();
                if let Some(l) = s.last.as_mut() {
                    l.auto_paused = false;
                }
                return Step::Save { state: s, alert: None };
            }
            Step::Nothing
        } else if !(cam.auto && cam.answers && cam.video == Some(false) && cam.fixable) || stored.paused() {
            self.missing.remove(&id);
            Step::Nothing
        } else {
            let since = *self.missing.entry(id).or_insert(now);
            let spaced = stored.last.as_ref().is_none_or(|l| now.saturating_sub(l.at_ms) >= t.every_ms);
            if now.saturating_sub(since) < t.missing_ms || !spaced {
                return Step::Nothing;
            }
            self.missing.remove(&id);
            Step::Restart
        }
    }

    /// Forgets cameras that are gone.
    pub fn retain(&mut self, present: &HashSet<u64>) {
        self.missing.retain(|k, _| present.contains(k));
        self.went_down.retain(|k| present.contains(k));
    }
}

/// Why a restart was not sent or failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestartError {
    NoCamera,
    /// The camera's protocol has no restart, it is disabled, or it has no credentials.
    NotPossible(&'static str),
    /// A restart of it is being sent.
    Busy,
    /// The camera refused or could not be reached (redacted).
    Camera(DriverError),
    /// The index could not be written.
    Index(String),
}

/// The restarts' state: the index's states (read once), the detector, the commands in flight.
#[derive(Debug, Default)]
pub struct Restarts {
    states: Mutex<Option<HashMap<u64, Stored>>>,
    detector: Mutex<Detector>,
    busy: Mutex<HashSet<u64>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Restarts {
    /// Camera `id`'s state (from RAM once read).
    async fn state(&self, ctx: &Ctx, id: u64) -> Stored {
        self.load(ctx).await;
        lock(&self.states).as_ref().and_then(|m| m.get(&id).cloned()).unwrap_or_default()
    }

    async fn load(&self, ctx: &Ctx) {
        if lock(&self.states).is_some() {
            return;
        }
        match crate::server::with_db(ctx, store::restarts).await {
            Ok(m) => {
                let mut s = lock(&self.states);
                if s.is_none() {
                    *s = Some(m);
                }
            }
            Err(e) => tracing::error!("camera restarts: {}", e.2),
        }
    }

    /// Writes camera `id`'s state (index, RAM, the camera as the API shows it).
    async fn save(&self, ctx: &Ctx, id: u64, s: Stored) -> Result<(), String> {
        let kept = s.clone();
        let written = crate::server::with_db(ctx, move |c| store::set_restart(c, id, &kept)).await.map_err(|e| e.2)?;
        if written {
            ctx.registry.update(id, |e| e.camera.restart = s.last.clone());
        }
        if let Some(m) = lock(&self.states).as_mut() {
            m.insert(id, s);
        }
        Ok(())
    }
}

/// Restarts camera `id` now: by `user`, or automatically (`None`). The state is written as
/// sent before the command goes (the spacing holds even if the plugin stops meanwhile), then
/// as failed if the camera refused it.
pub async fn run(ctx: &Ctx, id: u64, user: Option<&str>) -> Result<CameraRestart, RestartError> {
    let e = ctx.registry.get(id).ok_or(RestartError::NoCamera)?;
    if !e.camera.control.can_restart() {
        return Err(RestartError::NotPossible("this camera's protocol cannot restart it"));
    }
    if !e.camera.enabled {
        return Err(RestartError::NotPossible("the camera is disabled"));
    }
    let Some(creds) = ctx.secrets.get(id) else { return Err(RestartError::NotPossible("no credentials stored for this camera")) };
    let me = &ctx.restarts;
    if !lock(&me.busy).insert(id) {
        return Err(RestartError::Busy);
    }
    me.load(ctx).await;
    let mut s = Stored::sent(now_ms(), user);
    if let Err(m) = me.save(ctx, id, s.clone()).await {
        lock(&me.busy).remove(&id);
        return Err(RestartError::Index(m));
    }
    let target = target_of(&e.camera, Some(creds));
    let sent = crate::drivers::reboot(&ctx.http, &target, e.camera.control).await;
    let who = user.map_or_else(|| "automatically".to_string(), |u| format!("by {u}"));
    if let Err(err) = &sent {
        tracing::warn!("camera {id}: restart {who} failed: {err}");
        if let Some(l) = s.last.as_mut() {
            l.outcome = RestartOutcome::Failed;
            l.message = err.to_string();
        }
        if let Err(m) = me.save(ctx, id, s.clone()).await {
            tracing::error!("camera {id}: keeping its restart: {m}");
        }
    } else {
        tracing::info!("camera {id}: restarted {who}");
    }
    lock(&me.busy).remove(&id);
    sent.map_err(RestartError::Camera)?;
    Ok(s.last.unwrap_or_default())
}

/// What the detector sees of camera `id` now (RAM only).
fn seen(ctx: &Ctx, e: &crate::camera::Entry, now: u64) -> Seen {
    let id = e.camera.id;
    let c = &e.camera;
    let has_creds = ctx.secrets.has(id);
    let auto = c.enabled && c.auto_restart && c.control.can_restart() && has_creds;
    let h = if c.enabled { ctx.registry.health(id, now) } else { None };
    let answers = h.as_ref().is_some_and(|h| h.state == CameraState::Online && h.connected && h.event_driver != EventDriver::None);
    let video = if c.enabled { ctx.pipeline.ingest.video(id) } else { None };
    let fixable = !ctx.pipeline.ingest.error(id).is_some_and(|err| {
        matches!(err.code, CameraErrorCode::BadCredentials | CameraErrorCode::NoCredentials | CameraErrorCode::LockedOut | CameraErrorCode::Unsupported | CameraErrorCode::CertificateChanged)
    });
    Seen { id, auto, answers, video, fixable }
}

/// The automatic restarts' look at every camera (on the camera problems' watch tick): RAM
/// reads; the index written only when a state changes; restarts and alerts spawned.
pub async fn tick(ctx: &Ctx, now: u64) {
    let me = ctx.restarts.clone();
    let cams = ctx.registry.list();
    // nothing to look at: no camera that may be restarted, none waiting for its video
    let anything = cams.iter().any(|e| (e.camera.enabled && e.camera.auto_restart && e.camera.control.can_restart()) || e.camera.restart.as_ref().is_some_and(|r| r.outcome == RestartOutcome::Waiting || r.auto_paused));
    if !anything {
        return;
    }
    me.load(ctx).await;
    let t = timers();
    let present: HashSet<u64> = cams.iter().map(|e| e.camera.id).collect();
    lock(&me.detector).retain(&present);
    for e in &cams {
        let id = e.camera.id;
        if lock(&me.busy).contains(&id) {
            continue;
        }
        let stored = me.state(ctx, id).await;
        let cam = seen(ctx, e, now);
        let step = lock(&me.detector).step(&t, &cam, &stored, now);
        match step {
            Step::Nothing => {}
            Step::Save { state, alert } => {
                let outcome = state.last.as_ref().map(|l| l.outcome);
                if let Err(m) = me.save(ctx, id, state).await {
                    tracing::error!("camera {id}: keeping its restart: {m}");
                    continue;
                }
                if outcome == Some(RestartOutcome::NoVideo) {
                    tracing::warn!("camera {id}: the restart did not bring its video back: automatic restarts paused");
                }
                if let Some(p) = alert {
                    ctx.alerts.problem(id, p, now);
                }
            }
            Step::Restart => {
                tracing::info!("camera {id}: it answers but its video has been missing for {} s: restarting it", t.missing_ms / 1000);
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    let at = now_ms();
                    match run(&ctx, id, None).await {
                        Ok(_) => ctx.alerts.problem(id, AlertProblem::CameraRestarted, at),
                        Err(RestartError::Camera(_)) => ctx.alerts.problem(id, AlertProblem::RestartFailed, at),
                        Err(e) => tracing::info!("camera {id}: not restarted: {e:?}"),
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use rynas_api_types::surveillance::CameraDriver;

    use super::*;

    const MIN: u64 = 60_000;
    const H: u64 = 3_600_000;

    fn t() -> Timers {
        Timers::default()
    }

    fn cam(answers: bool, video: Option<bool>) -> Seen {
        Seen { id: 1, auto: true, answers, video, fixable: true }
    }

    /// Steps `d` every 30 s from `from` to `to` with `c`, applying saves and restarts (as
    /// sent) to `s`; the steps that were not `Nothing`.
    fn run_for(d: &mut Detector, s: &mut Stored, c: Seen, from: u64, to: u64) -> Vec<(u64, Step)> {
        let mut out = Vec::new();
        let mut now = from;
        while now <= to {
            let step = d.step(&t(), &c, s, now);
            match &step {
                Step::Save { state, .. } => *s = state.clone(),
                Step::Restart => *s = Stored::sent(now, None),
                Step::Nothing => {}
            }
            if step != Step::Nothing {
                out.push((now, step));
            }
            now += 30_000;
        }
        out
    }

    fn restarts(steps: &[(u64, Step)]) -> Vec<u64> {
        steps.iter().filter(|(_, s)| *s == Step::Restart).map(|(at, _)| *at).collect()
    }

    #[test]
    fn restarts_after_ten_minutes_of_missing_video_while_it_answers() {
        let mut d = Detector::default();
        let mut s = Stored::default();
        let t0 = 100 * H;
        let steps = run_for(&mut d, &mut s, cam(true, Some(false)), t0, t0 + 10 * MIN);
        assert_eq!(restarts(&steps), vec![t0 + 10 * MIN]);
        let mut s = Stored::default();
        // a short gap with video between: the count starts over
        let mut d = Detector::default();
        assert!(run_for(&mut d, &mut s, cam(true, Some(false)), t0, t0 + 9 * MIN).is_empty());
        assert!(run_for(&mut d, &mut s, cam(true, Some(true)), t0 + 9 * MIN + 30_000, t0 + 9 * MIN + 30_000).is_empty());
        assert!(run_for(&mut d, &mut s, cam(true, Some(false)), t0 + 10 * MIN, t0 + 19 * MIN).is_empty());
    }

    #[test]
    fn never_when_unreachable_disabled_off_or_unfixable() {
        let t0 = 100 * H;
        for c in [
            cam(false, Some(false)),
            Seen { auto: false, ..cam(true, Some(false)) },
            Seen { fixable: false, ..cam(true, Some(false)) },
            cam(true, None),
        ] {
            let mut d = Detector::default();
            let mut s = Stored::default();
            assert!(run_for(&mut d, &mut s, c, t0, t0 + 24 * H).is_empty(), "{c:?}");
        }
    }

    #[test]
    fn at_most_once_every_six_hours_even_across_plugin_restarts() {
        let t0 = 100 * H;
        // the last restart, as the index kept it, an hour ago (the plugin restarted since)
        let mut s = Stored::sent(t0 - H, None);
        s.last.as_mut().unwrap().outcome = RestartOutcome::VideoBack;
        let mut d = Detector::default();
        let steps = run_for(&mut d, &mut s, cam(true, Some(false)), t0, t0 + 12 * H);
        assert_eq!(restarts(&steps), vec![t0 + 5 * H], "six hours after the last one, then paused (no video)");
        // a restart by hand counts too
        let mut s = Stored::sent(t0, Some("ann"));
        s.last.as_mut().unwrap().outcome = RestartOutcome::Failed;
        let mut d = Detector::default();
        let steps = run_for(&mut d, &mut s, cam(true, Some(false)), t0, t0 + 7 * H);
        assert_eq!(restarts(&steps), vec![t0 + 6 * H]);
        // the video comes back after each restart but goes again: one restart per six hours
        let mut s = Stored::default();
        let mut d = Detector::default();
        let mut all = Vec::new();
        let mut now = t0;
        while now < t0 + 24 * H {
            let steps = run_for(&mut d, &mut s, cam(true, Some(false)), now, now + 20 * MIN);
            all.extend(restarts(&steps));
            run_for(&mut d, &mut s, cam(true, Some(true)), now + 20 * MIN + 30_000, now + 20 * MIN + 30_000);
            now += 21 * MIN;
        }
        assert_eq!(all.len(), 4, "{all:?}");
        assert!(all.windows(2).all(|w| w[1] - w[0] >= 6 * H));
    }

    #[test]
    fn video_back_ends_the_wait() {
        let t0 = 100 * H;
        let mut s = Stored::sent(t0, None);
        let mut d = Detector::default();
        assert!(run_for(&mut d, &mut s, cam(false, Some(false)), t0, t0 + 2 * MIN).is_empty());
        let steps = run_for(&mut d, &mut s, cam(true, Some(true)), t0 + 3 * MIN, t0 + 3 * MIN);
        assert_eq!(steps.len(), 1);
        assert_eq!(s.last.as_ref().map(|l| (l.outcome, l.auto_paused)), Some((RestartOutcome::VideoBack, false)));
        assert_eq!(s.back_ms, None);
    }

    #[test]
    fn no_video_ten_minutes_after_it_answers_again_alerts_and_pauses() {
        let t0 = 100 * H;
        let mut s = Stored::sent(t0, None);
        let mut d = Detector::default();
        // still answering right after the command: not "back" yet
        assert!(run_for(&mut d, &mut s, cam(true, Some(false)), t0, t0 + MIN).is_empty());
        // down for two minutes, then it answers without video
        assert!(run_for(&mut d, &mut s, cam(false, Some(false)), t0 + 2 * MIN, t0 + 4 * MIN).is_empty());
        let back = t0 + 4 * MIN + 30_000;
        let steps = run_for(&mut d, &mut s, cam(true, Some(false)), back, back + 10 * MIN);
        let alerts: Vec<_> = steps.iter().filter_map(|(at, st)| match st {
            Step::Save { alert: Some(a), .. } => Some((*at, *a)),
            _ => None,
        }).collect();
        assert_eq!(alerts, vec![(back + 10 * MIN, AlertProblem::RestartFailed)]);
        assert_eq!(s.last.as_ref().map(|l| (l.outcome, l.auto_paused)), Some((RestartOutcome::NoVideo, true)));
        // paused: no loop, a day later still nothing
        assert!(run_for(&mut d, &mut s, cam(true, Some(false)), back + 11 * MIN, back + 24 * H).is_empty());
        // the video comes back once: restarts resume (and the spacing still holds)
        let steps = run_for(&mut d, &mut s, cam(true, Some(true)), back + 25 * H, back + 25 * H);
        assert_eq!(steps.len(), 1);
        assert!(!s.paused());
        let steps = run_for(&mut d, &mut s, cam(true, Some(false)), back + 26 * H, back + 27 * H);
        assert_eq!(restarts(&steps).len(), 1);
    }

    #[test]
    fn a_restart_by_hand_that_does_not_help_alerts_nobody() {
        let t0 = 100 * H;
        let mut s = Stored::sent(t0, Some("ann"));
        let mut d = Detector::default();
        run_for(&mut d, &mut s, cam(false, Some(false)), t0, t0 + MIN);
        let steps = run_for(&mut d, &mut s, cam(true, Some(false)), t0 + 2 * MIN, t0 + 13 * MIN);
        assert!(steps.iter().all(|(_, st)| matches!(st, Step::Save { alert: None, .. })), "{steps:?}");
        assert_eq!(s.last.as_ref().map(|l| l.outcome), Some(RestartOutcome::NoVideo));
    }

    #[test]
    fn unseen_restart_counts_as_back_after_the_verify_time() {
        // the plugin restarted between the command and the camera's return: no "down" seen
        let t0 = 100 * H;
        let mut s = Stored::sent(t0, None);
        let mut d = Detector::default();
        let steps = run_for(&mut d, &mut s, cam(true, Some(false)), t0, t0 + 20 * MIN);
        let saves: Vec<u64> = steps.iter().map(|(at, _)| *at).collect();
        assert_eq!(saves, vec![t0 + 10 * MIN, t0 + 20 * MIN]);
        assert_eq!(s.last.as_ref().map(|l| l.outcome), Some(RestartOutcome::NoVideo));
    }

    #[test]
    fn stored_state_reads_back_and_test_timers_parse() {
        let s = Stored::sent(5, Some("ann"));
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(Stored::parse(Some(&json)), s);
        assert_eq!(Stored::parse(Some("not json")), Stored::default());
        assert_eq!(Stored::parse(None), Stored::default());
        assert!(set_test_timers("1,2").is_err());
        assert!(set_test_timers("a,b,c,d").is_err());
        assert!(CameraDriver::Foscam.can_restart() && !CameraDriver::None.can_restart());
    }

    mod protocols {
        use rynas_api_types::surveillance::internal::{CameraSecret, SecretsDelivery};
        use rynas_api_types::surveillance::{CameraAddress, CameraDriver};

        use super::super::*;
        use crate::drivers::http::HttpClient;
        use crate::drivers::http::testbench::{FakeCam, PASSWORD, USER};

        async fn reboots(cam: &FakeCam) -> u64 {
            cam.ctl("").await["reboots"].as_u64().unwrap_or(0)
        }

        #[tokio::test]
        async fn each_protocol_sends_its_restart() {
            let http = HttpClient::new().unwrap();
            for (kind, control) in [("foscam", CameraDriver::Foscam), ("abus", CameraDriver::Isapi), ("onvif", CameraDriver::Onvif)] {
                let Some(cam) = FakeCam::start(kind, &[]) else { return };
                assert_eq!(reboots(&cam).await, 0);
                crate::drivers::reboot(&http, &cam.target(Some(PASSWORD)), control).await.unwrap_or_else(|e| panic!("{kind}: {e}"));
                assert_eq!(reboots(&cam).await, 1, "{kind}");
                // a wrong password: refused, the password never in the error
                let wrong = "s3cret&pwd=x";
                let e = crate::drivers::reboot(&http, &cam.target(Some(wrong)), control).await.unwrap_err();
                assert!(!e.to_string().contains("s3cret"), "{kind}: {e}");
                assert_eq!(reboots(&cam).await, 1, "{kind}");
            }
            let Some(cam) = FakeCam::start("abus", &[]) else { return };
            assert!(matches!(crate::drivers::reboot(&http, &cam.target(Some(PASSWORD)), CameraDriver::None).await, Err(DriverError::Unsupported(_))));
        }

        #[tokio::test]
        async fn a_restart_by_hand_is_kept_and_refused_when_not_possible() {
            let d = tempfile::tempdir().unwrap();
            let ctx = Ctx::new(crate::db::open(&d.path().join(crate::db::FILE)).unwrap(), "9").unwrap();
            let Some(fc) = FakeCam::start("foscam", &[]) else { return };
            let input = rynas_api_types::surveillance::CameraInput {
                name: "Gate".into(),
                enabled: true,
                address: CameraAddress { host: "127.0.0.1".into(), http_port: fc.port, ..Default::default() },
                control: CameraDriver::Foscam,
                ..Default::default()
            };
            let cam = {
                let c = ctx.db.lock().unwrap();
                let id = store::insert(&c, &input).unwrap();
                store::one(&c, id).unwrap().unwrap()
            };
            assert!(cam.auto_restart && cam.restart.is_none(), "on by default");
            let id = cam.id;
            ctx.registry.upsert(cam, None);
            assert_eq!(run(&ctx, id, Some("ann")).await, Err(RestartError::NotPossible("no credentials stored for this camera")));
            let delivery = SecretsDelivery { full: true, secrets: vec![CameraSecret { camera_id: id, username: USER.into(), password: PASSWORD.into(), updated_ms: 0 }], removed: vec![] };
            ctx.secrets.apply(delivery, &|_| true);
            let r = run(&ctx, id, Some("ann")).await.unwrap();
            assert_eq!((r.automatic, r.user.as_str(), r.outcome), (false, "ann", RestartOutcome::Waiting));
            assert_eq!(fc.ctl("").await["reboots"].as_u64(), Some(1));
            // kept in the index and shown with the camera
            let again = store::one(&ctx.db.lock().unwrap(), id).unwrap().unwrap();
            assert_eq!(again.restart.as_ref().map(|r| r.at_ms), Some(r.at_ms));
            assert_eq!(ctx.registry.get(id).unwrap().camera.restart, Some(r.clone()));
            // the camera refuses (its password changed): failed, said so
            fc.ctl("fault?mode=wrongpass").await;
            assert!(matches!(run(&ctx, id, Some("ann")).await, Err(RestartError::Camera(_))));
            assert_eq!(ctx.registry.get(id).unwrap().camera.restart.map(|r| r.outcome), Some(RestartOutcome::Failed));
            // a camera without a protocol
            ctx.registry.update(id, |e| e.camera.control = CameraDriver::None);
            assert!(matches!(run(&ctx, id, None).await, Err(RestartError::NotPossible(_))));
        }
    }
}
