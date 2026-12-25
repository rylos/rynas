//! Steps of the wall clock, for what retention deletes by age. A clock that jumps forward (a
//! dead battery, a wrong time server, a date typed wrong) makes every recording look past its
//! days: for [`HOLD_MS`] after a step of more than [`STEP_MS`] nothing goes by age, so there is
//! time to put the clock right. What goes by space (quotas, margins, caps) goes on.
//!
//! The index's `meta` table keeps the wall clock and the boot clock (`CLOCK_BOOTTIME`) read
//! together: the wall clock was moved by what it gained over the boot clock since then, also
//! when the daemon was not running. After a restart of the machine nothing says how long it was
//! off: more than a day off then counts as a step too (its old recordings go a day later).

use nix::time::{ClockId, clock_gettime};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::files::{db_meta, set_db_meta};

const KEY: &str = "clock";
const HOUR_MS: u64 = 3_600_000;
/// A forward step of the wall clock longer than this starts a hold.
const STEP_MS: u64 = 24 * HOUR_MS;
/// How long nothing is deleted by age after a step.
const HOLD_MS: u64 = 24 * HOUR_MS;

/// The two clocks read together, and the step whose hold is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Clock {
    wall_ms: u64,
    boot_ms: u64,
    /// The wall clock right after its last step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    step_ms: Option<u64>,
}

impl Clock {
    /// How far the wall clock is ahead of where it should be.
    fn ahead(&self, wall_ms: u64, boot_ms: u64) -> u64 {
        // a smaller boot clock: the machine restarted, and is up since `boot_ms`
        let passed = boot_ms.checked_sub(self.boot_ms).unwrap_or(boot_ms);
        wall_ms.saturating_sub(self.wall_ms.saturating_add(passed))
    }

    /// Whether the step's hold is on. A clock put back to before the step ends it; one hour of
    /// slack, as the callers' readings are not in order and time servers correct a little.
    fn holds(&self, wall_ms: u64) -> bool {
        self.step_ms.is_some_and(|s| wall_ms >= s.saturating_sub(HOUR_MS) && wall_ms < s.saturating_add(HOLD_MS))
    }

    /// The state after reading the clocks again.
    fn look(self, wall_ms: u64, boot_ms: u64) -> Self {
        if self.ahead(wall_ms, boot_ms) > STEP_MS {
            return Self { wall_ms, boot_ms, step_ms: Some(wall_ms) };
        }
        // the machine started with its clock in the past (no battery, no time server reached
        // yet): kept as it was, or setting the clock right would look like a step
        if boot_ms < self.boot_ms && wall_ms < self.wall_ms && self.step_ms.is_none() {
            return self;
        }
        Self { wall_ms, boot_ms, step_ms: self.step_ms.filter(|_| self.holds(wall_ms)) }
    }
}

fn load(c: &Connection) -> Option<Clock> {
    serde_json::from_str(&db_meta(c, KEY)?).ok()
}

/// The boot clock now (it counts while the machine sleeps, and nobody sets it).
pub(super) fn boot_ms() -> u64 {
    clock_gettime(ClockId::CLOCK_BOOTTIME).map(|t| std::time::Duration::from(t).as_millis() as u64).unwrap_or(0)
}

/// Looks for a step of the wall clock (before retention runs). Writes only when a hold starts
/// or ends, after a restart of the machine, and otherwise at most once an hour.
pub(super) fn look(c: &Connection, now_ms: u64, boot_ms: u64) -> Result<(), String> {
    let new = match load(c) {
        None => Clock { wall_ms: now_ms, boot_ms, step_ms: None },
        Some(old) => {
            let new = old.look(now_ms, boot_ms);
            if new.step_ms != old.step_ms {
                if new.step_ms.is_some() {
                    tracing::warn!(
                        "the clock moved forward by {} hours (or the NAS was off that long): no recording is deleted by age for {} hours",
                        old.ahead(now_ms, boot_ms) / HOUR_MS,
                        HOLD_MS / HOUR_MS
                    );
                } else {
                    tracing::info!("recordings are deleted by age again after the clock's step");
                }
            } else if new.boot_ms >= old.boot_ms && new.wall_ms.abs_diff(old.wall_ms) < HOUR_MS {
                // the pair kept says the same
                return Ok(());
            }
            new
        }
    };
    set_db_meta(c, KEY, &serde_json::to_string(&new).map_err(|e| e.to_string())?)
}

/// Whether nothing may be deleted by age now: the wall clock stepped forward lately.
pub(super) fn holds(c: &Connection, now_ms: u64) -> bool {
    load(c).is_some_and(|k| k.holds(now_ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 86_400_000;
    const NOW: u64 = 1_765_791_045_000;

    fn at(wall_ms: u64, boot_ms: u64) -> Clock {
        Clock { wall_ms, boot_ms, step_ms: None }
    }

    #[test]
    fn a_step_holds_for_a_day() {
        let k = at(NOW, 5 * DAY);
        // time that passed is not a step, however long the daemon was away
        let later = k.look(NOW + 40 * DAY, 45 * DAY);
        assert_eq!(later, at(NOW + 40 * DAY, 45 * DAY));
        // neither is a small correction
        assert_eq!(k.look(NOW + DAY, 5 * DAY).step_ms, None);
        // two years ahead: on for a day, whatever the daemon does meanwhile
        let wrong = NOW + 730 * DAY;
        let held = k.look(wrong, 5 * DAY + 1000);
        assert_eq!(held.step_ms, Some(wrong));
        assert!(held.holds(wrong) && held.holds(wrong - 1000) && held.holds(wrong + DAY - 1) && !held.holds(wrong + DAY));
        let held = held.look(wrong + DAY / 2, 5 * DAY + DAY / 2);
        assert_eq!(held.step_ms, Some(wrong));
        assert_eq!(held.look(wrong + DAY, 6 * DAY + 1000).step_ms, None);
        // put right before that: over at once, and the next step counts from the right time
        let right = held.look(NOW + DAY / 2, 5 * DAY + DAY / 2 + 1000);
        assert_eq!(right, at(NOW + DAY / 2, 5 * DAY + DAY / 2 + 1000));
        assert!(right.look(NOW + 3 * DAY, 5 * DAY + DAY / 2 + 2000).step_ms.is_some());
    }

    #[test]
    fn a_restart_of_the_machine() {
        let k = at(NOW, 5 * DAY);
        // off for a night
        assert_eq!(k.look(NOW + DAY / 2, 60_000), at(NOW + DAY / 2, 60_000));
        // the clock starts in the past, then the time server sets it: never a step
        let past = k.look(DAY, 60_000);
        assert_eq!(past, k);
        assert_eq!(past.look(NOW + DAY / 2, 120_000).step_ms, None);
        // it starts in the future, or the machine was off for days
        let held = k.look(NOW + 3 * DAY, 60_000);
        assert_eq!(held.step_ms, Some(NOW + 3 * DAY));
        // another restart during the hold keeps it, or ends it when the clock was put right
        assert_eq!(held.look(NOW + 3 * DAY + 60_000, 30_000).step_ms, Some(NOW + 3 * DAY));
        assert_eq!(held.look(NOW + 60_000, 30_000), at(NOW + 60_000, 30_000));
    }
}
