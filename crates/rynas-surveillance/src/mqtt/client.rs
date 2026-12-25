//! One run of the MQTT client: a network task drives `rumqttc`'s event loop (reconnecting
//! with a back-off of 1 s doubling to 60 s), a logic task follows the cameras' signals and the
//! broker's commands. While no camera event happens nothing is published: the connection's
//! keepalive is the only traffic, and the only timer is a camera's quiet timeout while its
//! motion is on.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use rumqttc::{AsyncClient, Event, LastWill, MqttOptions, Outgoing, Packet, Publish, QoS, TlsConfiguration, Transport};
use rynas_api_types::surveillance::{EventDriver, EventKind, MqttSettings, MqttState, RecordMode};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use zeroize::Zeroizing;

use super::discovery::{Incoming, OBJECTS, Topics, event_json, last_event_json, mode_name, parse_mode, parse_trigger};
use super::{Deps, Shared};
use crate::alerts::Signal;
use crate::drivers::{NormalizedEvent, now_ms};

/// First wait after a failed connection; doubles up to [`BACKOFF_MAX`].
pub(super) const BACKOFF_MIN: Duration = Duration::from_secs(1);
pub(super) const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// A snapshot at a motion start at most this often per camera (an alert's always).
const SNAPSHOT_EVERY: Duration = Duration::from_secs(10);
/// How long after connecting configs left by deleted cameras are looked for.
const SWEEP_FOR: Duration = Duration::from_secs(5);
/// Largest message taken from the broker (discovery configs of other integrations come in
/// during the sweep) and sent (a snapshot).
const MAX_IN: usize = 1 << 20;
const MAX_OUT: usize = 16 << 20;
/// Commands from the broker (triggers, record modes) per camera and second.
const COMMANDS_PER_S: u32 = 10;
/// Longest an event whose end the camera reports keeps motion on without news (as the
/// recorder's clips): its end may be lost with the connection.
const HELD_MAX: Duration = Duration::from_secs(10 * 60);
/// How long the stop waits for `offline` to leave.
const STOP_WAIT: Duration = Duration::from_secs(3);

pub(super) enum Cmd {
    /// Cameras were added, changed or deleted: discovery follows.
    Resync,
    Stop,
}

/// A running client.
pub(super) struct Runner {
    pub cmd: mpsc::UnboundedSender<Cmd>,
    task: JoinHandle<()>,
}

impl Runner {
    /// Says `offline`, disconnects and waits for the tasks (a few seconds at most).
    pub async fn stop(self) {
        let _ = self.cmd.send(Cmd::Stop);
        let abort = self.task.abort_handle();
        if tokio::time::timeout(STOP_WAIT + Duration::from_secs(1), self.task).await.is_err() {
            abort.abort();
        }
    }
}

/// What the network task tells the logic.
enum Net {
    Up,
    Down(String),
    Msg(Publish),
}

/// Starts a client with `s` (enabled, checked) on the current runtime.
pub(super) fn start(deps: Deps, s: MqttSettings, password: Option<Zeroizing<String>>, shared: Arc<Shared>) -> Runner {
    let topics = Topics { base: s.base_topic.clone(), prefix: s.discovery_prefix.clone(), nas: deps.nas.clone() };
    let mut o = MqttOptions::new(format!("rynas-surv-{}", deps.nas), s.host.clone(), s.port);
    o.set_keep_alive(Duration::from_secs(60));
    o.set_max_packet_size(MAX_IN, MAX_OUT);
    o.set_last_will(LastWill::new(topics.status(), "offline", QoS::AtLeastOnce, true));
    if !s.username.is_empty() {
        // rumqttc keeps its own copy for the connection's life; ours is wiped on drop
        let p = password.as_ref().map_or("", |p| p.as_str());
        o.set_credentials(s.username.clone(), p);
    }
    drop(password);
    if s.tls {
        o.set_transport(Transport::tls_with_config(TlsConfiguration::Native));
    }
    // room for every camera's discovery and state at once: what does not fit is lost
    let (client, mut eventloop) = AsyncClient::new(o, 2048);
    let (net_tx, net_rx) = mpsc::channel(64);
    let (stop_tx, mut stop_rx) = watch::channel(false);
    shared.set(MqttState::Connecting, None);
    let net = tokio::spawn(async move {
        let mut backoff = BACKOFF_MIN;
        loop {
            match eventloop.poll().await {
                Ok(Event::Incoming(Packet::ConnAck(_))) => {
                    backoff = BACKOFF_MIN;
                    let _ = net_tx.send(Net::Up).await;
                }
                Ok(Event::Incoming(Packet::Publish(p))) => {
                    let _ = net_tx.send(Net::Msg(p)).await;
                }
                Ok(Event::Outgoing(Outgoing::Disconnect)) if *stop_rx.borrow() => {
                    // let the disconnect leave, then end
                    let _ = tokio::time::timeout(Duration::from_millis(500), eventloop.poll()).await;
                    break;
                }
                Ok(_) => {}
                Err(e) => {
                    if *stop_rx.borrow() {
                        break;
                    }
                    let _ = net_tx.send(Net::Down(e.to_string())).await;
                    tokio::select! {
                        _ = tokio::time::sleep(backoff) => {}
                        _ = stop_rx.changed() => break,
                    }
                    backoff = (backoff * 2).min(BACKOFF_MAX);
                }
            }
        }
    });
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let signals = (deps.subscribe)();
    let logic = Logic { deps, s, topics, client, shared, connected: false, cams: HashMap::new(), announced: HashMap::new(), sweep_until: None };
    let task = tokio::spawn(logic.run(net_rx, cmd_rx, signals, net, stop_tx));
    Runner { cmd: cmd_tx, task }
}

/// A camera's state as published.
#[derive(Default)]
struct Cam {
    on: bool,
    kind: EventKind,
    /// Kinds on until the camera reports their end, with when to give up on it ([`HELD_MAX`]).
    held: Vec<(EventKind, Instant)>,
    /// The quiet timeout of the pulses (no end from their source).
    quiet: Option<Instant>,
    last_snapshot: Option<Instant>,
    /// Commands (triggers, record modes): the second's start and the count in it.
    commands: (Option<Instant>, u32),
}

impl Cam {
    /// When something of it runs out.
    fn ends_at(&self) -> Option<Instant> {
        self.held.iter().map(|h| h.1).chain(self.quiet).min()
    }

    /// Drops what ran out by `now`; whether the motion ends with it.
    fn ran_out(&mut self, now: Instant) -> bool {
        self.held.retain(|h| h.1 > now);
        self.quiet = self.quiet.filter(|q| *q > now);
        self.on && self.ends_at().is_none()
    }
}

/// What a camera's discovery says (sent again when it changes).
#[derive(PartialEq, Eq, Clone)]
struct Announced {
    name: String,
    vendor: String,
    model: String,
    firmware: String,
    mode: RecordMode,
}

struct Logic {
    deps: Deps,
    s: MqttSettings,
    topics: Topics,
    client: AsyncClient,
    shared: Arc<Shared>,
    connected: bool,
    cams: HashMap<u64, Cam>,
    announced: HashMap<u64, Announced>,
    sweep_until: Option<Instant>,
}

impl Logic {
    async fn run(
        mut self,
        mut net_rx: mpsc::Receiver<Net>,
        mut cmd_rx: mpsc::UnboundedReceiver<Cmd>,
        mut signals: broadcast::Receiver<Signal>,
        net: JoinHandle<()>,
        stop_tx: watch::Sender<bool>,
    ) {
        let mut signals_open = true;
        loop {
            let next = self.cams.values().filter_map(Cam::ends_at).chain(self.sweep_until).min();
            tokio::select! {
                n = net_rx.recv() => match n {
                    Some(Net::Up) => self.connected_now(),
                    Some(Net::Down(e)) => {
                        self.connected = false;
                        self.shared.set(MqttState::Error, Some(e));
                    }
                    Some(Net::Msg(p)) => self.incoming(p),
                    None => break,
                },
                s = signals.recv(), if signals_open => match s {
                    Ok(sig) => self.signal(sig),
                    Err(broadcast::error::RecvError::Lagged(n)) => tracing::debug!("mqtt: {n} camera signals skipped"),
                    Err(broadcast::error::RecvError::Closed) => signals_open = false,
                },
                c = cmd_rx.recv() => match c {
                    Some(Cmd::Resync) => self.resync(),
                    Some(Cmd::Stop) | None => break,
                },
                _ = async { tokio::time::sleep_until(next.unwrap_or_else(Instant::now)).await }, if next.is_some() => self.expire(),
            }
        }
        if self.connected {
            self.publish(self.topics.status(), true, "offline");
        }
        let _ = stop_tx.send(true);
        let _ = self.client.try_disconnect();
        let abort = net.abort_handle();
        if tokio::time::timeout(STOP_WAIT, net).await.is_err() {
            abort.abort();
        }
        self.shared.set(MqttState::Off, None);
    }

    fn publish(&self, topic: String, retain: bool, payload: impl Into<Vec<u8>>) {
        if self.client.try_publish(topic, QoS::AtLeastOnce, retain, payload).is_ok() {
            self.shared.count();
        }
    }

    /// Connected (again): online, subscriptions, every camera's discovery and state.
    fn connected_now(&mut self) {
        self.connected = true;
        self.shared.set(MqttState::Connected, None);
        tracing::info!("mqtt: connected to the broker");
        self.publish(self.topics.status(), true, "online");
        for t in self.topics.commands() {
            let _ = self.client.try_subscribe(t, QoS::AtLeastOnce);
        }
        if self.s.discovery {
            let _ = self.client.try_subscribe(self.topics.sweep(), QoS::AtLeastOnce);
            self.sweep_until = Some(Instant::now() + SWEEP_FOR);
        }
        self.announced.clear();
        self.resync();
        let states: Vec<(u64, bool)> = self.cams.iter().map(|(id, c)| (*id, c.on)).collect();
        for (id, on) in states {
            self.publish(self.topics.of(id, "motion"), true, if on { "ON" } else { "OFF" });
        }
    }

    /// Discovery and record mode of cameras new or changed since the last; deleted cameras'
    /// configs and states emptied.
    fn resync(&mut self) {
        if !self.connected {
            return;
        }
        let entries = self.deps.registry.list();
        // nothing reports the end of a disabled camera's motion
        for e in entries.iter().filter(|e| !e.camera.enabled) {
            self.motion_off(e.camera.id, None, now_ms());
        }
        let present: HashSet<u64> = entries.iter().map(|e| e.camera.id).collect();
        for e in entries {
            let c = &e.camera;
            let now = Announced { name: c.name.clone(), vendor: c.vendor.clone(), model: c.model.clone(), firmware: c.firmware.clone(), mode: c.effective.record_mode };
            if self.announced.get(&c.id) == Some(&now) {
                continue;
            }
            let first = !self.announced.contains_key(&c.id);
            if self.s.discovery {
                for (topic, body) in self.topics.configs(c, self.deps.version) {
                    self.publish(topic, true, body);
                }
            }
            self.publish(self.topics.of(c.id, "record_mode"), true, mode_name(now.mode));
            if first && !self.cams.contains_key(&c.id) {
                self.publish(self.topics.of(c.id, "motion"), true, "OFF");
                self.cams.insert(c.id, Cam::default());
            }
            self.announced.insert(c.id, now);
        }
        let gone: Vec<u64> = self.announced.keys().chain(self.cams.keys()).filter(|id| !present.contains(id)).copied().collect::<HashSet<_>>().into_iter().collect();
        for id in gone {
            self.forget(id);
        }
    }

    /// A deleted camera: its configs and retained states emptied.
    fn forget(&mut self, id: u64) {
        self.announced.remove(&id);
        self.cams.remove(&id);
        if self.s.discovery {
            for (component, object) in OBJECTS {
                self.publish(self.topics.config(component, id, object), true, Vec::new());
            }
        }
        for what in ["motion", "snapshot", "record_mode", "last_event"] {
            self.publish(self.topics.of(id, what), true, Vec::new());
        }
        tracing::info!("mqtt: camera {id} removed from discovery");
    }

    fn signal(&mut self, sig: Signal) {
        match sig {
            Signal::Motion { camera, kind, active, held, at_ms } => {
                if self.connected && !self.announced.contains_key(&camera) {
                    // a camera added since: its discovery first
                    self.resync();
                }
                let Some(entry) = self.deps.registry.get(camera) else { return };
                let cam = self.cams.entry(camera).or_default();
                let now = Instant::now();
                if held {
                    cam.held.retain(|h| h.0 != kind);
                }
                if active {
                    // events whose end is reported hold the motion until then; the others
                    // pulse, and end after the camera's quiet time without pulses
                    if held {
                        cam.held.push((kind, now + HELD_MAX));
                    } else {
                        cam.quiet = Some(now + Duration::from_secs(u64::from(entry.camera.effective.quiet_timeout_s.max(1))));
                    }
                    if cam.on {
                        return;
                    }
                    cam.on = true;
                    cam.kind = kind;
                    let snap = self.s.snapshots && cam.last_snapshot.is_none_or(|t| t.elapsed() >= SNAPSHOT_EVERY);
                    if snap {
                        cam.last_snapshot = Some(Instant::now());
                    }
                    if !self.connected {
                        return;
                    }
                    self.publish(self.topics.of(camera, "motion"), true, "ON");
                    self.publish(self.topics.of(camera, "event"), false, event_json(camera, kind, true, at_ms));
                    self.publish(self.topics.of(camera, "last_event"), true, last_event_json(kind, at_ms));
                    if snap {
                        self.snapshot(camera);
                    }
                } else {
                    if !held {
                        cam.quiet = None;
                    }
                    if cam.ends_at().is_none() {
                        self.motion_off(camera, Some(kind), at_ms);
                    }
                }
            }
            Signal::Alert(rec) => {
                // a camera problem's alert has no picture (the camera is unreachable or not recording)
                if rec.problem.is_none() && self.s.snapshots && self.connected && self.deps.registry.contains(rec.camera_id) {
                    if let Some(c) = self.cams.get_mut(&rec.camera_id) {
                        c.last_snapshot = Some(Instant::now());
                    }
                    self.snapshot(rec.camera_id);
                }
            }
        }
    }

    fn motion_off(&mut self, camera: u64, kind: Option<EventKind>, at_ms: u64) {
        let Some(cam) = self.cams.get_mut(&camera) else { return };
        cam.held.clear();
        cam.quiet = None;
        if !cam.on {
            return;
        }
        cam.on = false;
        let kind = kind.unwrap_or(cam.kind);
        if self.connected {
            self.publish(self.topics.of(camera, "motion"), true, "OFF");
            self.publish(self.topics.of(camera, "event"), false, event_json(camera, kind, false, at_ms));
        }
    }

    /// Quiet timeouts reached; the sweep's end.
    fn expire(&mut self) {
        let now = Instant::now();
        let due: Vec<u64> = self.cams.iter_mut().filter_map(|(id, c)| c.ran_out(now).then_some(*id)).collect();
        for id in due {
            self.motion_off(id, None, now_ms());
        }
        if self.sweep_until.is_some_and(|d| d <= now) {
            self.sweep_until = None;
            let _ = self.client.try_unsubscribe(self.topics.sweep());
        }
    }

    /// Takes a snapshot of `camera` and publishes it (retained), off the loop.
    fn snapshot(&self, camera: u64) {
        let (snap, client, shared, topic) = (self.deps.snapshot.clone(), self.client.clone(), self.shared.clone(), self.topics.of(camera, "snapshot"));
        tokio::spawn(async move {
            if let Some(jpeg) = snap(camera).await
                && client.try_publish(topic, QoS::AtLeastOnce, true, jpeg.as_slice().to_vec()).is_ok()
            {
                shared.count();
            }
        });
    }

    fn incoming(&mut self, p: Publish) {
        match self.topics.parse(&p.topic) {
            Incoming::SetMode(id) => self.set_mode(id, &p.payload),
            Incoming::Trigger(id) => self.trigger(id, &p.payload),
            Incoming::Config { camera, ours } => {
                // during the sweep: configs of deleted cameras, or of objects no longer made
                if self.sweep_until.is_some() && !p.payload.is_empty() && (!ours || !self.deps.registry.contains(camera)) {
                    tracing::info!("mqtt: removing a stale discovery config of camera {camera}");
                    self.publish(p.topic.clone(), true, Vec::new());
                }
            }
            Incoming::Other => {}
        }
    }

    /// `<base>/<id>/record_mode/set`: the camera's override changed as `PUT cameras/{id}` does.
    fn set_mode(&mut self, id: u64, payload: &[u8]) {
        // anyone on the broker may send these: refused ones are not worth a log line each
        let Some(mode) = parse_mode(payload) else {
            tracing::debug!("mqtt: camera {id}: a record mode command with an unknown value was ignored");
            return;
        };
        if !self.deps.registry.contains(id) {
            tracing::debug!("mqtt: a record mode command for an unknown camera {id} was ignored");
            return;
        }
        if !self.admit(id) {
            return;
        }
        let (deps, client, shared, topic) = (self.deps.clone(), self.client.clone(), self.shared.clone(), self.topics.of(id, "record_mode"));
        tokio::spawn(async move {
            match super::set_record_mode(&deps, id, mode).await {
                Ok(Some(now)) => {
                    tracing::info!("camera {id}: record mode set to {} over MQTT", mode_name(mode));
                    if client.try_publish(topic, QoS::AtLeastOnce, true, mode_name(now)).is_ok() {
                        shared.count();
                    }
                }
                Ok(None) => {}
                Err(e) => tracing::error!("camera {id}: record mode over MQTT: {e}"),
            }
        });
    }

    /// Whether one more command for camera `id` fits in its second ([`COMMANDS_PER_S`]).
    fn admit(&mut self, id: u64) -> bool {
        let cam = self.cams.entry(id).or_default();
        let now = Instant::now();
        match cam.commands.0 {
            Some(t) if now.duration_since(t) < Duration::from_secs(1) => {
                if cam.commands.1 >= COMMANDS_PER_S {
                    return false;
                }
                cam.commands.1 += 1;
            }
            _ => cam.commands = (Some(now), 1),
        }
        true
    }

    /// `<base>/<id>/trigger`: a manual event through the pipeline (enabled cameras, at most
    /// [`COMMANDS_PER_S`] commands a second).
    fn trigger(&mut self, id: u64, payload: &[u8]) {
        let Some(active) = parse_trigger(payload) else {
            tracing::debug!("mqtt: camera {id}: a trigger with an unknown value was ignored");
            return;
        };
        if !self.deps.registry.get(id).is_some_and(|e| e.camera.enabled) {
            return;
        }
        if !self.admit(id) {
            return;
        }
        let ev = NormalizedEvent { camera: id, kind: EventKind::Manual, active, topic: "mqtt".into(), raw: String::new(), received_at_ms: now_ms(), camera_time: None, pulse: false };
        self.deps.pipeline.event(id, EventDriver::HttpPush, &ev);
    }
}
