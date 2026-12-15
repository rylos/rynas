//! Who an alert goes to (pure): the rule's audience among the users with the `alerts` right on
//! the camera, minus their snoozes; and the alert's state from that.

use rynas_api_types::surveillance::internal::AccessUser;
use rynas_api_types::surveillance::{AlertAudience, AlertState, CameraRights, Snooze};

/// The result for one alert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Routing {
    pub state: AlertState,
    /// The users whose devices get the push (empty unless `state` is pending).
    pub recipients: Vec<String>,
}

/// Whether `s` silences `camera` for `user` at `now` (a personal snooze).
fn silences(s: &Snooze, user: &str, camera: u64, now: u64) -> bool {
    !s.everyone && s.user == user && s.camera_id.is_none_or(|c| c == camera) && s.until_ms > now
}

/// Whether a snooze for everyone silences `camera` at `now`.
pub fn everyone_snoozed(snoozes: &[Snooze], camera: u64, now: u64) -> bool {
    snoozes.iter().any(|s| s.everyone && s.camera_id.is_none_or(|c| c == camera) && s.until_ms > now)
}

/// The routing of an alert of `camera` for a rule with `audience`, `push` and `notify`.
/// `rights_of` gives a user's rights on the camera.
#[allow(clippy::too_many_arguments)]
pub fn route(
    audience: &AlertAudience,
    push: bool,
    notify: bool,
    users: &[AccessUser],
    rights_of: &dyn Fn(&str) -> CameraRights,
    snoozes: &[Snooze],
    camera: u64,
    now: u64,
) -> Routing {
    if everyone_snoozed(snoozes, camera, now) {
        return Routing { state: AlertState::Snoozed, recipients: Vec::new() };
    }
    let mut eligible: Vec<String> = users
        .iter()
        .filter(|u| {
            audience.everyone_with_right || (audience.admins && u.admin) || audience.users.contains(&u.name) || u.groups.iter().any(|g| audience.groups.contains(g))
        })
        .filter(|u| rights_of(&u.name).alerts)
        .map(|u| u.name.clone())
        .collect();
    eligible.sort();
    eligible.dedup();
    let recipients: Vec<String> = eligible.iter().filter(|u| !snoozes.iter().any(|s| silences(s, u, camera, now))).cloned().collect();
    if !eligible.is_empty() && recipients.is_empty() {
        return Routing { state: AlertState::Snoozed, recipients };
    }
    let pushes = push && !recipients.is_empty();
    if !pushes && !notify {
        return Routing { state: AlertState::NoRecipients, recipients: Vec::new() };
    }
    Routing { state: AlertState::Pending, recipients: if push { recipients } else { Vec::new() } }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn users() -> Vec<AccessUser> {
        vec![
            AccessUser { name: "admin".into(), groups: vec![], admin: true },
            AccessUser { name: "ann".into(), groups: vec!["family".into()], admin: false },
            AccessUser { name: "bob".into(), groups: vec!["family".into()], admin: false },
            AccessUser { name: "carl".into(), groups: vec![], admin: false },
        ]
    }

    fn rights(u: &str) -> CameraRights {
        CameraRights { alerts: u != "carl", ..Default::default() }
    }

    fn snooze(user: &str, camera: Option<u64>, until_ms: u64, everyone: bool) -> Snooze {
        Snooze { id: 1, user: user.into(), camera_id: camera, until_ms, everyone, created_ms: 0 }
    }

    #[test]
    fn audience_meets_rights_and_snoozes() {
        let all = AlertAudience { everyone_with_right: true, ..Default::default() };
        let r = route(&all, true, false, &users(), &rights, &[], 1, 100);
        assert_eq!((r.state, r.recipients), (AlertState::Pending, vec!["admin".to_string(), "ann".into(), "bob".into()]), "carl has no right");
        let fam = AlertAudience { groups: vec!["family".into()], users: vec!["carl".into()], ..Default::default() };
        assert_eq!(route(&fam, true, false, &users(), &rights, &[], 1, 100).recipients, vec!["ann".to_string(), "bob".into()]);
        // ann snoozed camera 1 until 200: not on camera 2, not after 200
        let s = [snooze("ann", Some(1), 200, false)];
        assert_eq!(route(&fam, true, false, &users(), &rights, &s, 1, 100).recipients, vec!["bob".to_string()]);
        assert_eq!(route(&fam, true, false, &users(), &rights, &s, 2, 100).recipients.len(), 2);
        assert_eq!(route(&fam, true, false, &users(), &rights, &s, 1, 200).recipients.len(), 2);
        // everybody of the audience snoozed: snoozed even with notify on
        let s = [snooze("ann", None, 200, false), snooze("bob", Some(1), 200, false)];
        assert_eq!(route(&fam, true, true, &users(), &rights, &s, 1, 100).state, AlertState::Snoozed);
        // a snooze for everyone
        let s = [snooze("admin", Some(1), 200, true)];
        assert_eq!(route(&all, true, true, &users(), &rights, &s, 1, 100).state, AlertState::Snoozed);
        assert_eq!(route(&all, true, true, &users(), &rights, &s, 2, 100).state, AlertState::Pending);
        // nobody with the right: other targets only, or nothing
        let carl = AlertAudience { users: vec!["carl".into()], ..Default::default() };
        assert_eq!(route(&carl, true, false, &users(), &rights, &[], 1, 100).state, AlertState::NoRecipients);
        let r = route(&carl, true, true, &users(), &rights, &[], 1, 100);
        assert_eq!((r.state, r.recipients.len()), (AlertState::Pending, 0));
    }
}
