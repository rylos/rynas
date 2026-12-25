//! The recording state machine of one camera (`docs/surveillance/01-architecture.md` §4.3,
//! `v2-work-packages.md` package R), pure: every input carries the time (Unix ms, NAS clock),
//! the answer is a list of [`Act`]s for the camera task, and [`Machine::deadline`] says when
//! [`Machine::tick`] must be called next (a timer in RAM; nothing here touches a disk).
//!
//! `Idle → Recording` on a trigger (an active event, a manual recording, continuous mode) →
//! `PostRoll` when nothing holds the window any more (every event ended or stayed quiet for
//! `quiet_timeout_s`, the manual recording ended, continuous mode off) → after `post_s` the
//! file closes but the clip stays mergeable for `merge_gap_s` (`Merge`): a trigger then
//! records into the **same** clip again ([`Act::Resume`]); otherwise the clip is finalised
//! ([`Act::Close`]). Continuous mode keeps one clip and rotates it every `max_clip_s` at a key
//! frame ([`Machine::on_key`]).

use rynas_api_types::surveillance::{ClipCause, EventKind, RecordMode, RecorderState, Settings};

/// Longest a held event (from a source that reports its end, [`Machine::event_with`]) holds a
/// clip without any news: its end may have been lost with the connection.
pub(crate) const HELD_MAX_MS: u64 = 10 * 60 * 1000;

/// The settings the machine uses, in ms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cfg {
    pub pre_ms: u64,
    pub post_ms: u64,
    pub quiet_ms: u64,
    pub merge_ms: u64,
    pub max_clip_ms: u64,
    pub continuous: bool,
}

impl Cfg {
    pub(crate) fn of(s: &Settings) -> Self {
        Self {
            pre_ms: u64::from(s.pre_s) * 1000,
            post_ms: u64::from(s.post_s) * 1000,
            // a quiet timeout of 0 would end every pulse at once: at least 1 s
            quiet_ms: u64::from(s.quiet_timeout_s.max(1)) * 1000,
            merge_ms: u64::from(s.merge_gap_s) * 1000,
            max_clip_ms: u64::from(s.max_clip_s.max(1)) * 1000,
            continuous: s.record_mode == RecordMode::Continuous,
        }
    }
}

/// A manual recording that runs (D-SV-MANUAL).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Manual {
    pub by_user: String,
    pub started_ms: u64,
    pub until_ms: Option<u64>,
}

/// What the camera task must do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Act {
    /// A new clip: write from the prebuffer's last key frame at or before `trigger_ms` − pre,
    /// then the live frames.
    Open { cause: ClipCause, kind: EventKind, by_user: Option<String>, trigger_ms: u64 },
    /// The mergeable clip records again: a new file (gap before), pre-roll from the prebuffer
    /// but never before the previous file's end.
    Resume { trigger_ms: u64 },
    /// One more camera event merged into the open clip.
    Count { kind: EventKind },
    /// A manual recording by this user runs on the open clip.
    ManualOn { by_user: String },
    /// The post-roll is over: the file closes, nothing more is written (the clip may merge).
    Stop,
    /// The clip is over; `end_ms`: the last trigger's end.
    Close { end_ms: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum St {
    Idle,
    Recording,
    PostRoll { until: u64 },
    Merge { until: u64 },
}

/// One camera's recording windows.
#[derive(Debug)]
pub(crate) struct Machine {
    cfg: Cfg,
    st: St,
    /// Event kinds active now (started, not ended, pulsed within the quiet timeout).
    active: Vec<EventKind>,
    last_pulse: u64,
    /// Event kinds of a source that reports their end (a state: polled, ONVIF): held until
    /// that end, with the time of their last report; [`HELD_MAX_MS`] without one ends them
    /// (an end lost with the connection).
    held_kinds: Vec<(EventKind, u64)>,
    manual: Option<Manual>,
    /// When the clip (continuous: the current piece) opened.
    clip_since: u64,
    /// The last trigger's end in this clip.
    trig_end: Option<u64>,
}

impl Machine {
    pub(crate) fn new(cfg: Cfg) -> Self {
        Self { cfg, st: St::Idle, active: Vec::new(), last_pulse: 0, held_kinds: Vec::new(), manual: None, clip_since: 0, trig_end: None }
    }

    /// The first call after the camera task starts (continuous mode opens a clip at once).
    pub(crate) fn start(&mut self, now: u64) -> Vec<Act> {
        let mut out = Vec::new();
        self.step(now, &mut out);
        out
    }

    pub(crate) fn state(&self) -> RecorderState {
        match self.st {
            St::Recording => RecorderState::Recording,
            St::PostRoll { .. } => RecorderState::PostRoll,
            St::Idle | St::Merge { .. } => RecorderState::Idle,
        }
    }

    /// Frames are written now.
    pub(crate) fn writing(&self) -> bool {
        matches!(self.st, St::Recording | St::PostRoll { .. })
    }

    /// A clip is open (writing, or mergeable).
    #[cfg(test)]
    pub(crate) fn has_clip(&self) -> bool {
        self.st != St::Idle
    }

    pub(crate) fn manual(&self) -> Option<&Manual> {
        self.manual.as_ref()
    }

    pub(crate) fn cfg(&self) -> Cfg {
        self.cfg
    }

    /// When [`Machine::tick`] must run next (`None`: only inputs change anything).
    pub(crate) fn deadline(&self) -> Option<u64> {
        match self.st {
            St::Idle => None,
            St::PostRoll { until } | St::Merge { until } => Some(until),
            St::Recording => {
                let quiet = (!self.active.is_empty()).then(|| self.last_pulse + self.cfg.quiet_ms);
                let manual = self.manual.as_ref().and_then(|m| m.until_ms);
                let held = self.held_kinds.iter().map(|(_, at)| at + HELD_MAX_MS).min();
                [quiet, manual, held].into_iter().flatten().min()
            }
        }
    }

    pub(crate) fn tick(&mut self, now: u64) -> Vec<Act> {
        let mut out = Vec::new();
        self.step(now, &mut out);
        out
    }

    /// A camera event: `active` = start or pulse, else its end. Without an end it stops
    /// holding the clip after the quiet timeout (pulse sources).
    #[cfg(test)]
    pub(crate) fn event(&mut self, now: u64, kind: EventKind, active: bool) -> Vec<Act> {
        self.event_with(now, kind, active, false)
    }

    /// A camera event; `held`: its source reports the end (a state), so it holds the clip
    /// until that end (at most [`HELD_MAX_MS`] without news), not only the quiet timeout.
    pub(crate) fn event_with(&mut self, now: u64, kind: EventKind, active: bool, held: bool) -> Vec<Act> {
        let mut out = Vec::new();
        // expire what went quiet before this event counts
        self.step(now, &mut out);
        if held {
            if active {
                let new = !self.held_kinds.iter().any(|(k, _)| *k == kind) && !self.active.contains(&kind);
                self.held_kinds.retain(|(k, _)| *k != kind);
                self.held_kinds.push((kind, now));
                let opened = self.trigger(now, ClipCause::Event, kind, None, &mut out);
                if !opened && new {
                    out.push(Act::Count { kind });
                }
            } else if self.held_kinds.iter().any(|(k, _)| *k == kind) {
                self.held_kinds.retain(|(k, _)| *k != kind);
                self.trig_end = Some(self.trig_end.map_or(now, |e| e.max(now)));
            }
            self.step(now, &mut out);
            return out;
        }
        if active {
            let new = !self.active.contains(&kind) && !self.held_kinds.iter().any(|(k, _)| *k == kind);
            if !self.active.contains(&kind) {
                self.active.push(kind);
            }
            self.last_pulse = now;
            let opened = self.trigger(now, ClipCause::Event, kind, None, &mut out);
            if !opened && new {
                out.push(Act::Count { kind });
            }
        } else if self.active.contains(&kind) {
            self.active.retain(|k| *k != kind);
            self.trig_end = Some(now);
        }
        self.step(now, &mut out);
        out
    }

    /// A manual recording starts (or replaces the running one).
    pub(crate) fn manual_start(&mut self, now: u64, by_user: &str, until_ms: Option<u64>) -> Vec<Act> {
        let mut out = Vec::new();
        self.step(now, &mut out);
        self.manual = Some(Manual { by_user: by_user.to_string(), started_ms: now, until_ms });
        let opened = self.trigger(now, ClipCause::Manual, EventKind::Other, Some(by_user.to_string()), &mut out);
        if !opened {
            out.push(Act::ManualOn { by_user: by_user.to_string() });
        }
        self.step(now, &mut out);
        out
    }

    /// Moves the running manual recording's end; `None` when none runs.
    pub(crate) fn manual_set_until(&mut self, now: u64, until_ms: Option<u64>) -> Option<Vec<Act>> {
        self.manual.as_mut()?.until_ms = until_ms;
        let mut out = Vec::new();
        self.step(now, &mut out);
        Some(out)
    }

    /// Stops the running manual recording; `None` when none runs.
    pub(crate) fn manual_stop(&mut self, now: u64) -> Option<Vec<Act>> {
        self.manual.take()?;
        self.trig_end = Some(now);
        let mut out = Vec::new();
        self.step(now, &mut out);
        Some(out)
    }

    /// New settings (continuous mode on or off, other durations from now on).
    pub(crate) fn set_cfg(&mut self, now: u64, cfg: Cfg) -> Vec<Act> {
        let was = self.cfg.continuous;
        self.cfg = cfg;
        let mut out = Vec::new();
        if was && !cfg.continuous && self.st == St::Recording {
            self.trig_end = Some(now);
        }
        self.step(now, &mut out);
        out
    }

    /// What holds the recording now: for a clip that could not be opened when it started, or
    /// that ends because the clock was set back.
    pub(crate) fn cause(&self) -> (ClipCause, EventKind, Option<String>) {
        if self.cfg.continuous {
            return (ClipCause::Continuous, EventKind::Other, None);
        }
        match &self.manual {
            Some(m) => (ClipCause::Manual, EventKind::Other, Some(m.by_user.clone())),
            None => {
                let kind = self.active.first().copied().or_else(|| self.held_kinds.first().map(|(k, _)| *k));
                (ClipCause::Event, kind.unwrap_or(EventKind::Other), None)
            }
        }
    }

    /// The caller opened a new clip in place of the current one (or of the one missing).
    pub(crate) fn reopened(&mut self, now: u64) {
        self.clip_since = now;
        self.trig_end = None;
    }

    /// The clock was set by `step_ms`: the running timeouts move with it. The end of a manual
    /// recording stays: it is a time of day the user chose.
    pub(crate) fn shift(&mut self, step_ms: i64) {
        let mv = |t: &mut u64| *t = t.saturating_add_signed(step_ms);
        mv(&mut self.last_pulse);
        mv(&mut self.clip_since);
        for (_, at) in &mut self.held_kinds {
            mv(at);
        }
        if let St::PostRoll { until } | St::Merge { until } = &mut self.st {
            mv(until);
        }
    }

    /// A key frame arrived while writing: `true` when continuous mode rotates the clip here
    /// (the old clip closes, a new one starts with this frame; the caller does both).
    pub(crate) fn on_key(&mut self, now: u64) -> bool {
        if self.cfg.continuous && self.st == St::Recording && now.saturating_sub(self.clip_since) >= self.cfg.max_clip_ms {
            self.reopened(now);
            true
        } else {
            false
        }
    }

    /// Closes everything at once (detach, shutdown): no post-roll, no merge.
    pub(crate) fn close_now(&mut self, now: u64) -> Vec<Act> {
        let mut out = Vec::new();
        match self.st {
            St::Idle => {}
            St::Recording | St::PostRoll { .. } => {
                out.push(Act::Stop);
                out.push(Act::Close { end_ms: self.trig_end.unwrap_or(now) });
            }
            St::Merge { .. } => out.push(Act::Close { end_ms: self.trig_end.unwrap_or(now) }),
        }
        self.st = St::Idle;
        self.active.clear();
        self.held_kinds.clear();
        self.manual = None;
        out
    }

    /// A trigger: opens a clip from idle, extends a post-roll, resumes a mergeable clip.
    /// `true` when it opened a new clip.
    fn trigger(&mut self, now: u64, cause: ClipCause, kind: EventKind, by_user: Option<String>, out: &mut Vec<Act>) -> bool {
        match self.st {
            St::Idle => {
                out.push(Act::Open { cause, kind, by_user, trigger_ms: now });
                self.st = St::Recording;
                self.clip_since = now;
                self.trig_end = None;
                true
            }
            St::Recording => false,
            St::PostRoll { .. } => {
                self.st = St::Recording;
                false
            }
            St::Merge { .. } => {
                out.push(Act::Resume { trigger_ms: now });
                self.st = St::Recording;
                false
            }
        }
    }

    fn held(&self, now: u64) -> bool {
        self.cfg.continuous || self.manual.is_some() || !self.held_kinds.is_empty() || (!self.active.is_empty() && now < self.last_pulse + self.cfg.quiet_ms)
    }

    /// Applies the passing of time until nothing changes.
    fn step(&mut self, now: u64, out: &mut Vec<Act>) {
        if let Some(u) = self.manual.as_ref().and_then(|m| m.until_ms)
            && now >= u
        {
            self.manual = None;
            self.trig_end = Some(self.trig_end.map_or(u, |e| e.max(u)));
        }
        if !self.active.is_empty() && now >= self.last_pulse + self.cfg.quiet_ms {
            self.active.clear();
            let p = self.last_pulse;
            self.trig_end = Some(self.trig_end.map_or(p, |e| e.max(p)));
        }
        if let Some(gone) = self.held_kinds.iter().filter(|(_, at)| now >= at + HELD_MAX_MS).map(|(_, at)| *at).max() {
            self.held_kinds.retain(|(_, at)| now < at + HELD_MAX_MS);
            self.trig_end = Some(self.trig_end.map_or(gone, |e| e.max(gone)));
        }
        loop {
            let held = self.held(now);
            match self.st {
                St::Idle => {
                    if held {
                        let (cause, by_user) = match &self.manual {
                            Some(m) if !self.cfg.continuous => (ClipCause::Manual, Some(m.by_user.clone())),
                            _ if self.cfg.continuous => (ClipCause::Continuous, None),
                            _ => (ClipCause::Event, None),
                        };
                        self.trigger(now, cause, EventKind::Other, by_user, out);
                    }
                    return;
                }
                St::Recording => {
                    if held {
                        return;
                    }
                    self.st = St::PostRoll { until: now + self.cfg.post_ms };
                }
                St::PostRoll { until } => {
                    if held {
                        self.st = St::Recording;
                        return;
                    }
                    if now < until {
                        return;
                    }
                    out.push(Act::Stop);
                    self.st = St::Merge { until: now + self.cfg.merge_ms };
                }
                St::Merge { until } => {
                    if held {
                        // continuous switched on or a manual recording while mergeable
                        out.push(Act::Resume { trigger_ms: now });
                        self.st = St::Recording;
                        return;
                    }
                    if now < until {
                        return;
                    }
                    out.push(Act::Close { end_ms: self.trig_end.unwrap_or(now) });
                    self.st = St::Idle;
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Cfg {
        // pre 5, post 5, quiet 10, merge 10, max clip 600 (the defaults)
        Cfg::of(&Settings::default())
    }

    const T: u64 = 1_000_000;

    #[test]
    fn an_event_opens_a_clip_its_end_starts_the_post_roll_and_the_merge_gap_closes_it() {
        let mut m = Machine::new(cfg());
        assert!(m.start(T).is_empty() && m.deadline().is_none(), "idle: no timer");
        let a = m.event(T, EventKind::Motion, true);
        assert_eq!(a, [Act::Open { cause: ClipCause::Event, kind: EventKind::Motion, by_user: None, trigger_ms: T }]);
        assert_eq!(m.state(), RecorderState::Recording);
        // a pulse of the same kind is not another trigger; a new kind is
        assert!(m.event(T + 1000, EventKind::Motion, true).is_empty());
        assert_eq!(m.event(T + 1500, EventKind::Pir, true), [Act::Count { kind: EventKind::Pir }]);
        assert!(m.event(T + 2000, EventKind::Pir, false).is_empty());
        assert_eq!(m.state(), RecorderState::Recording, "motion still active");
        assert!(m.event(T + 3000, EventKind::Motion, false).is_empty());
        assert_eq!(m.state(), RecorderState::PostRoll);
        assert_eq!(m.deadline(), Some(T + 8000), "post 5 s");
        assert!(m.tick(T + 7999).is_empty());
        assert_eq!(m.tick(T + 8000), [Act::Stop]);
        assert_eq!(m.state(), RecorderState::Idle);
        assert!(m.has_clip() && !m.writing());
        assert_eq!(m.deadline(), Some(T + 18_000), "merge gap 10 s");
        assert_eq!(m.tick(T + 18_000), [Act::Close { end_ms: T + 3000 }]);
        assert!(!m.has_clip() && m.deadline().is_none());
    }

    #[test]
    fn the_quiet_timeout_ends_an_event_without_end() {
        let mut m = Machine::new(cfg());
        m.event(T, EventKind::Motion, true);
        m.event(T + 4000, EventKind::Motion, true);
        assert_eq!(m.deadline(), Some(T + 14_000), "10 s after the last pulse");
        assert!(m.tick(T + 14_000).is_empty());
        assert_eq!(m.state(), RecorderState::PostRoll);
        assert_eq!(m.tick(T + 19_000), [Act::Stop]);
        assert_eq!(m.tick(T + 29_000), [Act::Close { end_ms: T + 4000 }], "the last pulse is the end");
    }

    /// A source that reports the end (a polled state) holds the clip past the quiet timeout
    /// until that end; without news for [`HELD_MAX_MS`] it lets go.
    #[test]
    fn a_held_event_records_until_its_end() {
        let mut m = Machine::new(cfg());
        assert!(matches!(m.event_with(T, EventKind::Motion, true, true)[..], [Act::Open { .. }]));
        assert!(m.tick(T + 60_000).is_empty());
        assert_eq!(m.state(), RecorderState::Recording, "a minute of motion, no pulses: still recording");
        assert!(m.event_with(T + 61_000, EventKind::Motion, false, true).is_empty());
        assert_eq!((m.state(), m.deadline()), (RecorderState::PostRoll, Some(T + 66_000)));
        // an end lost with the connection
        let mut m = Machine::new(cfg());
        m.event_with(T, EventKind::Motion, true, true);
        assert_eq!(m.deadline(), Some(T + HELD_MAX_MS));
        assert!(m.tick(T + HELD_MAX_MS - 1).is_empty());
        m.tick(T + HELD_MAX_MS);
        assert_eq!(m.state(), RecorderState::PostRoll);
    }

    #[test]
    fn an_event_in_the_post_roll_extends_and_one_in_the_gap_merges() {
        let mut m = Machine::new(cfg());
        m.event(T, EventKind::Motion, true);
        m.event(T + 1000, EventKind::Motion, false);
        assert_eq!(m.state(), RecorderState::PostRoll);
        assert_eq!(m.event(T + 3000, EventKind::Io, true), [Act::Count { kind: EventKind::Io }]);
        assert_eq!(m.state(), RecorderState::Recording);
        m.event(T + 4000, EventKind::Io, false);
        assert_eq!(m.tick(T + 9000), [Act::Stop]);
        // in the merge gap: the same clip records again
        assert_eq!(m.event(T + 15_000, EventKind::Motion, true), [Act::Resume { trigger_ms: T + 15_000 }, Act::Count { kind: EventKind::Motion }]);
        assert!(m.writing());
        m.event(T + 16_000, EventKind::Motion, false);
        assert_eq!(m.tick(T + 21_000), [Act::Stop]);
        assert_eq!(m.tick(T + 31_000), [Act::Close { end_ms: T + 16_000 }]);
        // after the gap: a new clip
        assert!(matches!(m.event(T + 40_000, EventKind::Motion, true)[..], [Act::Open { .. }]));
    }

    #[test]
    fn zero_post_roll_and_merge_gap_close_at_once() {
        let s = Settings { post_s: 0, merge_gap_s: 0, ..Settings::default() };
        let mut m = Machine::new(Cfg::of(&s));
        m.event(T, EventKind::Motion, true);
        assert_eq!(m.event(T + 500, EventKind::Motion, false), [Act::Stop, Act::Close { end_ms: T + 500 }]);
        assert!(!m.has_clip());
    }

    #[test]
    fn max_clip_never_ends_an_event_clip() {
        let s = Settings { max_clip_s: 60, ..Settings::default() };
        let mut m = Machine::new(Cfg::of(&s));
        m.event(T, EventKind::Motion, true);
        for i in 1..200 {
            m.event(T + i * 1000, EventKind::Motion, true);
            assert!(!m.on_key(T + i * 1000), "files rotate in the writer, the clip stays");
        }
        assert_eq!(m.state(), RecorderState::Recording);
    }

    #[test]
    fn manual_recording_holds_the_clip_until_its_end() {
        let mut m = Machine::new(cfg());
        let a = m.manual_start(T, "alice", Some(T + 60_000));
        assert_eq!(a, [Act::Open { cause: ClipCause::Manual, kind: EventKind::Other, by_user: Some("alice".into()), trigger_ms: T }]);
        // events in the window are counted, their end does not stop anything
        assert_eq!(m.event(T + 1000, EventKind::Motion, true), [Act::Count { kind: EventKind::Motion }]);
        assert!(m.event(T + 2000, EventKind::Motion, false).is_empty());
        assert_eq!(m.state(), RecorderState::Recording);
        assert_eq!(m.deadline(), Some(T + 60_000));
        // extended
        assert_eq!(m.manual_set_until(T + 30_000, Some(T + 90_000)), Some(vec![]));
        assert!(m.tick(T + 60_000).is_empty());
        assert_eq!(m.state(), RecorderState::Recording);
        assert!(m.tick(T + 90_000).is_empty());
        assert_eq!(m.state(), RecorderState::PostRoll);
        assert!(m.manual().is_none());
        assert_eq!(m.tick(T + 95_000), [Act::Stop]);
        assert_eq!(m.tick(T + 105_000), [Act::Close { end_ms: T + 90_000 }]);
        assert!(m.manual_stop(T + 106_000).is_none(), "none runs");
    }

    #[test]
    fn manual_recording_on_an_event_clip_and_stopped_by_hand() {
        let mut m = Machine::new(cfg());
        m.event(T, EventKind::Motion, true);
        assert_eq!(m.manual_start(T + 1000, "bob", None), [Act::ManualOn { by_user: "bob".into() }]);
        m.event(T + 2000, EventKind::Motion, false);
        assert_eq!(m.state(), RecorderState::Recording, "until stopped");
        assert_eq!(m.deadline(), None);
        assert_eq!(m.manual_stop(T + 50_000), Some(vec![]));
        assert_eq!(m.state(), RecorderState::PostRoll);
        // in the merge gap a manual recording resumes the clip
        m.tick(T + 55_000);
        assert_eq!(m.manual_start(T + 56_000, "bob", None), [Act::Resume { trigger_ms: T + 56_000 }, Act::ManualOn { by_user: "bob".into() }]);
    }

    #[test]
    fn continuous_mode_keeps_one_clip_and_rotates_it() {
        let s = Settings { record_mode: RecordMode::Continuous, max_clip_s: 600, ..Settings::default() };
        let mut m = Machine::new(Cfg::of(&s));
        assert_eq!(m.start(T), [Act::Open { cause: ClipCause::Continuous, kind: EventKind::Other, by_user: None, trigger_ms: T }]);
        assert_eq!(m.deadline(), None, "no timer");
        assert_eq!(m.event(T + 1000, EventKind::Motion, true), [Act::Count { kind: EventKind::Motion }]);
        assert!(m.event(T + 2000, EventKind::Motion, false).is_empty());
        assert!(m.tick(T + 100_000).is_empty());
        assert!(!m.on_key(T + 599_000));
        assert!(m.on_key(T + 600_000), "rotates at the first key frame after max_clip_s");
        assert!(!m.on_key(T + 601_000));
        assert!(m.on_key(T + 1_200_000));
        // continuous off: post-roll, then closed
        let off = Cfg { continuous: false, ..m.cfg() };
        assert!(m.set_cfg(T + 1_300_000, off).is_empty());
        assert_eq!(m.state(), RecorderState::PostRoll);
        assert_eq!(m.tick(T + 1_305_000), [Act::Stop]);
        assert_eq!(m.tick(T + 1_315_000), [Act::Close { end_ms: T + 1_300_000 }]);
        // on again from idle
        let on = Cfg { continuous: true, ..off };
        assert!(matches!(m.set_cfg(T + 1_400_000, on)[..], [Act::Open { cause: ClipCause::Continuous, .. }]));
    }

    #[test]
    fn close_now_ends_everything() {
        let mut m = Machine::new(cfg());
        assert!(m.close_now(T).is_empty());
        m.event(T, EventKind::Motion, true);
        assert_eq!(m.close_now(T + 1000), [Act::Stop, Act::Close { end_ms: T + 1000 }]);
        m.event(T + 2000, EventKind::Motion, true);
        m.event(T + 3000, EventKind::Motion, false);
        m.tick(T + 8000);
        assert_eq!(m.close_now(T + 9000), [Act::Close { end_ms: T + 3000 }]);
        assert_eq!(m.state(), RecorderState::Idle);
    }

    #[test]
    fn a_clock_that_was_set_moves_the_timeouts() {
        const H: i64 = 3_600_000;
        let mut m = Machine::new(cfg());
        m.start(T + H as u64);
        m.event(T + H as u64, EventKind::Motion, true);
        m.event(T + H as u64 + 1000, EventKind::Motion, false);
        assert_eq!(m.deadline(), Some(T + H as u64 + 6000), "post 5 s");
        // set back by an hour: still 5 s of post-roll, not an hour and 5 s
        m.shift(-H);
        assert_eq!(m.deadline(), Some(T + 6000));
        assert_eq!(m.tick(T + 6000), [Act::Stop]);
        // set forward in the merge gap: still 10 s of it
        m.shift(H);
        assert_eq!(m.deadline(), Some(T + H as u64 + 16_000));
        // a manual recording ends at the time the user chose
        m.manual_start(T, "alice", Some(T + 60_000));
        m.shift(1000);
        assert_eq!(m.deadline(), Some(T + 60_000));
    }

    #[test]
    fn a_missing_clip_is_opened_for_what_holds_the_recording() {
        let mut m = Machine::new(cfg());
        m.event(T, EventKind::Pir, true);
        assert_eq!(m.cause(), (ClipCause::Event, EventKind::Pir, None));
        m.manual_start(T, "alice", None);
        assert_eq!(m.cause(), (ClipCause::Manual, EventKind::Other, Some("alice".into())));
        m.set_cfg(T, Cfg { continuous: true, ..cfg() });
        assert_eq!(m.cause(), (ClipCause::Continuous, EventKind::Other, None));
    }
}
