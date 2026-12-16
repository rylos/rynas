//! The read-only SMB share of the backup versions (docs/backup/plan.md "Browsing backups (File
//! and SMB)"): its Samba section, in a file of its own that `smb.conf` includes (rendered by
//! the `backup` key), and where its FUSE mount goes.
//!
//! The share's folder is an empty folder until a client opens the share: Samba's
//! `root preexec` asks rynasd (`rynasctl backup-versions open`) to mount the versions there
//! and refuses the connection when that fails (`root preexec close`). rynasd unmounts it
//! after [`IDLE_S`] seconds without a request, closing the share's connections first.

use rynas_api_types::ADMIN_GROUPS;
use rynas_api_types::backup::VersionsShare;

/// The file `smb.conf` includes (`rynas_services::smb::VERSIONS_INCLUDE`).
pub const INCLUDE: &str = "/etc/samba/rynas-backup-versions.conf";
/// Where the versions are mounted (tmpfs: nothing on the data disks).
pub const MOUNTPOINT: &str = "/run/rynas/backup-versions";
/// The command of `root preexec` (`%u`: the connected user).
pub const OPEN_CMD: &str = "/usr/libexec/rynas/rynasctl backup-versions open '%u'";
/// Seconds without a request before the mount goes.
pub const IDLE_S: u64 = 600;

/// `valid users` of the share: the access list, else every administrators' group (an
/// administrator through `sudo` only is let in as well).
pub fn valid_users(access: &[String]) -> String {
    if access.is_empty() {
        ADMIN_GROUPS.iter().map(|g| format!("@{g}")).collect::<Vec<_>>().join(" ")
    } else {
        access.join(" ")
    }
}

/// The include file: the share when enabled, else only the header.
pub fn render(s: &VersionsShare) -> String {
    let mut t = String::from(
        "# The read-only SMB share of the backup versions, written by rynas (Backup settings).\n\
         # Mounted when a client opens it, unmounted after 10 minutes without use: do not edit.\n",
    );
    if !s.enabled || s.check().is_err() {
        return t;
    }
    let lines = [
        ("path", MOUNTPOINT.to_string()),
        ("comment", "Versions of the NAS backups (read only)".into()),
        ("browseable", "yes".into()),
        ("read only", "yes".into()),
        ("guest ok", "no".into()),
        ("valid users", valid_users(&s.access)),
        // the mount, before the connection is accepted (refused when it fails)
        ("root preexec", OPEN_CMD.into()),
        ("root preexec close", "yes".into()),
        // a FUSE folder that never changes: no extended attributes, DOS attributes, ACLs or
        // oplocks to keep (the global fruit/streams modules need xattrs)
        ("vfs objects", "catia".into()),
        ("ea support", "no".into()),
        ("store dos attributes", "no".into()),
        ("nt acl support", "no".into()),
        ("oplocks", "no".into()),
        ("level2 oplocks", "no".into()),
        ("strict locking", "no".into()),
    ];
    t.push_str(&format!("\n[{}]\n", s.name));
    for (k, v) in lines {
        t.push_str(&format!("   {k} = {v}\n"));
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_share_section() {
        let mut s = VersionsShare::default();
        assert!(!render(&s).contains('['), "off: only the header");
        s.enabled = true;
        let t = render(&s);
        assert!(t.contains("\n[Backup versions]\n   path = /run/rynas/backup-versions\n"), "{t}");
        assert!(t.contains("read only = yes"));
        assert!(t.contains("valid users = @rynas-admin @sudo\n"), "{t}");
        assert!(t.contains("root preexec = /usr/libexec/rynas/rynasctl backup-versions open '%u'\n"));
        assert!(t.contains("root preexec close = yes"));
        assert!(t.contains("oplocks = no") && t.contains("vfs objects = catia"));
        assert!(!t.contains("guest ok = yes"));
        s.access = vec!["anna".into(), "@rynas-admin".into()];
        assert!(render(&s).contains("valid users = anna @rynas-admin\n"));
        // a name Samba would misread is never written
        s.name = "bad]name".into();
        assert!(!render(&s).contains('['));
        s.name = "Versioni dei backup".into();
        assert!(render(&s).contains("[Versioni dei backup]"));
    }

    #[test]
    fn share_settings_are_checked() {
        let ok = VersionsShare { enabled: true, ..Default::default() };
        assert!(ok.check().is_ok());
        for bad in ["", " x", "a/b", "homes", "x".repeat(81).as_str(), "a%b"] {
            let s = VersionsShare { name: bad.into(), ..ok.clone() };
            assert_eq!(s.check().unwrap_err().0, "name", "{bad:?}");
        }
        let s = VersionsShare { access: vec!["Bad Name".into()], ..ok.clone() };
        assert_eq!(s.check().unwrap_err().0, "access");
        // another group: never, whatever the document came from (a restore, an import)
        let s = VersionsShare { access: vec!["@users".into()], ..ok.clone() };
        assert_eq!(s.check().unwrap_err().0, "access");
        let s = VersionsShare { access: vec!["@sudo".into(), "anna".into()], ..ok.clone() };
        assert!(s.check().is_ok());
        let s = VersionsShare { access: vec!["@rynas-admin".into(), "anna".into()], ..ok };
        assert!(s.check().is_ok());
    }
}
