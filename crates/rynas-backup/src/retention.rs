//! B1 retention, NAS side (package A — docs/backup/b1-work-packages.md): checks of a job's
//! [`Retention`] when it is saved. The engine itself is
//! [`rynas_api_types::backup::retention`] (shared with the worker and the web interface).

use rynas_api_types::backup::{Retention, RetentionMode};

/// Highest cap and floor accepted.
pub const MAX_VERSIONS_LIMIT: u32 = 100_000;

/// Whether a job may be saved with these rules. A cap below the floor is a warning of the
/// plan, not an error (the floor wins).
pub fn validate(r: &Retention) -> Result<(), String> {
    // the calendar rules are bounded by the domain (10 000 each), with the emptiness check
    if r.max_versions > MAX_VERSIONS_LIMIT || r.min_versions > MAX_VERSIONS_LIMIT {
        return Err(format!("at most {MAX_VERSIONS_LIMIT} versions"));
    }
    if r.mode == RetentionMode::Thinning && r.max_versions == 0 {
        // the preset removes only above the cap: without one it never removes anything
        return Err("the thinning preset needs a maximum number of versions".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_are_bounded() {
        assert!(validate(&Retention::SMART).is_ok());
        assert!(validate(&Retention::thinning(33)).is_ok());
        assert!(validate(&Retention::thinning(MAX_VERSIONS_LIMIT + 1)).is_err());
        // the maintainer's four jobs: thinning with caps 26 to 33
        assert!((26..=33).all(|n| validate(&Retention::thinning(n)).is_ok()));
        // the preset without a cap never removes: refused; everything kept is a choice
        assert!(validate(&Retention::thinning(0)).is_err());
        assert!(validate(&Retention { mode: RetentionMode::All, ..Retention::thinning(0) }).is_ok());
        assert!(validate(&Retention { max_versions: 3, min_versions: 9, ..Retention::thinning(0) }).is_ok());
    }
}
