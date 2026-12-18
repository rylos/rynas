//! Camera problems (V5): a camera unreachable for a rule's `offline_min` minutes, back online
//! after that, its recording stopped on a full disk. One alert per episode and rule, through
//! the same rules, recipients, snoozes, history and feed as the camera events'.
//!
//! The cameras' health is looked at every [`TICK`] in RAM (the plugin is resident while a
//! camera is enabled; nothing is looked at while no enabled rule names a problem and no
//! episode is open). Nothing is written while nothing changes: the open episodes that already
//! alerted are saved (`meta` key [`super::store::PROBLEMS`]) only when an alert fires or such
//! an episode ends, so a restart of the plugin neither repeats an `offline` alert nor loses
//! the `online` one that follows it.
//!
//! "Unreachable": neither the recorded stream nor the event source is connected (a camera
//! with neither running, recording off and no event source, is not watched). "Disk full": the
//! recorder's error is `disk_full`; the episode ends after [`DISK_CLEAR_MS`] without it (the
//! guard runs every 10 s and a file may open in between). "Rotation": a folder's free-space
//! margin or cap deleted the camera's oldest recordings; the episode ends after
//! [`ROTATION_CLEAR_MS`] without another. "Limit reached": the camera stopped recording at its
//! own keep days or quota (`limit_action` stop); the episode ends when it records again.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use rynas_api_types::surveillance::{AlertProblem, AlertRule, CameraErrorCode, CameraHealth, CameraState, EventDriver};
use serde::{Deserialize, Serialize};

/// How often the cameras' health is looked at.
pub const TICK: Duration = Duration::from_secs(30);
/// A disk-full episode ends after this long without the error.
pub const DISK_CLEAR_MS: u64 = 15 * 60_000;

/// A rotation episode ends after this long without another rotation of the camera's
/// recordings (one alert a day at most while the folder stays full).
pub const ROTATION_CLEAR_MS: u64 = 24 * 3_600_000;

/// A camera as the watch sees it now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CamNow {
    pub id: u64,
    /// `None`: not watched (disabled, or nothing of it runs).
    pub reachable: Option<bool>,
    pub disk_full: bool,
    /// When rotation (a folder's free-space margin or cap) last deleted its recordings.
    pub rotated_ms: Option<u64>,
    /// Recording stopped at the camera's own limit (`limit_action` stop).
    pub limit: bool,
}

impl CamNow {
    /// From an enabled camera's health.
    pub fn of(h: &CameraHealth) -> CamNow {
        let code = h.recording.error.as_ref().map(|e| e.code);
        let disk_full = code == Some(CameraErrorCode::DiskFull);
        let limit = code == Some(CameraErrorCode::LimitReached);
        let rotated_ms = h.recording.rotated_ms;
        if h.state == CameraState::Disabled {
            return CamNow { id: h.camera_id, rotated_ms, ..Default::default() };
        }
        let has_events = h.event_driver != EventDriver::None;
        let reachable = if h.streams.is_empty() && !has_events {
            None
        } else {
            Some(h.streams.iter().any(|s| s.connected) || (has_events && h.connected && h.state == CameraState::Online))
        };
        CamNow { id: h.camera_id, reachable, disk_full, rotated_ms, limit }
    }
}

/// One episode of a camera's problem: since when, and the rules that alerted on it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Episode {
    pub since_ms: u64,
    #[serde(default)]
    pub fired: BTreeSet<u64>,
    /// Disk full: the last time the error was seen.
    #[serde(default)]
    pub seen_ms: u64,
}

/// The open episodes (the saved form keeps only those that alerted).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    #[serde(default)]
    pub offline: BTreeMap<u64, Episode>,
    #[serde(default)]
    pub disk_full: BTreeMap<u64, Episode>,
    #[serde(default)]
    pub rotation: BTreeMap<u64, Episode>,
    #[serde(default)]
    pub limit_reached: BTreeMap<u64, Episode>,
}

/// One alert per episode and rule for a problem seen now (`on`), the episode ending when
/// `clear` says so; returns whether the saved form changed.
fn once(m: &mut BTreeMap<u64, Episode>, rules: &[AlertRule], p: AlertProblem, camera: u64, on: Option<u64>, clear: bool, due: &mut Vec<Due>) -> bool {
    let mut changed = false;
    if let Some(seen) = on {
        let ep = m.entry(camera).or_insert_with(|| Episode { since_ms: seen, ..Default::default() });
        ep.seen_ms = seen;
        for r in rules.iter().filter(|r| applies(r, p, camera)) {
            if ep.fired.insert(r.id) {
                changed = true;
                due.push(Due { rule: r.clone(), camera, problem: p, since_ms: ep.since_ms });
            }
        }
    } else if clear && let Some(ep) = m.remove(&camera) {
        changed |= !ep.fired.is_empty();
    }
    changed
}

/// An alert to fire.
#[derive(Debug, Clone)]
pub struct Due {
    pub rule: AlertRule,
    pub camera: u64,
    pub problem: AlertProblem,
    /// When the episode started (the timeline opens there).
    pub since_ms: u64,
}

/// The episodes (pure: no index, no clock).
#[derive(Debug, Default)]
pub struct Watch {
    s: Saved,
}

pub(crate) fn applies(r: &AlertRule, p: AlertProblem, camera: u64) -> bool {
    // a failed restart goes to the rules that name the restart
    let named = r.rule.problems.contains(&p) || (p == AlertProblem::RestartFailed && r.rule.problems.contains(&AlertProblem::CameraRestarted));
    r.rule.enabled && named && (r.rule.cameras.is_empty() || r.rule.cameras.contains(&camera))
}

impl Watch {
    /// From the saved episodes (empty or unreadable: none).
    pub fn restore(json: &str) -> Watch {
        Watch { s: serde_json::from_str(json).unwrap_or_default() }
    }

    /// The episodes that alerted, to save.
    pub fn saved_json(&self) -> String {
        let keep = |m: &BTreeMap<u64, Episode>| m.iter().filter(|(_, e)| !e.fired.is_empty()).map(|(k, v)| (*k, v.clone())).collect();
        serde_json::to_string(&Saved {
            offline: keep(&self.s.offline),
            disk_full: keep(&self.s.disk_full),
            rotation: keep(&self.s.rotation),
            limit_reached: keep(&self.s.limit_reached),
        })
        .unwrap_or_default()
    }

    /// No episode is open.
    pub fn is_empty(&self) -> bool {
        self.s.offline.is_empty() && self.s.disk_full.is_empty() && self.s.rotation.is_empty() && self.s.limit_reached.is_empty()
    }

    /// The alerts due at `now` for `cams` (every camera there is) under `rules`, and whether
    /// the saved form changed.
    pub fn step(&mut self, rules: &[AlertRule], cams: &[CamNow], now: u64) -> (Vec<Due>, bool) {
        let mut due = Vec::new();
        let mut changed = false;
        let present: BTreeSet<u64> = cams.iter().map(|c| c.id).collect();
        for m in [&mut self.s.offline, &mut self.s.disk_full, &mut self.s.rotation, &mut self.s.limit_reached] {
            m.retain(|id, e| {
                let keep = present.contains(id);
                changed |= !keep && !e.fired.is_empty();
                keep
            });
        }
        for c in cams {
            match c.reachable {
                Some(false) => {
                    let ep = self.s.offline.entry(c.id).or_insert_with(|| Episode { since_ms: now, ..Default::default() });
                    for r in rules.iter().filter(|r| applies(r, AlertProblem::Offline, c.id)) {
                        let after = u64::from(r.rule.offline_min.max(1)) * 60_000;
                        if !ep.fired.contains(&r.id) && now.saturating_sub(ep.since_ms) >= after {
                            ep.fired.insert(r.id);
                            changed = true;
                            due.push(Due { rule: r.clone(), camera: c.id, problem: AlertProblem::Offline, since_ms: ep.since_ms });
                        }
                    }
                }
                Some(true) => {
                    if let Some(ep) = self.s.offline.remove(&c.id)
                        && !ep.fired.is_empty()
                    {
                        changed = true;
                        for r in rules.iter().filter(|r| ep.fired.contains(&r.id) && applies(r, AlertProblem::Offline, c.id)) {
                            due.push(Due { rule: r.clone(), camera: c.id, problem: AlertProblem::Online, since_ms: now });
                        }
                    }
                }
                None => {
                    // disabled, or nothing of it runs: the episode ends without a word
                    if let Some(ep) = self.s.offline.remove(&c.id) {
                        changed |= !ep.fired.is_empty();
                    }
                }
            }
            if c.disk_full {
                let ep = self.s.disk_full.entry(c.id).or_insert_with(|| Episode { since_ms: now, ..Default::default() });
                ep.seen_ms = now;
                for r in rules.iter().filter(|r| applies(r, AlertProblem::DiskFull, c.id)) {
                    if ep.fired.insert(r.id) {
                        changed = true;
                        due.push(Due { rule: r.clone(), camera: c.id, problem: AlertProblem::DiskFull, since_ms: ep.since_ms });
                    }
                }
            } else if self.s.disk_full.get(&c.id).is_some_and(|e| c.reachable.is_none() || now.saturating_sub(e.seen_ms) >= DISK_CLEAR_MS)
                && let Some(ep) = self.s.disk_full.remove(&c.id)
            {
                changed |= !ep.fired.is_empty();
            }
            // rotation: a deletion within the last day keeps the episode open
            let recent = c.rotated_ms.filter(|t| now.saturating_sub(*t) < ROTATION_CLEAR_MS);
            let was = self.s.rotation.get(&c.id).map(|e| e.seen_ms);
            let on = recent.filter(|t| was.is_none_or(|w| *t >= w));
            changed |= once(&mut self.s.rotation, rules, AlertProblem::Rotation, c.id, on, recent.is_none(), &mut due);
            changed |= once(&mut self.s.limit_reached, rules, AlertProblem::LimitReached, c.id, c.limit.then_some(now), true, &mut due);
        }
        (due, changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::surveillance::{AlertRuleInput, CameraError, StreamHealth};

    const MIN: u64 = 60_000;

    fn rule(id: u64, f: impl FnOnce(&mut AlertRuleInput)) -> AlertRule {
        let mut r = AlertRuleInput { name: format!("r{id}"), events: false, problems: AlertProblem::RULE.to_vec(), ..Default::default() };
        f(&mut r);
        AlertRule { id, rule: r, created_ms: 1, default: false }
    }

    fn cam(id: u64, reachable: Option<bool>, disk_full: bool) -> CamNow {
        CamNow { id, reachable, disk_full, ..Default::default() }
    }

    #[test]
    fn rotation_once_a_day_and_the_limit_once_until_it_is_gone() {
        let rules = vec![rule(1, |_| {}), rule(2, |r| r.problems = vec![AlertProblem::Offline])];
        let mut w = Watch::default();
        let rot = |t: u64| CamNow { id: 5, reachable: Some(true), rotated_ms: Some(t), ..Default::default() };
        let t0 = 10 * ROTATION_CLEAR_MS;
        assert_eq!(what(&w.step(&rules, &[rot(t0)], t0).0), vec![(1, 5, AlertProblem::Rotation)], "only the rule naming it");
        // more rotations the same day: one alert
        for h in 1..20 {
            assert!(w.step(&rules, &[rot(t0 + h * 3_600_000)], t0 + h * 3_600_000).0.is_empty());
        }
        // a day without: the episode ends, the next rotation alerts again
        let last = t0 + 19 * 3_600_000;
        let (d, changed) = w.step(&rules, &[rot(last)], last + ROTATION_CLEAR_MS);
        assert!(d.is_empty() && changed && w.is_empty());
        let t1 = last + ROTATION_CLEAR_MS + 1;
        assert_eq!(what(&w.step(&rules, &[rot(t1)], t1).0), vec![(1, 5, AlertProblem::Rotation)]);
        // the limit
        let mut w = Watch::default();
        let lim = |on: bool| CamNow { id: 6, reachable: Some(true), limit: on, ..Default::default() };
        assert_eq!(what(&w.step(&rules, &[lim(true)], 1).0), vec![(1, 6, AlertProblem::LimitReached)]);
        assert!(w.step(&rules, &[lim(true)], 2).0.is_empty());
        let (d, changed) = w.step(&rules, &[lim(false)], 3);
        assert!(d.is_empty() && changed && w.is_empty());
        assert_eq!(what(&w.step(&rules, &[lim(true)], 4).0).len(), 1, "a new episode");
        // saved and restored: no repeat
        let mut w = Watch::restore(&w.saved_json());
        assert!(w.step(&rules, &[lim(true)], 5).0.is_empty());
    }

    fn what(d: &[Due]) -> Vec<(u64, u64, AlertProblem)> {
        d.iter().map(|d| (d.rule.id, d.camera, d.problem)).collect()
    }

    #[test]
    fn one_offline_alert_per_episode_then_back_online() {
        let rules = vec![rule(1, |_| {}), rule(2, |r| r.offline_min = 30), rule(3, |r| r.problems = vec![AlertProblem::DiskFull])];
        let mut w = Watch::default();
        let t0 = 1_000_000;
        // a short drop: nothing, and nothing to save
        let (d, changed) = w.step(&rules, &[cam(7, Some(false), false)], t0);
        assert!(d.is_empty() && !changed);
        let (d, changed) = w.step(&rules, &[cam(7, Some(true), false)], t0 + 9 * MIN);
        assert!(d.is_empty() && !changed && w.is_empty(), "a short drop says nothing");
        // down for good: rule 1 after 10 minutes, once; rule 2 after 30
        let mut fired = Vec::new();
        let mut saved = Vec::new();
        for m in 0..=70 {
            let (d, changed) = w.step(&rules, &[cam(7, Some(false), false), cam(8, Some(true), false)], t0 + 10 * MIN + m * MIN / 2);
            fired.extend(what(&d));
            if changed {
                saved.push(w.saved_json());
            }
        }
        assert_eq!(fired, vec![(1, 7, AlertProblem::Offline), (2, 7, AlertProblem::Offline)]);
        assert_eq!(saved.len(), 2, "written only when an alert fires");
        // a restart in the middle: no repeat, and the way back is known
        let mut w = Watch::restore(&w.saved_json());
        let (d, _) = w.step(&rules, &[cam(7, Some(false), false)], t0 + 60 * MIN);
        assert!(d.is_empty());
        let (d, changed) = w.step(&rules, &[cam(7, Some(true), false)], t0 + 61 * MIN);
        assert_eq!((what(&d), changed), (vec![(1, 7, AlertProblem::Online), (2, 7, AlertProblem::Online)], true));
        assert!(w.is_empty());
        // a rule deleted in between says nothing about the way back
        let mut w = Watch::default();
        w.step(&rules, &[cam(7, Some(false), false)], t0);
        assert_eq!(what(&w.step(&rules, &[cam(7, Some(false), false)], t0 + 10 * MIN).0), vec![(1, 7, AlertProblem::Offline)]);
        assert!(w.step(&rules[1..], &[cam(7, Some(true), false)], t0 + 11 * MIN).0.is_empty());
    }

    #[test]
    fn disabled_deleted_and_other_cameras() {
        let rules = vec![rule(1, |r| r.cameras = vec![7]), rule(2, |r| r.enabled = false)];
        let mut w = Watch::default();
        w.step(&rules, &[cam(7, Some(false), false), cam(8, Some(false), false)], 0);
        let (d, _) = w.step(&rules, &[cam(7, Some(false), false), cam(8, Some(false), false)], 10 * MIN);
        assert_eq!(what(&d), vec![(1, 7, AlertProblem::Offline)], "rule 1 is for camera 7, rule 2 is off");
        // disabled: the episode ends quietly
        let (d, changed) = w.step(&rules, &[cam(7, None, false), cam(8, Some(false), false)], 11 * MIN);
        assert!(d.is_empty() && changed);
        assert!(w.step(&rules, &[cam(7, Some(true), false)], 12 * MIN).0.is_empty());
        // deleted: gone too
        w.step(&rules, &[cam(7, Some(false), false)], 13 * MIN);
        w.step(&rules, &[cam(7, Some(false), false)], 23 * MIN);
        let (d, changed) = w.step(&rules, &[], 24 * MIN);
        assert!(d.is_empty() && changed && w.is_empty());
    }

    #[test]
    fn disk_full_once_until_it_has_been_gone_a_while() {
        let rules = vec![rule(1, |_| {})];
        let mut w = Watch::default();
        assert_eq!(what(&w.step(&rules, &[cam(3, Some(true), true)], 0).0), vec![(1, 3, AlertProblem::DiskFull)]);
        // it comes and goes while the guard works: one alert
        for m in 1..20 {
            assert!(w.step(&rules, &[cam(3, Some(true), m % 3 == 0)], m * MIN).0.is_empty());
        }
        // gone for good: the episode ends, a new one alerts again
        let (d, changed) = w.step(&rules, &[cam(3, Some(true), false)], 40 * MIN);
        assert!(d.is_empty() && changed);
        assert_eq!(what(&w.step(&rules, &[cam(3, Some(true), true)], 41 * MIN).0), vec![(1, 3, AlertProblem::DiskFull)]);
    }

    #[test]
    fn reachable_from_health() {
        let mut h = CameraHealth { camera_id: 4, state: CameraState::Offline, event_driver: EventDriver::Isapi, ..Default::default() };
        assert_eq!(CamNow::of(&h).reachable, Some(false));
        h.streams.push(StreamHealth { connected: true, ..Default::default() });
        assert_eq!(CamNow::of(&h).reachable, Some(true), "the stream is enough");
        h.streams.clear();
        h.state = CameraState::Online;
        h.connected = true;
        assert_eq!(CamNow::of(&h).reachable, Some(true), "the event source is enough");
        h.event_driver = EventDriver::None;
        assert_eq!(CamNow::of(&h).reachable, None, "nothing runs: not watched");
        h.state = CameraState::Disabled;
        h.recording.error = Some(CameraError { code: CameraErrorCode::DiskFull, ..Default::default() });
        assert_eq!(CamNow::of(&h), CamNow { id: 4, ..Default::default() });
        h.state = CameraState::Online;
        assert!(CamNow::of(&h).disk_full);
    }
}
