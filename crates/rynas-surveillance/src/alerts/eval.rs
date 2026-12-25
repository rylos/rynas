//! The rules' evaluator (pure: no index, no clock, no I/O): which rules a camera event fires,
//! with "N in T" windows, the cooldown and the events folded into the last alert, per
//! (rule, camera). The caller holds it under one lock, so events of cameras arriving at once
//! are counted one after the other.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use rynas_api_types::surveillance::{AlertRule, EventKind};

/// One camera event as the rules see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvIn {
    pub camera: u64,
    pub kind: EventKind,
    pub active: bool,
    /// The event still going on, told again ([`Evaluator::repeated`]): it is no other event.
    pub repeat: bool,
    /// NAS receive time, Unix ms.
    pub at_ms: u64,
    /// Local weekday (0 Monday … 6 Sunday) and minute of the day of `at_ms`, NAS zone.
    pub weekday: u8,
    pub minute: u16,
}

/// The alert a firing started: its row id once written, and the events folded into it.
#[derive(Debug, Default)]
pub struct Slot {
    /// 0 until the row exists.
    id: AtomicU64,
    suppressed: AtomicU32,
    /// The `suppressed` value last written to the index.
    written: AtomicU32,
}

impl Slot {
    pub fn id(&self) -> Option<u64> {
        match self.id.load(Ordering::SeqCst) {
            0 => None,
            v => Some(v),
        }
    }

    pub fn set_id(&self, id: u64) {
        self.id.store(id, Ordering::SeqCst);
    }

    pub fn suppressed(&self) -> u32 {
        self.suppressed.load(Ordering::SeqCst)
    }

    /// Whether the index lacks some folded events.
    pub fn dirty(&self) -> bool {
        self.written.load(Ordering::SeqCst) != self.suppressed()
    }

    /// `n` folded events are in the index now.
    pub fn written(&self, n: u32) {
        self.written.fetch_max(n, Ordering::SeqCst);
    }
}

/// What one event did to one rule.
#[derive(Debug, Clone)]
pub enum Decision {
    /// A new alert: its slot (to fill with the row's id), and the previous alert of the same
    /// rule and camera when it has folded events not written yet.
    Fire { rule: Box<AlertRule>, slot: Arc<Slot>, flush: Option<Arc<Slot>> },
    /// Folded into the last alert of the rule and camera.
    Suppressed { rule_id: u64, slot: Arc<Slot> },
}

#[derive(Debug, Default)]
struct Track {
    /// Qualifying event times inside the window (only with `count` > 1).
    times: VecDeque<u64>,
    last_fire_ms: Option<u64>,
    slot: Option<Arc<Slot>>,
}

/// The windows and cooldowns of every (rule, camera).
#[derive(Debug, Default)]
pub struct Evaluator {
    tracks: HashMap<(u64, u64), Track>,
    /// The events going on, by camera and kind: when each was last told.
    going: HashMap<(u64, EventKind), u64>,
}

/// A camera that tells an event again and again while it lasts, and maybe never its end
/// (about once a second), tells of another one after a silence this long.
const REPEAT_MS: u64 = 3_000;

/// Whether `rule` takes the event (enabled, camera, kind, start, schedule); the count and the
/// cooldown aside.
pub fn qualifies(rule: &AlertRule, ev: &EvIn) -> bool {
    let r = &rule.rule;
    if !r.enabled || !r.events || !ev.active {
        return false;
    }
    if !r.cameras.is_empty() && !r.cameras.contains(&ev.camera) {
        return false;
    }
    let kind_ok = if r.kinds.is_empty() { !matches!(ev.kind, EventKind::VideoLoss | EventKind::Manual) } else { r.kinds.contains(&ev.kind) };
    kind_ok && r.schedule.is_none_or(|s| s.contains(ev.weekday, ev.minute))
}

impl Evaluator {
    /// Whether an event is one already going on, told again. `held`: the camera reports the
    /// end, so it goes on until then; without, until a silence of [`REPEAT_MS`]. To be asked
    /// once for every event, ends too; not for those that have no duration (each is another).
    pub fn repeated(&mut self, camera: u64, kind: EventKind, active: bool, held: bool, at_ms: u64) -> bool {
        if !active {
            self.going.remove(&(camera, kind));
            return false;
        }
        self.going.insert((camera, kind), at_ms).is_some_and(|last| held || at_ms.abs_diff(last) < REPEAT_MS)
    }

    /// The decisions of `ev` against `rules`. An event told again counts neither for "N in T"
    /// nor among the folded ones; it does fire after the cooldown: something still goes on.
    pub fn evaluate(&mut self, rules: &[AlertRule], ev: &EvIn) -> Vec<Decision> {
        let mut out = Vec::new();
        for rule in rules.iter().filter(|r| qualifies(r, ev)) {
            let t = self.tracks.entry((rule.id, ev.camera)).or_default();
            let cooldown = u64::from(rule.rule.cooldown_s) * 1000;
            // by distance: after the NAS clock stepped back the alerts must not wait for it to
            // catch up
            if let (Some(last), Some(slot)) = (t.last_fire_ms, &t.slot)
                && ev.at_ms.abs_diff(last) < cooldown
            {
                if !ev.repeat {
                    slot.suppressed.fetch_add(1, Ordering::SeqCst);
                }
                out.push(Decision::Suppressed { rule_id: rule.id, slot: slot.clone() });
                continue;
            }
            let count = rule.rule.count.max(1) as usize;
            if count > 1 {
                if ev.repeat {
                    continue;
                }
                let window = u64::from(rule.rule.window_s) * 1000;
                t.times.push_back(ev.at_ms);
                while t.times.front().is_some_and(|&f| f.abs_diff(ev.at_ms) > window) {
                    t.times.pop_front();
                }
                if t.times.len() < count {
                    continue;
                }
                t.times.clear();
            }
            let slot = Arc::new(Slot::default());
            let flush = t.slot.replace(slot.clone()).filter(|s| s.dirty());
            t.last_fire_ms = Some(ev.at_ms);
            out.push(Decision::Fire { rule: Box::new(rule.clone()), slot, flush });
        }
        out
    }

    /// A rule changed or went: its windows and cooldowns start again.
    pub fn forget_rule(&mut self, rule_id: u64) {
        self.tracks.retain(|k, _| k.0 != rule_id);
    }

    /// Every alert whose folded events are not all written (the daemon stops).
    pub fn dirty(&self) -> Vec<Arc<Slot>> {
        self.tracks.values().filter_map(|t| t.slot.clone()).filter(|s| s.dirty() && s.id().is_some()).collect()
    }

    /// The current slot of alert `id` (its folded events in RAM).
    pub fn slot_of(&self, id: u64) -> Option<Arc<Slot>> {
        self.tracks.values().filter_map(|t| t.slot.as_ref()).find(|s| s.id() == Some(id)).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::surveillance::{AlertRuleInput, AlertSchedule};

    fn rule(id: u64, f: impl FnOnce(&mut AlertRuleInput)) -> AlertRule {
        let mut r = AlertRuleInput { name: format!("r{id}"), ..Default::default() };
        f(&mut r);
        AlertRule { id, rule: r, created_ms: 1, default: false }
    }

    fn ev(camera: u64, at_ms: u64) -> EvIn {
        EvIn { camera, kind: EventKind::Motion, active: true, repeat: false, at_ms, weekday: 0, minute: 600 }
    }

    fn fires(d: &[Decision]) -> usize {
        d.iter().filter(|d| matches!(d, Decision::Fire { .. })).count()
    }

    #[test]
    fn a_clock_set_back_does_not_silence_the_alerts() {
        let rules = vec![rule(1, |r| r.cooldown_s = 60)];
        let mut e = Evaluator::default();
        assert_eq!(fires(&e.evaluate(&rules, &ev(1, 7_200_000))), 1);
        assert_eq!(fires(&e.evaluate(&rules, &ev(1, 7_199_000))), 0, "a small step stays in the cooldown");
        assert_eq!(fires(&e.evaluate(&rules, &ev(1, 3_600_000))), 1);
        assert_eq!(fires(&e.evaluate(&rules, &ev(1, 3_630_000))), 0);
    }

    #[test]
    fn a_flood_of_twenty_is_one_alert_with_nineteen_folded() {
        let rules = vec![rule(1, |_| {})];
        let mut e = Evaluator::default();
        let mut slot = None;
        let mut n = 0;
        for i in 0..20u64 {
            for d in e.evaluate(&rules, &ev(7, 1_000_000 + i * 500)) {
                if let Decision::Fire { slot: s, .. } = d {
                    n += 1;
                    slot = Some(s);
                }
            }
        }
        assert_eq!(n, 1);
        assert_eq!(slot.unwrap().suppressed(), 19);
        // after the cooldown: a new alert, the old one's folded events to write
        let d = e.evaluate(&rules, &ev(7, 1_000_000 + 61_000));
        assert!(matches!(&d[0], Decision::Fire { flush: Some(f), .. } if f.suppressed() == 19));
    }

    /// A camera that says "motion" every second while it lasts: one event.
    #[test]
    fn an_event_told_again_is_no_other_event() {
        let rules = vec![rule(1, |_| {}), rule(2, |r| {
            r.count = 3;
            r.window_s = 10;
        })];
        let mut e = Evaluator::default();
        let told = |e: &mut Evaluator, t: u64| {
            let repeat = e.repeated(1, EventKind::Motion, true, false, t);
            (repeat, e.evaluate(&rules, &EvIn { repeat, ..ev(1, t) }))
        };
        let (repeat, d) = told(&mut e, 100_000);
        assert!(!repeat && fires(&d) == 1);
        let Decision::Fire { slot, .. } = &d[0] else { panic!() };
        for s in 1..=59 {
            let (repeat, d) = told(&mut e, 100_000 + s * 1000);
            assert!(repeat && fires(&d) == 0, "{s}");
        }
        assert_eq!(slot.suppressed(), 0);
        let (repeat, d) = told(&mut e, 160_000);
        assert!(repeat && fires(&d) == 1, "still going on after the cooldown");
        // after a silence, or its end: another one
        assert!(!told(&mut e, 163_000).0);
        assert!(!e.repeated(1, EventKind::Motion, false, false, 163_100));
        let (repeat, d) = told(&mut e, 163_200);
        assert!(!repeat && fires(&d) == 0, "the second within 10 s");
        assert!(!e.repeated(1, EventKind::Motion, false, false, 163_300));
        let (repeat, d) = told(&mut e, 163_400);
        assert!(!repeat && fires(&d) == 1, "the third within 10 s: rule 2");
        // a camera that reports ends: until then, however long the silence
        assert!(!e.repeated(2, EventKind::Pir, true, true, 1_000));
        assert!(e.repeated(2, EventKind::Pir, true, true, 60_000));
        assert!(!e.repeated(2, EventKind::Motion, true, true, 60_000), "another kind");
        assert!(!e.repeated(2, EventKind::Pir, false, true, 61_000));
        assert!(!e.repeated(2, EventKind::Pir, true, true, 61_001));
    }

    #[test]
    fn ends_kinds_and_cameras_filter() {
        let any = rule(1, |_| {});
        let pir_on_2 = rule(2, |r| {
            r.kinds = vec![EventKind::Pir];
            r.cameras = vec![2];
        });
        let off = rule(3, |r| r.enabled = false);
        let problems_only = rule(4, |r| {
            r.events = false;
            r.problems = vec![rynas_api_types::surveillance::AlertProblem::Offline];
        });
        let rules = vec![any, pir_on_2, off, problems_only];
        let mut e = Evaluator::default();
        assert!(e.evaluate(&rules, &EvIn { active: false, ..ev(1, 1) }).is_empty(), "an end never fires");
        assert!(e.evaluate(&rules, &EvIn { kind: EventKind::VideoLoss, ..ev(1, 1) }).is_empty());
        assert!(e.evaluate(&rules, &EvIn { kind: EventKind::Manual, ..ev(1, 1) }).is_empty());
        let d = e.evaluate(&rules, &EvIn { kind: EventKind::Pir, ..ev(2, 1) });
        assert_eq!(d.iter().map(|d| if let Decision::Fire { rule, .. } = d { rule.id } else { 0 }).collect::<Vec<_>>(), vec![1, 2]);
        let d = e.evaluate(&rules, &EvIn { kind: EventKind::Pir, ..ev(3, 1) });
        assert_eq!(fires(&d), 1, "rule 2 is for camera 2 only");
    }

    #[test]
    fn n_in_t() {
        // 3 events within 10 s
        let rules = vec![rule(1, |r| {
            r.count = 3;
            r.window_s = 10;
            r.cooldown_s = 0;
        })];
        let mut e = Evaluator::default();
        // spread out: never 3 within 10 s
        for t in [0u64, 8_000, 19_000, 30_000] {
            assert_eq!(fires(&e.evaluate(&rules, &ev(1, 100_000 + t))), 0, "{t}");
        }
        // 3 within 10 s: fires on the third, then the window starts again
        // 30 s and 35 s are two; 36 s the third
        assert_eq!(fires(&e.evaluate(&rules, &ev(1, 100_000 + 35_000))), 0);
        assert_eq!(fires(&e.evaluate(&rules, &ev(1, 100_000 + 36_000))), 1);
        assert_eq!(fires(&e.evaluate(&rules, &ev(1, 100_000 + 37_000))), 0);
        assert_eq!(fires(&e.evaluate(&rules, &ev(1, 100_000 + 38_000))), 0);
        assert_eq!(fires(&e.evaluate(&rules, &ev(1, 100_000 + 39_000))), 1);
        // other cameras count apart
        assert_eq!(fires(&e.evaluate(&rules, &ev(2, 100_000 + 39_000))), 0);
    }

    #[test]
    fn schedule_across_midnight() {
        // Mondays 22:00 – 06:00
        let rules = vec![rule(1, |r| {
            r.schedule = Some(AlertSchedule { days: 1, from_min: 22 * 60, to_min: 6 * 60 });
            r.cooldown_s = 0;
        })];
        let mut e = Evaluator::default();
        let at = |weekday: u8, minute: u16| EvIn { weekday, minute, ..ev(1, 1) };
        assert_eq!(fires(&e.evaluate(&rules, &at(0, 23 * 60))), 1, "Monday night");
        assert_eq!(fires(&e.evaluate(&rules, &at(1, 5 * 60))), 1, "Tuesday early morning belongs to Monday");
        assert_eq!(fires(&e.evaluate(&rules, &at(1, 7 * 60))), 0);
        assert_eq!(fires(&e.evaluate(&rules, &at(1, 23 * 60))), 0, "Tuesday night is not Monday");
        assert_eq!(fires(&e.evaluate(&rules, &at(0, 5 * 60))), 0, "Monday early morning belongs to Sunday");
        assert_eq!(fires(&e.evaluate(&rules, &at(0, 12 * 60))), 0);
    }

    #[test]
    fn concurrent_cameras_under_one_lock_fire_once_each() {
        let rules = Arc::new(vec![rule(1, |_| {})]);
        let e = Arc::new(std::sync::Mutex::new(Evaluator::default()));
        let fired = Arc::new(AtomicU32::new(0));
        let threads: Vec<_> = (0..8u64)
            .map(|cam| {
                let (rules, e, fired) = (rules.clone(), e.clone(), fired.clone());
                std::thread::spawn(move || {
                    for i in 0..50u64 {
                        let d = e.lock().unwrap().evaluate(&rules, &ev(cam, 1_000 + i * 100));
                        fired.fetch_add(fires(&d) as u32, Ordering::SeqCst);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(fired.load(Ordering::SeqCst), 8);
    }
}
