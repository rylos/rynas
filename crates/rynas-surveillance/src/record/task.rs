//! One camera's recorder task (async): subscribed to the camera's [`StreamHub`] (its
//! prebuffer, then every live frame), it keeps its own GOP-aligned ring of the frames (the same
//! `Arc`s as the hub's prebuffer: no copy), runs the [`Machine`] on the camera's events,
//! manual recordings and timers (RAM only), and hands the frames of open clips to the writer
//! thread. Clip rows go straight to the index thread.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rynas_api_types::surveillance::{CameraErrorCode, ClipCause, EventKind, RecorderState, Settings, StreamRole};
use tokio::sync::{broadcast, mpsc, oneshot};

use super::Shared;
use super::index::IMsg;
use super::machine::{Act, Cfg, Machine, Manual};
use super::writer::WCmd;
use crate::drivers::now_ms;
use crate::ingest::{HubItem, PREBUFFER_MAX_BYTES, StreamHub};
use crate::media::{Frame, TICKS_PER_MS};

/// What the recorder tells a camera task.
#[derive(Debug)]
pub(crate) enum Ctl {
    /// `held`: the source reports the event's end (a state), see `Machine::event_with`.
    Event { kind: EventKind, active: bool, at_ms: u64, held: bool },
    Settings(Settings),
    ManualStart { user: String, until_ms: Option<u64>, reply: oneshot::Sender<Result<(Manual, Option<u64>), String>> },
    ManualSet { until_ms: Option<u64> },
    ManualStop,
    /// Close the clip now and end (detach, replaced).
    Stop,
    /// Close the clip now, end, then answer.
    Shutdown(oneshot::Sender<()>),
}

/// The open clip as the task knows it.
struct Clip {
    key: u64,
    writer: mpsc::Sender<WCmd>,
    triggers: u32,
    kinds: Vec<EventKind>,
    by_user: Option<String>,
    rec_start_known: bool,
    /// The last frame sent to the writer.
    last_90k: Option<u64>,
    /// Pulses sent to the index (at most [`MAX_PULSES`]).
    pulses: u32,
}

/// Most activity pulses kept per clip (a camera stuck sending events fills no table).
pub(crate) const MAX_PULSES: u32 = 5000;

impl Clip {
    /// One camera event at `t_ms` into the index's density rows.
    fn pulse(&mut self, sh: &Shared, t_ms: u64, kind: EventKind) {
        if self.pulses < MAX_PULSES {
            self.pulses += 1;
            let _ = sh.index().send(IMsg::Pulse { key: self.key, t_ms, kind });
        }
    }
}

/// The task's own prebuffer: whole GOPs, oldest first.
#[derive(Default)]
struct Ring {
    gops: VecDeque<Vec<Arc<Frame>>>,
    bytes: usize,
}

impl Ring {
    fn push(&mut self, f: Arc<Frame>, keep_90k: u64) {
        if f.key {
            self.gops.push_back(Vec::new());
        }
        let Some(g) = self.gops.back_mut() else { return };
        self.bytes += f.len();
        g.push(f);
        let newest = g.last().map_or(0, |f| f.time_90k);
        while self.gops.len() >= 2 {
            let covered = newest.saturating_sub(self.gops[1][0].time_90k) >= keep_90k;
            if !covered && self.bytes <= PREBUFFER_MAX_BYTES {
                break;
            }
            if let Some(g) = self.gops.pop_front() {
                self.bytes -= g.iter().map(|f| f.len()).sum::<usize>();
            }
        }
        // one GOP alone over the limit (no key frame for a long time): dropped whole, as the
        // hub does; kept again from the next key frame
        if self.bytes > PREBUFFER_MAX_BYTES {
            self.clear();
        }
    }

    fn clear(&mut self) {
        self.gops.clear();
        self.bytes = 0;
    }

    /// The frames to write for a trigger at `target_90k` (trigger − pre-roll): from the last
    /// key frame at or before it (else the first key frame), only frames after `after_90k`.
    fn from(&self, target_90k: u64, after_90k: Option<u64>) -> Vec<Arc<Frame>> {
        let ok = |t: u64| after_90k.is_none_or(|a| t > a);
        let starts: Vec<usize> = (0..self.gops.len()).filter(|&i| ok(self.gops[i][0].time_90k)).collect();
        let Some(&first) = starts.first() else { return Vec::new() };
        let pick = starts.iter().rev().find(|&&i| self.gops[i][0].time_90k <= target_90k).copied().unwrap_or(first);
        self.gops.iter().skip(pick).flatten().cloned().collect()
    }
}

struct Task {
    cam: u64,
    role: StreamRole,
    settings: Settings,
    m: Machine,
    ring: Ring,
    clip: Option<Clip>,
    /// Frames wait for a key frame (after a loss, a resume without one in the ring).
    need_key: bool,
    gap_next: bool,
    /// When a clip last could not be opened ([`OPEN_RETRY`]).
    failed: Option<Instant>,
    /// The last look at the clocks ([`Task::check_clock`]).
    clocks: (Instant, u64),
    sh: Arc<Shared>,
}

/// While something holds the recording but its clip could not be opened (no folder yet, its
/// volume missing, the camera at its own limit), it is tried again this often.
const OPEN_RETRY: Duration = if cfg!(test) { Duration::from_millis(100) } else { Duration::from_secs(10) };

/// A difference between the NAS clock and the time that passed above this is a clock that was
/// set, not one being slewed (ms).
const CLOCK_STEP_MS: u64 = 2000;

/// The camera task's body.
pub(crate) async fn run(cam: u64, hub: Arc<StreamHub>, settings: Settings, mut ctl: mpsc::UnboundedReceiver<Ctl>, sh: Arc<Shared>) {
    let (pre, mut rx) = hub.subscribe();
    let mut t = Task { cam, role: hub.role, m: Machine::new(Cfg::of(&settings)), settings, ring: Ring::default(), clip: None, need_key: false, gap_next: false, failed: None, clocks: (Instant::now(), now_ms()), sh };
    let keep = t.keep_90k();
    for f in pre {
        t.ring.push(f, keep);
    }
    let now = now_ms();
    let acts = t.m.start(now);
    t.apply(acts, now).await;
    t.publish();
    let mut hub_open = true;
    loop {
        let wait = t.m.deadline().map(|d| Duration::from_millis(d.saturating_sub(now_ms())));
        tokio::select! {
            item = rx.recv(), if hub_open => match item {
                Ok(HubItem::Frame(f)) => t.frame(f).await,
                Ok(HubItem::Lost { .. }) => t.lost().await,
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!("camera {cam}: recorder fell behind by {n} frames (slow disk?): a gap in the recording");
                    t.lost().await;
                }
                Err(broadcast::error::RecvError::Closed) => hub_open = false,
            },
            c = ctl.recv() => match c {
                None | Some(Ctl::Stop) => {
                    t.close_now().await;
                    break;
                }
                Some(Ctl::Shutdown(reply)) => {
                    t.close_now().await;
                    let _ = reply.send(());
                    break;
                }
                Some(c) => t.control(c).await,
            },
            _ = async { match wait { Some(w) => tokio::time::sleep(w).await, None => std::future::pending().await } } => {
                t.check_clock();
                let now = now_ms();
                let acts = t.m.tick(now);
                t.apply(acts, now).await;
            }
        }
        t.publish();
    }
    t.sh.status.lock().unwrap_or_else(|e| e.into_inner()).remove(&cam);
}

impl Task {
    fn keep_90k(&self) -> u64 {
        // the pre-roll counts back from the event's receive time, which may lie before the
        // newest frame's time: the ring keeps the hub's slack too
        self.m.cfg().pre_ms * TICKS_PER_MS + u64::from(crate::ingest::PREBUFFER_SLACK_S) * crate::media::TICKS_PER_S
    }

    /// The task's state into the recorder's RAM status.
    fn publish(&self) {
        let mut st = self.sh.status.lock().unwrap_or_else(|e| e.into_inner());
        let s = st.entry(self.cam).or_default();
        let state = self.m.state();
        if state != RecorderState::Idle && s.state == RecorderState::Idle {
            s.since_ms = Some(now_ms());
        }
        if !self.m.writing() {
            s.since_ms = None;
        }
        s.state = state;
        s.clip_key = self.clip.as_ref().map(|c| c.key);
        s.manual = self.m.manual().cloned();
    }

    /// When the NAS clock was set, the machine's times move with it: a post-roll or a quiet
    /// timeout would last hours, or end at once.
    fn check_clock(&mut self) {
        let (at, ms) = std::mem::replace(&mut self.clocks, (Instant::now(), now_ms()));
        let passed = self.clocks.0.saturating_duration_since(at).as_millis() as i64;
        let step = self.clocks.1 as i64 - ms as i64 - passed;
        if step.unsigned_abs() > CLOCK_STEP_MS {
            self.m.shift(step);
        }
    }

    async fn control(&mut self, c: Ctl) {
        self.check_clock();
        let now = now_ms();
        match c {
            Ctl::Event { kind, active, at_ms, held } => {
                let acts = self.m.event_with(at_ms.min(now), kind, active, held);
                self.apply(acts, now).await;
            }
            Ctl::Settings(s) => {
                let acts = self.m.set_cfg(now, Cfg::of(&s));
                self.settings = s;
                self.apply(acts, now).await;
            }
            Ctl::ManualStart { user, until_ms, reply } => {
                if let Err(e) = self.sh.storage.check_folder(self.settings.folder_id) {
                    let _ = reply.send(Err(e));
                    return;
                }
                if self.sh.common.is_stopped(self.cam) {
                    let _ = reply.send(Err("the camera reached its own retention limit: delete or unlock recordings, or raise the limit".into()));
                    return;
                }
                let acts = self.m.manual_start(now, &user, until_ms);
                self.apply(acts, now).await;
                let m = self.m.manual().cloned().unwrap_or(Manual { by_user: user, started_ms: now, until_ms });
                let r = match &self.clip {
                    Some(c) => Ok((m, Some(c.key))),
                    None => Err(self.sh.common.errors.lock().unwrap_or_else(|e| e.into_inner()).get(&self.cam).map_or_else(|| "the recording could not start".to_string(), |e| e.message.clone())),
                };
                // refused: it must not start by itself later
                if r.is_err()
                    && let Some(acts) = self.m.manual_stop(now)
                {
                    self.apply(acts, now).await;
                }
                let _ = reply.send(r);
            }
            Ctl::ManualSet { until_ms } => {
                if let Some(acts) = self.m.manual_set_until(now, until_ms) {
                    self.apply(acts, now).await;
                }
            }
            Ctl::ManualStop => {
                if let Some(acts) = self.m.manual_stop(now) {
                    self.apply(acts, now).await;
                }
            }
            Ctl::Stop | Ctl::Shutdown(_) => {}
        }
    }

    async fn close_now(&mut self) {
        let now = now_ms();
        let acts = self.m.close_now(now);
        self.apply(acts, now).await;
    }

    async fn frame(&mut self, f: Arc<Frame>) {
        self.check_clock();
        let keep = self.keep_90k();
        self.ring.push(f.clone(), keep);
        if !self.m.writing() {
            return;
        }
        if f.key && self.m.on_key(now_ms()) {
            // continuous: this key frame starts the next clip, the old one ends right before it
            let now = now_ms();
            if let Some(c) = self.clip.take() {
                let _ = c.writer.send(WCmd::CloseFile { camera_id: self.cam, clip: c.key, end_90k: Some(f.time_90k) }).await;
                let _ = c.writer.send(WCmd::EndClip { camera_id: self.cam, clip: c.key, end_ms: now }).await;
            }
            self.open_clip(ClipCause::Continuous, EventKind::Other, None, now, vec![f.clone()]).await;
            return;
        }
        if f.key {
            let back = self.clip.as_ref().and_then(|c| c.last_90k).filter(|l| f.time_90k + crate::ingest::rtsp::DRIFT_MAX_90K < *l);
            let missing = self.clip.is_none() && self.m.state() == RecorderState::Recording && self.failed.is_none_or(|t| t.elapsed() >= OPEN_RETRY);
            if let Some(last) = back
                && let Some(c) = self.clip.take()
            {
                // the clock was set back: a clip never goes back in time, so this one ends (the
                // frames would be dropped until the clock is there again)
                let _ = c.writer.send(WCmd::EndClip { camera_id: self.cam, clip: c.key, end_ms: last / TICKS_PER_MS }).await;
            }
            if back.is_some() || missing {
                let now = now_ms();
                let (cause, kind, by_user) = self.m.cause();
                self.m.reopened(now);
                self.open_clip(cause, kind, by_user, now, vec![f.clone()]).await;
                return;
            }
        }
        self.send(f).await;
    }

    async fn lost(&mut self) {
        self.ring.clear();
        if let Some(c) = &self.clip
            && self.m.writing()
        {
            let _ = c.writer.send(WCmd::CloseFile { camera_id: self.cam, clip: c.key, end_90k: None }).await;
        }
        self.need_key = true;
        self.gap_next = true;
    }

    /// A frame of the open clip to the writer.
    async fn send(&mut self, f: Arc<Frame>) {
        let Some(c) = &mut self.clip else { return };
        if c.last_90k.is_some_and(|l| f.time_90k <= l) {
            return;
        }
        if self.need_key {
            if !f.key {
                return;
            }
            self.need_key = false;
        }
        let gap = std::mem::take(&mut self.gap_next);
        c.last_90k = Some(f.time_90k);
        let first = !c.rec_start_known;
        c.rec_start_known = true;
        let file_s = self.settings.max_clip_s;
        let _ = c.writer.send(WCmd::Frame { camera_id: self.cam, role: self.role, clip: c.key, frame: f.clone(), gap, file_s }).await;
        if first {
            let _ = self.sh.index().send(IMsg::ClipUpdate { key: c.key, triggers: c.triggers, kinds: c.kinds.clone(), by_user: c.by_user.clone(), rec_start_ms: Some(f.time_90k / TICKS_PER_MS) });
        }
    }

    async fn open_clip(&mut self, cause: ClipCause, kind: EventKind, by_user: Option<String>, trigger_ms: u64, frames: Vec<Arc<Frame>>) {
        // until it is open
        self.failed = Some(Instant::now());
        if self.sh.common.is_stopped(self.cam) {
            // at its own limit with `stop`: no clip (retention set the error)
            return;
        }
        // the folder of the camera's settings now: a clip stays in the folder it began in
        let writer = match self.sh.writer(self.settings.folder_id) {
            Ok(w) => w,
            Err(e) => {
                self.sh.common.set_error(self.cam, CameraErrorCode::NoStorage, e);
                return;
            }
        };
        let key = self.sh.next_key();
        let (triggers, kinds) = if cause == ClipCause::Event { (1, vec![kind]) } else { (0, Vec::new()) };
        let rec_start_ms = frames.first().map(|f| f.time_90k / TICKS_PER_MS);
        let _ = self.sh.index().send(IMsg::ClipOpen {
            key,
            camera_id: self.cam,
            cause,
            kind,
            by_user: by_user.clone(),
            start_ms: trigger_ms,
            triggers,
            kinds: kinds.clone(),
            rec_start_ms,
        });
        let mut clip = Clip { key, writer, triggers, kinds, by_user, rec_start_known: rec_start_ms.is_some(), last_90k: None, pulses: 0 };
        if cause == ClipCause::Event {
            clip.pulse(&self.sh, trigger_ms, kind);
        }
        self.clip = Some(clip);
        self.failed = None;
        self.need_key = frames.is_empty();
        self.gap_next = false;
        for f in frames {
            self.send(f).await;
        }
    }

    async fn apply(&mut self, acts: Vec<Act>, now: u64) {
        let pre_90k = self.m.cfg().pre_ms * TICKS_PER_MS;
        for a in acts {
            match a {
                Act::Open { cause, kind, by_user, trigger_ms } => {
                    let frames = self.ring.from((trigger_ms * TICKS_PER_MS).saturating_sub(pre_90k), None);
                    self.open_clip(cause, kind, by_user, trigger_ms, frames).await;
                }
                Act::Resume { trigger_ms } => {
                    let Some(c) = &self.clip else { continue };
                    let frames = self.ring.from((trigger_ms * TICKS_PER_MS).saturating_sub(pre_90k), c.last_90k);
                    self.gap_next = true;
                    self.need_key = frames.is_empty();
                    for f in frames {
                        self.send(f).await;
                    }
                }
                Act::Count { kind } => {
                    let Some(c) = &mut self.clip else { continue };
                    c.triggers += 1;
                    if !c.kinds.contains(&kind) {
                        c.kinds.push(kind);
                    }
                    let _ = self.sh.index().send(IMsg::ClipUpdate { key: c.key, triggers: c.triggers, kinds: c.kinds.clone(), by_user: c.by_user.clone(), rec_start_ms: None });
                    c.pulse(&self.sh, now, kind);
                }
                Act::ManualOn { by_user } => {
                    let Some(c) = &mut self.clip else { continue };
                    if c.by_user.is_none() {
                        c.by_user = Some(by_user);
                        let _ = self.sh.index().send(IMsg::ClipUpdate { key: c.key, triggers: c.triggers, kinds: c.kinds.clone(), by_user: c.by_user.clone(), rec_start_ms: None });
                    }
                }
                Act::Stop => {
                    if let Some(c) = &self.clip {
                        let _ = c.writer.send(WCmd::CloseFile { camera_id: self.cam, clip: c.key, end_90k: None }).await;
                    }
                }
                Act::Close { end_ms } => {
                    if let Some(c) = self.clip.take() {
                        let _ = c.writer.send(WCmd::EndClip { camera_id: self.cam, clip: c.key, end_ms }).await;
                        let mut st = self.sh.status.lock().unwrap_or_else(|e| e.into_inner());
                        st.entry(self.cam).or_default().last_end_ms = Some(now);
                    }
                    self.need_key = false;
                    self.gap_next = false;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::tests::{frame, params};

    #[test]
    fn the_ring_gives_the_pre_roll_from_a_key_frame() {
        let p = params();
        let mut r = Ring::default();
        // 25 fps, GOP 2 s, 20 s, pre-roll 5 s
        for n in 0..500 {
            r.push(frame(&p, 0, n, 50), 5 * 90_000);
        }
        let newest = 499 * 3600;
        let all = r.from(0, None);
        assert!(all[0].key && newest - all[0].time_90k < 7 * 90_000 + 3600, "{}", all[0].time_90k);
        // trigger at the newest frame, pre 5 s: the last key at or before newest − 5 s
        let pre = r.from(newest - 5 * 90_000, None);
        assert!(pre[0].key && pre[0].time_90k <= newest - 5 * 90_000 && newest - 5 * 90_000 - pre[0].time_90k < 2 * 90_000);
        // never before a previous file's end
        let after = r.from(newest - 5 * 90_000, Some(newest - 3 * 90_000));
        assert!(after[0].key && after[0].time_90k > newest - 3 * 90_000);
        assert!(r.from(0, Some(newest)).is_empty());
    }

    #[test]
    fn the_ring_never_grows_past_its_limit_without_key_frames() {
        let p = params();
        let mut r = Ring::default();
        let big = |n: u64, key: bool| Arc::new(Frame { time_90k: n * 3600, key, data: bytes::Bytes::from(vec![0u8; 1 << 20]), params: p.clone() });
        r.push(big(0, true), 5 * 90_000);
        for n in 1..100 {
            r.push(big(n, false), 5 * 90_000);
            assert!(r.bytes <= PREBUFFER_MAX_BYTES && r.gops.iter().flatten().map(|f| f.len()).sum::<usize>() == r.bytes, "frame {n}");
        }
        r.push(big(100, true), 5 * 90_000);
        assert_eq!(r.from(0, None).len(), 1);
    }
}
