//! Who may do what with which camera (D-SV-PERM, §14): administrators everything; anyone else
//! the union of the grants of the user and of the user's groups, on that camera or on all.
//! The user and groups come from rynasd's access list (`crate::access`), the grants from the
//! plugin's `perm` table. A user missing from the access list has no rights.
//!
//! **Owner: work package F.**

use rynas_api_types::PrincipalKind;
use rynas_api_types::surveillance::{CameraRights, PermissionEntry};

use crate::access::AccessList;

/// `user`'s rights on `camera`.
pub fn rights(access: &AccessList, grants: &[PermissionEntry], user: &str, camera: u64) -> CameraRights {
    let Some(u) = access.user(user) else { return CameraRights::default() };
    if u.admin {
        return CameraRights::ALL;
    }
    grants
        .iter()
        .filter(|g| g.camera_id.is_none_or(|c| c == camera))
        .filter(|g| match g.kind {
            PrincipalKind::User => g.name == u.name,
            PrincipalKind::Group => u.groups.contains(&g.name),
        })
        .fold(CameraRights::default(), |acc, g| acc.union(g.rights))
}

/// Whether `user` is an administrator (creates and deletes cameras, edits settings and
/// permissions).
pub fn is_admin(access: &AccessList, user: &str) -> bool {
    access.user(user).is_some_and(|u| u.admin)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::surveillance::internal::{AccessFile, AccessUser};

    fn access() -> AccessList {
        let a = AccessList::default();
        a.replace(AccessFile {
            revision: 1,
            users: vec![
                AccessUser { name: "root".into(), groups: vec![], admin: true },
                AccessUser { name: "ann".into(), groups: vec!["family".into()], admin: false },
            ],
        });
        a
    }

    #[test]
    fn grants_add_up_and_admins_have_all() {
        let a = access();
        let live = CameraRights { live: true, ..Default::default() };
        let playback = CameraRights { playback: true, ..Default::default() };
        let grants = vec![
            PermissionEntry { camera_id: None, kind: PrincipalKind::Group, name: "family".into(), rights: live },
            PermissionEntry { camera_id: Some(2), kind: PrincipalKind::User, name: "ann".into(), rights: playback },
        ];
        assert_eq!(rights(&a, &grants, "root", 1), CameraRights::ALL);
        assert_eq!(rights(&a, &grants, "ann", 1), live);
        assert_eq!(rights(&a, &grants, "ann", 2), live.union(playback));
        assert_eq!(rights(&a, &grants, "bob", 2), CameraRights::default(), "unknown user");
        assert!(is_admin(&a, "root") && !is_admin(&a, "ann"));
    }
}
