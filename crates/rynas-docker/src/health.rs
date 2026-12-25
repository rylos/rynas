//! The health check after an automatic update: every container of the stack it is given (the
//! caller leaves out the ones that were already stopped and that the update did not touch)
//! must be healthy (when its image has a HEALTHCHECK) or keep running without a restart for
//! [`STABLE_S`] seconds. A container that exits with code 0 and is not restarted counts as a
//! finished one-shot job (migrations, init).

use std::collections::BTreeMap;

/// Seconds a container without a health check must run without restarting.
pub const STABLE_S: u64 = 120;
/// Longest wait for a container whose health check still says `starting`.
pub const HEALTH_MAX_S: u64 = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Starting,
    Healthy,
    Unhealthy,
}

/// One reading of a container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub running: bool,
    /// `None`: the image has no health check.
    pub health: Option<Health>,
    /// The engine's restart count.
    pub restarts: u64,
    pub exit_code: i64,
}

/// What the engine tells of a container that does not run ([`stopped_on_purpose`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Rest {
    pub exit_code: i64,
    /// Killed because the memory ran out.
    pub oom: bool,
    /// Why the engine could not start it (a port in use, a missing folder); empty otherwise.
    pub error: String,
    /// The restart policy: `always`, `unless-stopped`, `on-failure`, `no` or empty.
    pub restart: String,
}

/// Whether somebody stopped a container that does not run (or never started it), or it went
/// down by itself. The engine keeps no such flag, but `always` and `unless-stopped` start
/// again after every exit and at boot: down without a start error, they were stopped. With
/// the other policies the exit code tells: 0, or a stop signal (128 + 2, 9, 15).
pub fn stopped_on_purpose(r: &Rest) -> bool {
    if !r.error.is_empty() {
        return false;
    }
    match r.restart.as_str() {
        "always" | "unless-stopped" => true,
        _ => !r.oom && matches!(r.exit_code, 0 | 130 | 137 | 143),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Judgement {
    /// Read again later.
    Wait,
    Healthy,
    Failed(String),
}

/// The stack's state `elapsed_s` seconds after `up`, from the first reading and the latest
/// one (by container name). A container missing from `now` failed (removed or never
/// created).
pub fn judge(
    first: &BTreeMap<String, Sample>,
    now: &BTreeMap<String, Sample>,
    elapsed_s: u64,
) -> Judgement {
    if first.is_empty() && now.is_empty() {
        return Judgement::Failed("the stack has no container after the update".into());
    }
    let mut waiting = false;
    for (name, f) in first {
        let Some(n) = now.get(name) else {
            return Judgement::Failed(format!("container {name} disappeared"));
        };
        if n.restarts > f.restarts {
            return Judgement::Failed(format!(
                "container {name} restarted {} times",
                n.restarts - f.restarts
            ));
        }
        if !n.running {
            if n.exit_code == 0 && n.health.is_none() {
                continue;
            }
            return Judgement::Failed(format!(
                "container {name} stopped (exit code {})",
                n.exit_code
            ));
        }
        match n.health {
            Some(Health::Unhealthy) => {
                return Judgement::Failed(format!("container {name} is unhealthy"));
            }
            Some(Health::Starting) if elapsed_s >= HEALTH_MAX_S => {
                return Judgement::Failed(format!(
                    "container {name} was not healthy after {} minutes",
                    HEALTH_MAX_S / 60
                ));
            }
            Some(Health::Starting) => waiting = true,
            Some(Health::Healthy) => {}
            None if elapsed_s < STABLE_S => waiting = true,
            None => {}
        }
    }
    if waiting {
        Judgement::Wait
    } else {
        Judgement::Healthy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(running: bool, health: Option<Health>, restarts: u64, exit_code: i64) -> Sample {
        Sample {
            running,
            health,
            restarts,
            exit_code,
        }
    }

    fn m(v: &[(&str, Sample)]) -> BTreeMap<String, Sample> {
        v.iter().map(|(n, s)| (n.to_string(), *s)).collect()
    }

    #[test]
    fn a_stop_and_a_crash_are_told_apart() {
        let r = |restart: &str, exit_code: i64| Rest { restart: restart.into(), exit_code, ..Default::default() };
        // the engine starts these again after a crash: down, somebody stopped them, whatever
        // the code the app leaves with
        for p in ["always", "unless-stopped"] {
            for code in [0, 1, 137, 143] {
                assert!(stopped_on_purpose(&r(p, code)), "{p} {code}");
            }
            // unless they could not start (after a reboot: a port in use, a missing disk)
            assert!(!stopped_on_purpose(&Rest { error: "port is already allocated".into(), ..r(p, 128) }));
        }
        for p in ["no", "", "on-failure"] {
            assert!(stopped_on_purpose(&r(p, 0)) && stopped_on_purpose(&r(p, 143)) && stopped_on_purpose(&r(p, 137)));
            assert!(!stopped_on_purpose(&r(p, 1)) && !stopped_on_purpose(&r(p, 139)));
            assert!(!stopped_on_purpose(&Rest { oom: true, ..r(p, 137) }));
        }
    }

    #[test]
    fn healthy_check_needs_no_wait() {
        let f = m(&[("app", s(true, Some(Health::Starting), 0, 0))]);
        assert_eq!(judge(&f, &f, 5), Judgement::Wait);
        let n = m(&[("app", s(true, Some(Health::Healthy), 0, 0))]);
        assert_eq!(judge(&f, &n, 10), Judgement::Healthy);
        let n = m(&[("app", s(true, Some(Health::Unhealthy), 0, 0))]);
        assert!(matches!(judge(&f, &n, 10), Judgement::Failed(_)));
        assert!(matches!(judge(&f, &f, HEALTH_MAX_S), Judgement::Failed(_)));
    }

    #[test]
    fn without_health_check_two_minutes_running() {
        let f = m(&[("db", s(true, None, 3, 0))]);
        assert_eq!(judge(&f, &f, 60), Judgement::Wait);
        assert_eq!(judge(&f, &f, STABLE_S), Judgement::Healthy);
        let n = m(&[("db", s(true, None, 4, 0))]);
        assert!(matches!(judge(&f, &n, 30), Judgement::Failed(m) if m.contains("restarted")));
        let n = m(&[("db", s(false, None, 3, 1))]);
        assert!(matches!(judge(&f, &n, 30), Judgement::Failed(m) if m.contains("exit code 1")));
        assert!(matches!(judge(&f, &m(&[]), 30), Judgement::Failed(_)));
    }

    #[test]
    fn finished_jobs_count_as_done() {
        let f = m(&[("init", s(true, None, 0, 0)), ("web", s(true, Some(Health::Healthy), 0, 0))]);
        let n = m(&[("init", s(false, None, 0, 0)), ("web", s(true, Some(Health::Healthy), 0, 0))]);
        assert_eq!(judge(&f, &n, 10), Judgement::Healthy);
        assert!(matches!(judge(&m(&[]), &m(&[]), 0), Judgement::Failed(_)));
    }
}
