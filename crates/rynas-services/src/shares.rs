//! `shares` domain: SMB shares and NFS exports of existing directories, the global SMB and
//! NFS settings, and the share × principal matrix rendered as POSIX ACLs.
//!
//! Files: `/etc/samba/smb.conf` (checked with `testparm -s` before it replaces the current
//! one), `/etc/avahi/services/rynas-smb.service`, `/etc/exports.d/rynas.exports`,
//! `/etc/nfs.conf.d/rynas.conf`. Reconcile: ACLs on the share roots, smbd/nmbd/wsdd2 and
//! nfs-server enabled or disabled, smbd reloaded (restarted when the listening setup
//! changes), `exportfs -ra`.
//!
//! Services whose unit is not installed are skipped with a log line: the configuration is
//! written anyway and takes effect when the package is installed.
//!
//! A share whose folder is missing (its volume failed or is unplugged) keeps its place: the
//! rest of the document can still change, the apply skips its ACL and its snapshot folder,
//! and the drift report shows it; only a new or moved share must find its folder
//! ([`Applier::validate_change`]). A folder reached through a symbolic link (one a user put
//! in its place, or above it) never gets an ACL or an NFS export: rynasd would write them as
//! root on the link's target. Principals the system does not know are left out of the ACL.
//!
//! `shares` follows `users`: members of a denied group are entries of their own in the ACL
//! (`u:<member>:---`), rewritten when an apply of the users changes them.
//!
//! Snapshot folders (`show_snapshots`): one mount unit per share and the target that pulls
//! them in ([`crate::snapview`]). At the end of a reconcile, shares that went away are either
//! recorded with their settings ([`crate::removed`]) or, when deleted with their folder
//! (`remove_folders`), removed with their snapshots ([`crate::folders::remove_folder`]).
//! Limit: a deleted folder cannot come back on rollback.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use rynas_api_types::{
    Access, CryptState, Permission, PrincipalKind, RsyncSettings, Share, ShareWarning, ShareWarningArgs, ShareWarningCode,
    SharesConfig, SmbPreset, SmbSettings, StateDrift, StateDriftArgs, StateDriftCode, StateDriftKind,
};
use rynas_config::files::HEADER_PREFIX;
use rynas_config::{Applier, ApplyCtx, Candidate, Invalid, ManagedFile};
use rynas_tasks::Cmd;
use serde_json::Value;

use crate::accounts::{Accounts, SysGroup, SysUser};
use crate::crypt::CryptHost;
use crate::host::{PathInfo, ShareHost, SubvolumeCreator};
use crate::perm::{AclPlan, acl_plan};
use crate::removed::RemovedShares;
use crate::validate::{self, account_name, one_line, share_name, share_path};
use crate::{folders, nfs, rsync, smb, snapview};

pub const SHARES_KEY: &str = "shares";

pub const SMBD: &str = "smbd.service";
pub const NMBD: &str = "nmbd.service";
pub const WSDD2: &str = "wsdd2.service";
pub const NFS_SERVER: &str = "nfs-server.service";
const SSHD: &str = crate::ssh::SERVICE;

pub fn parse(v: Option<&Value>) -> Result<SharesConfig, String> {
    match v {
        Some(v) => {
            serde_json::from_value(v.clone()).map_err(|e| format!("invalid shares document: {e}"))
        }
        None => Ok(SharesConfig::default()),
    }
}

pub struct SharesDomain {
    host: Arc<dyn ShareHost>,
    accounts: Arc<dyn Accounts>,
    /// Creates the subvolumes shares ask for; without it such shares are refused.
    subvolumes: Option<Arc<dyn SubvolumeCreator>>,
    /// Shares removed while their folder stayed.
    removed: Arc<RemovedShares>,
    /// Sizes of the folders without a share, cleared by every apply.
    sizes: Arc<crate::folders::SizeCache>,
    /// Sizes of the shares' folders, measured in the background; kept across applies.
    share_sizes: Arc<crate::folders::ShareSizeMeter>,
    /// Encrypted folders (D-CRYPT E1); in memory and empty unless set.
    crypt: Arc<dyn CryptHost>,
    /// The firewall (read only): its local networks are the rsync daemon's `hosts allow`
    /// when the settings list none; the private ranges without it.
    firewall: Option<Arc<crate::firewall::Firewall>>,
}

/// Snapshot folders of a document: mount unit → (share, share path, snapshot directory).
fn views(c: &SharesConfig) -> BTreeMap<String, (String, String, String)> {
    c.shares
        .iter()
        .filter_map(|s| {
            snapview::wanted(s)
                .map(|(p, d)| (snapview::unit_name(&p), (s.name.clone(), p, d)))
        })
        .collect()
}

/// The system's users and groups, read once for the ACLs of several shares.
struct Principals {
    users: Vec<SysUser>,
    groups: Vec<SysGroup>,
}

impl Principals {
    /// The ACL of a share with this group membership, and the principals of its matrix the
    /// system does not know (`@` before a group): they are left out, they grant nothing and
    /// an ACL entry cannot name them (a restored revision, an account removed outside rynas).
    fn acl(&self, s: &Share) -> (AclPlan, Vec<String>) {
        let (users, groups) = (&self.users, &self.groups);
        let known = |p: &Permission| match p.kind {
            PrincipalKind::User => users.iter().any(|u| u.name == p.name),
            PrincipalKind::Group => groups.iter().any(|g| g.name == p.name),
        };
        let (perms, unknown): (Vec<Permission>, Vec<Permission>) =
            s.permissions.iter().cloned().partition(|p| known(p));
        let groups_of = |u: &str| -> Vec<String> {
            let primary = users.iter().find(|x| x.name == u).map(|x| x.gid);
            groups
                .iter()
                .filter(|g| Some(g.gid) == primary || g.members.iter().any(|m| m == u))
                .map(|g| g.name.clone())
                .collect()
        };
        let members_of = |g: &str| -> Vec<String> {
            let Some(grp) = groups.iter().find(|x| x.name == g) else {
                return Vec::new();
            };
            let mut m: BTreeSet<String> = grp.members.iter().cloned().collect();
            m.extend(
                users
                    .iter()
                    .filter(|u| u.gid == grp.gid)
                    .map(|u| u.name.clone()),
            );
            m.into_iter().collect()
        };
        let unknown = unknown
            .into_iter()
            .map(|p| match p.kind {
                PrincipalKind::User => p.name,
                PrincipalKind::Group => format!("@{}", p.name),
            })
            .collect();
        (acl_plan(&perms, &groups_of, &members_of), unknown)
    }
}

/// The share denies a group: its members are user entries of the ACL, set from the
/// membership when the ACL is written.
fn denies_a_group(s: &Share) -> bool {
    s.permissions
        .iter()
        .any(|p| p.kind == PrincipalKind::Group && p.access == Access::Deny)
}

fn warn(code: ShareWarningCode) -> ShareWarning {
    ShareWarning {
        code,
        args: ShareWarningArgs::default(),
    }
}

/// English text of a remark (logs, CLI, `ShareStatus.warnings`).
pub fn warning_text(w: &ShareWarning) -> String {
    let a = &w.args;
    let path = a.path.as_deref().unwrap_or("");
    let volume = a.volume.as_deref().unwrap_or("");
    match w.code {
        ShareWarningCode::SubvolumeOnApply => format!(
            "{path} will be created as a subvolume of volume {volume} when the change is applied"
        ),
        ShareWarningCode::SubvolumeOnApplyNoCompression => format!(
            "{path} will be created as a subvolume of volume {volume}, without compression, when the change is applied"
        ),
        ShareWarningCode::SubvolumeOnApplyNocow => format!(
            "{path} will be created as a subvolume of volume {volume}, without copy-on-write, when the change is applied"
        ),
        ShareWarningCode::NocowSnapshots => format!(
            "{path} has no copy-on-write and a snapshot job: snapshots work, but data rewritten after a snapshot takes new space while the snapshot is kept"
        ),
        ShareWarningCode::NotSubvolume => format!(
            "{path} is not a btrfs subvolume: snapshots, previous versions and quotas need one"
        ),
        ShareWarningCode::ReadOnlyDisk => format!(
            "{path} is on a read-only disk: nothing can be written, and besides the permissions of the share those of its files apply"
        ),
        ShareWarningCode::ExtraOverrides => format!(
            "the SMB extra option '{}' overrides a setting of rynas",
            a.key.as_deref().unwrap_or("")
        ),
        ShareWarningCode::NfsUids => {
            "NFS (sec=sys) trusts client uids: clients must use the same uids as this NAS".into()
        }
        ShareWarningCode::NfsServiceOff => "NFS is disabled in the NFS service settings".into(),
        ShareWarningCode::SmbServiceOff => "SMB is disabled in the SMB service settings".into(),
        ShareWarningCode::TimemachineNoLimit => {
            "Time Machine without a size limit can fill the volume".into()
        }
        ShareWarningCode::MultiprotocolWithoutNfs => "the multi-protocol preset turns off SMB client caching; it is meant for shares also exported over NFS".into(),
        ShareWarningCode::NoPermissions => {
            "no permissions: the directory's own permissions apply (rynas does not set ACLs)".into()
        }
        ShareWarningCode::NoPermissionsRootOnly => format!(
            "no permissions and {path} belongs to root with no access for others: nobody but root can use this share; give users or groups access in its permissions"
        ),
        ShareWarningCode::PcBackupFolder => format!(
            "this folder overlaps {path}, the backup folder of the PC {}: the share is read-only in the file manager until the PC's backups move to a folder of their own",
            a.key.as_deref().unwrap_or("")
        ),
        ShareWarningCode::AllDenied => {
            "every entry denies access: nobody can use this share".into()
        }
        ShareWarningCode::SnapshotFolderNoJob => "the snapshot folder needs a snapshot job for this share: it appears once the share has one".into(),
        ShareWarningCode::SnapshotFolderNfs => "NFS clients see the snapshot folder only when the export includes the mounts below it (crossmnt)".into(),
        ShareWarningCode::CryptLocked => format!(
            "{path} is encrypted and locked: SMB and NFS clients cannot connect; apps and containers started while it is locked see an empty folder and must be restarted after it is unlocked"
        ),
        ShareWarningCode::RsyncServiceOff => "rsync is disabled in the rsync service settings".into(),
        ShareWarningCode::Other => String::new(),
    }
}

/// Since when (ms, whole seconds) rynas's `smb.conf` carries `multicast dns register = no`:
/// an smbd started before that still announces itself through Avahi (`_smb._tcp` and
/// `_device-info._tcp` under its NetBIOS name, `model=MacSamba`), which collides with
/// rynas's own service file, and only a restart stops it (Samba reads the parameter once, at
/// start: `source3/smbd/server.c`).
pub const SMBD_MDNS_MARKER: &str = "/var/lib/rynas/smbd-mdns-off";

/// Does smbd need a restart (not just a reload) to go from `a` to `b`?
fn smb_needs_restart(a: &SmbSettings, b: &SmbSettings) -> bool {
    a.interfaces != b.interfaces || a.netbios != b.netbios || a.min_protocol != b.min_protocol
}

fn smb_running(c: &SharesConfig) -> bool {
    c.smb.enabled
}

/// nmbd registers the NetBIOS name and wsdd2 announces the host name when they start: an
/// apply that changes the host name, or its rollback that puts it back, starts the ones in
/// use again once every domain reloaded (in a rollback the host name goes back after the
/// shares).
fn restart_announcers(c: &SharesConfig, ctx: &ApplyCtx) {
    if !ctx.hostname_changes() {
        return;
    }
    for (unit, on) in [(NMBD, c.smb.netbios), (WSDD2, c.smb.wsdd)] {
        if on {
            (ctx.log)(&format!("{unit} restarts for the host name"));
            ctx.restart_at_end(unit);
        }
    }
}

fn nfs_running(c: &SharesConfig) -> bool {
    c.nfs.enabled && c.shares.iter().any(|s| s.nfs.enabled)
}

impl SharesDomain {
    /// The running smbd was started before rynas's `multicast dns register = no` (marker
    /// [`SMBD_MDNS_MARKER`], written now when missing): it still announces itself.
    fn smbd_announces_itself(&self, ctx: &ApplyCtx) -> bool {
        let p = ctx.path(Path::new(SMBD_MDNS_MARKER));
        let since = match std::fs::read_to_string(&p)
            .ok()
            .and_then(|t| t.trim().parse::<i64>().ok())
        {
            Some(t) => t,
            None => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64 * 1000)
                    .unwrap_or(0);
                let _ = p
                    .parent()
                    .map(std::fs::create_dir_all)
                    .transpose()
                    .and_then(|_| std::fs::write(&p, format!("{now}\n")));
                now
            }
        };
        self.host
            .unit_started_ms(SMBD)
            .is_some_and(|started| started < since)
    }

    pub fn new(host: Arc<dyn ShareHost>, accounts: Arc<dyn Accounts>) -> Self {
        Self {
            host,
            accounts,
            subvolumes: None,
            removed: Arc::new(RemovedShares::memory()),
            sizes: Arc::default(),
            share_sizes: Arc::default(),
            crypt: Arc::new(crate::crypt::MemoryCrypt::default()),
            firewall: None,
        }
    }

    /// The firewall whose local networks the rsync daemon allows by default.
    pub fn with_firewall(mut self, f: Arc<crate::firewall::Firewall>) -> Self {
        self.firewall = Some(f);
        self
    }

    /// The rsync daemon's allowed networks when the settings list none: the firewall's local
    /// networks (the private ranges without a firewall).
    pub fn local_networks(&self) -> Vec<String> {
        self.firewall.as_ref().map_or_else(crate::firewall::private_networks, |f| f.local_networks())
    }

    /// Whether the internet may reach the rsync daemon through the firewall (no firewall:
    /// unknown, `false`).
    pub fn rsync_open_to_internet(&self) -> bool {
        self.firewall.as_ref().is_some_and(|f| f.open_to_internet("rsync"))
    }

    /// The shares with rsync on that the rsync service may serve now: the folder is there,
    /// not reached through a link, not a locked encrypted folder. `skip` hears the others.
    pub fn rsync_modules<'a>(&self, c: &'a SharesConfig, skip: &dyn Fn(&Share, &str)) -> Vec<&'a Share> {
        c.shares
            .iter()
            .filter(|s| s.rsync.enabled)
            .filter(|s| {
                // rsync reads `%VAR%` in a module's path
                let why = if s.path.contains('%') {
                    Some("the folder's path has a '%'")
                } else if self.crypt_closed(s) {
                    Some("the encrypted folder is locked")
                } else if !self.host.probe(&s.path).exists {
                    Some("the folder is missing")
                } else if self.host.through_link(&s.path) {
                    Some("the folder is reached through a symbolic link")
                } else {
                    None
                };
                if let Some(w) = why {
                    skip(s, w);
                }
                why.is_none()
            })
            .collect()
    }

    /// The rsync files of `c` (see [`crate::rsync`]).
    fn rsync_files(&self, c: &SharesConfig, ctx: &ApplyCtx) -> Vec<ManagedFile> {
        let log = |s: &Share, why: &str| (ctx.log)(&format!("share {}: {why}: not an rsync module", s.name));
        let modules = self.rsync_modules(c, &log);
        let hosts = rsync::hosts_allow(&c.rsync, &self.local_networks());
        let mut files = vec![
            ManagedFile::whole(rsync::CONF, rsync::render_conf(&c.rsync, &modules, &hosts), true),
            ManagedFile::whole(rsync::SOCKET_DROPIN, rsync::socket_dropin(&c.rsync), true),
        ];
        // the gate serves the modules over SSH only while this file is there
        files.push(if c.rsync.ssh {
            ManagedFile::whole(rsync::SSH_CONF, rsync::render_ssh_conf(&c.rsync, &modules), true)
        } else {
            ManagedFile::absent(rsync::SSH_CONF)
        });
        files.push(match rsync::service_dropin(&c.rsync) {
            Some(t) => ManagedFile::whole(rsync::SERVICE_DROPIN, t, true),
            None => ManagedFile::absent(rsync::SERVICE_DROPIN),
        });
        // only where sshd is installed (its drop-in folder exists); on or off, so a member of
        // rynas-rsync without a shell never gets more than the gate over SSH
        let sshd_dir = Path::new(rsync::SSHD_DROPIN).parent().unwrap_or(Path::new("/"));
        if ctx.path(sshd_dir).is_dir() {
            files.push(ManagedFile::whole(rsync::SSHD_DROPIN, rsync::sshd_dropin(c.rsync.ssh), false));
        } else {
            files.push(ManagedFile::absent(rsync::SSHD_DROPIN));
        }
        files
    }

    /// The rsync daemon's socket and the SSH service after the rsync files changed.
    fn reconcile_rsync(&self, from: &SharesConfig, to: &SharesConfig, ctx: &ApplyCtx) -> Result<(), String> {
        let units_changed = ctx.replaced(Path::new(rsync::SOCKET_DROPIN)) || ctx.replaced(Path::new(rsync::SERVICE_DROPIN));
        if units_changed {
            ctx.system.daemon_reload()?;
        }
        if to.rsync.enabled {
            if !self.host.unit_installed(rsync::SOCKET) {
                (ctx.log)(&format!("{} is not installed: skipped", rsync::SOCKET));
            } else {
                let was_on = from.rsync.enabled && ctx.system.unit_active(rsync::SOCKET).unwrap_or(false);
                // Debian's own daemon on the same port makes the socket fail: say so
                self.manage_unit(ctx, rsync::SOCKET, true).map_err(|e| {
                    if ctx.system.unit_active(rsync::DEBIAN_UNIT).unwrap_or(false) {
                        format!(
                            "{e}: {} (Debian's rsync daemon) is running and may hold the port: stop and disable it (systemctl disable --now {})",
                            rsync::DEBIAN_UNIT,
                            rsync::DEBIAN_UNIT
                        )
                    } else {
                        e
                    }
                })?;
                if was_on && ctx.replaced(Path::new(rsync::SOCKET_DROPIN)) {
                    // open transfers keep running in their own instances
                    (ctx.log)(&format!("restarting {} (port or limits changed)", rsync::SOCKET));
                    ctx.system.restart_unit(rsync::SOCKET)?;
                }
                if !ctx.rolling_back() {
                    self.rsync_self_test(&to.rsync, ctx)?;
                }
            }
        } else if from.rsync.enabled {
            self.manage_unit(ctx, rsync::SOCKET, false)?;
        }
        if ctx.replaced(Path::new(rsync::SSHD_DROPIN)) && ctx.system.unit_active(SSHD).unwrap_or(false) {
            (ctx.log)("reloading sshd (rsync over SSH changed)");
            ctx.system.reload_or_restart_unit(SSHD)?;
        }
        Ok(())
    }

    /// The daemon answers on the NAS itself: `rsync rsync://127.0.0.1:<port>/` (lists the
    /// modules, or nothing when they are not listed). Skipped when rsync is not installed.
    fn rsync_self_test(&self, s: &RsyncSettings, ctx: &ApplyCtx) -> Result<(), String> {
        let url = format!("rsync://127.0.0.1:{}/", s.port);
        (ctx.log)(&format!("rsync {url}"));
        match ctx.system.run(&Cmd::new(rsync::RSYNC_BIN).args(["--contimeout=10", "--timeout=20", &url]).timeout(std::time::Duration::from_secs(30))) {
            Ok(_) => Ok(()),
            Err(e) if e.contains("cannot start") => {
                (ctx.log)("rsync is not installed: check skipped");
                Ok(())
            }
            Err(e) => Err(format!("the rsync daemon does not answer on port {}: {e}", s.port)),
        }
    }

    /// The encrypted folders backend ([`crate::crypt::HostCrypt`] on the machine).
    pub fn with_crypt(mut self, c: Arc<dyn CryptHost>) -> Self {
        self.crypt = c;
        self
    }

    pub fn crypt(&self) -> &Arc<dyn CryptHost> {
        &self.crypt
    }

    /// An encrypted share whose folder is not unlocked now: its ACL cannot be read or written.
    pub fn crypt_closed(&self, s: &Share) -> bool {
        s.encrypted && self.crypt.state(&s.path) != CryptState::Unlocked
    }

    /// Writes the ACL of a share now (an encrypted folder right after its unlock: the apply
    /// skipped it while locked). Nothing for a share without permissions.
    pub fn write_acl(&self, s: &Share) -> Result<(), String> {
        if s.permissions.is_empty() {
            return Ok(());
        }
        let plan = self.acl_for(s)?;
        self.host.set_acl(&s.path, &plan)
    }

    /// Sizes of the folders without a share ([`crate::folders::unshared_folders`]).
    pub fn sizes(&self) -> &Arc<crate::folders::SizeCache> {
        &self.sizes
    }

    /// Sizes of the shares' folders ([`crate::folders::ShareSizeMeter`]).
    pub fn share_sizes(&self) -> &Arc<crate::folders::ShareSizeMeter> {
        &self.share_sizes
    }

    /// A disk under the volume mounted at `mount` sleeps ([`SubvolumeCreator::asleep`]).
    pub fn asleep(&self, mount: &str) -> bool {
        self.subvolumes.as_ref().is_some_and(|c| c.asleep(mount))
    }

    /// Where shares removed without their folder are recorded.
    pub fn with_removed(mut self, r: Arc<RemovedShares>) -> Self {
        self.removed = r;
        self
    }

    pub fn removed(&self) -> &Arc<RemovedShares> {
        &self.removed
    }

    /// The mounted rynas volumes (label, mount point), when this rynasd manages volumes.
    pub fn volumes(&self) -> Vec<(String, String)> {
        self.subvolumes
            .as_ref()
            .map(|c| c.volumes())
            .unwrap_or_default()
    }

    /// Lets shares ask for their subvolume ([`Share::subvolume`]).
    pub fn with_subvolumes(mut self, c: Arc<dyn SubvolumeCreator>) -> Self {
        self.subvolumes = Some(c);
        self
    }

    pub fn host(&self) -> &Arc<dyn ShareHost> {
        &self.host
    }

    /// The ACL of a share with the group membership of the system now (principals the
    /// system does not know left out).
    pub fn acl_for(&self, s: &Share) -> Result<AclPlan, String> {
        Ok(self.principals()?.acl(s).0)
    }

    /// The system's users and groups, read once for every share of a pass.
    fn principals(&self) -> Result<Principals, String> {
        Ok(Principals {
            groups: self.accounts.groups()?,
            users: self.accounts.users()?,
        })
    }

    /// Why rynasd must not write the ACL of `s` now (logged), `None` when it can: a locked
    /// encrypted folder (written at its unlock), a missing folder (its volume failed or is
    /// unplugged), a folder reached through a symbolic link (the ACL would land on its
    /// target).
    fn acl_blocked(&self, s: &Share, info: &PathInfo) -> Option<&'static str> {
        if self.crypt_closed(s) {
            Some("the encrypted folder is locked, set at its next unlock")
        } else if !info.exists || !info.is_dir {
            Some("the folder is missing, set by an apply once it is back")
        } else if info.symlink || self.host.through_link(&s.path) {
            Some("the folder is reached through a symbolic link: not set (share the folder it points to)")
        } else if info.read_only {
            Some("the disk is read-only: its own permissions stay as they are")
        } else {
            None
        }
    }

    /// Rewrites the ACLs that expand a denied group into entries of its members when they no
    /// longer match the membership (an apply of `users` alone changed it); the others, and
    /// the ones that match, are left alone. Problems are logged, never an error: they must
    /// not fail the apply of the users.
    fn refresh_deny_acls(&self, c: &SharesConfig, ctx: &ApplyCtx) {
        let shares: Vec<&Share> = c.shares.iter().filter(|s| denies_a_group(s)).collect();
        if shares.is_empty() {
            return;
        }
        let principals = match self.principals() {
            Ok(p) => p,
            Err(e) => {
                (ctx.log)(&format!("warning: ACLs of the shares that deny a group: {e}"));
                return;
            }
        };
        for s in shares {
            if self.acl_blocked(s, &self.host.probe(&s.path)).is_some() {
                continue;
            }
            let (plan, _) = principals.acl(s);
            match self.host.get_acl(&s.path) {
                Ok(Some(have)) if have == plan.canonical() => continue,
                Ok(_) => {}
                Err(e) => {
                    (ctx.log)(&format!("warning: {e}"));
                    continue;
                }
            }
            (ctx.log)(&format!("ACL of {} (group membership changed): {}", s.path, plan.spec()));
            if let Err(e) = self.host.set_acl(&s.path, &plan) {
                (ctx.log)(&format!("warning: {e}"));
            }
        }
    }

    /// Checks and normalizes a document (fills in NFS fsids).
    pub fn normalize(&self, mut c: SharesConfig) -> Result<SharesConfig, Invalid> {
        // global SMB
        let g = &mut c.smb;
        g.workgroup = g.workgroup.trim().to_ascii_uppercase();
        if !rynas_api_types::validate::workgroup(&g.workgroup) {
            return Err(Invalid::at(
                "workgroup",
                format!(
                    "invalid workgroup {:?}: 1-15 letters, digits, '-' or '_'",
                    g.workgroup
                ),
            ));
        }
        // smb.conf joins a line that ends with a backslash with the next one, which would
        // swallow the setting written after it: a trailing one is dropped (also from a value
        // saved before, which is never refused for it)
        g.server_string = smb::conf_text(g.server_string.trim());
        one_line(&g.server_string, 64)
            .map_err(|e| Invalid::at("server_string", format!("server string {e}")))?;
        if !["SMB2_10", "SMB3_00", "SMB3_11"].contains(&g.min_protocol.as_str()) {
            return Err(Invalid::at(
                "min_protocol",
                format!(
                    "invalid minimum protocol {:?}: SMB2_10, SMB3_00 or SMB3_11",
                    g.min_protocol
                ),
            ));
        }
        g.interfaces.sort();
        g.interfaces.dedup();
        if let Some(i) = g.interfaces.iter().find(|i| !validate::interface(i)) {
            return Err(Invalid::at(
                "interfaces",
                format!("invalid interface {i:?}"),
            ));
        }
        validate::smb_extra(&g.extra)
            .map_err(|e| Invalid::at("extra", format!("SMB extra options: {e}")))?;
        if g.homes.recycle.retention_days > 3650 {
            return Err(Invalid::at(
                "smb.homes.recycle.retention_days",
                "the recycle bin keeps items at most 3650 days",
            ));
        }
        if g.homes.enabled
            && let Some(sh) = c.shares.iter().find(|s| s.name.eq_ignore_ascii_case("homes"))
        {
            return Err(Invalid::at(
                "smb.homes",
                format!(
                    "share {} would hide the SMB home folders ([homes]): rename the share or keep the home folders off SMB",
                    sh.name
                ),
            ));
        }

        // global NFS
        let n = &c.nfs;
        if !(1..=128).contains(&n.threads) {
            return Err("NFS threads must be between 1 and 128".into());
        }
        let ports = [
            n.mountd_port,
            n.statd_port,
            n.statd_port.saturating_add(1),
            n.lockd_port,
        ];
        if ports.contains(&0) || ports.iter().collect::<BTreeSet<_>>().len() != ports.len() {
            return Err(
                "NFS ports must be different and not 0 (statd also uses its port + 1)".into(),
            );
        }

        // shares
        let mut names = BTreeSet::new();
        for s in &mut c.shares {
            s.name = s.name.trim().to_string();
            // as the server string: a trailing backslash would continue onto the next line
            s.description = smb::conf_text(s.description.trim());
            let name = s.name.clone();
            if !share_name(&name) {
                return Err(Invalid::at(
                    "name",
                    format!(
                        "invalid share name {name:?}: 1-64 letters, digits, '.', '_' or '-', starting with a letter or digit"
                    ),
                ));
            }
            if !names.insert(name.to_ascii_lowercase()) {
                return Err(Invalid::at(
                    "name",
                    format!("share {name} exists twice (names ignore case)"),
                ));
            }
            one_line(&s.description, 256).map_err(|e| {
                Invalid::at("description", format!("share {name}: description {e}"))
            })?;
            // a share that asks for its subvolume: the path is /<volume mount>/<name>; it
            // is created by the apply when it does not exist yet
            let mut info = if s.path.is_empty() {
                PathInfo::default()
            } else {
                self.host.probe(&s.path)
            };
            if let (Some(sv), false) = (&s.subvolume, info.exists) {
                let base = match &self.subvolumes {
                    Some(c) => c.volume_path(&sv.volume).map_err(|e| format!("share {name}: {e}")),
                    None => Err(format!("share {name}: subvolumes cannot be created by this rynasd")),
                };
                match base {
                    Ok(base) => {
                        let want = format!("{}/{name}", base.trim_end_matches('/'));
                        if s.path.is_empty() {
                            s.path = want.clone();
                            info = self.host.probe(&s.path);
                        }
                        if s.path != want {
                            return Err(Invalid::at(
                                "path",
                                format!(
                                    "share {name}: a subvolume on volume {} is created at {want}",
                                    sv.volume
                                ),
                            ));
                        }
                    }
                    Err(e) if s.path.is_empty() => return Err(Invalid::at("path", e)),
                    // a share saved before whose volume is missing now (a failed or unplugged
                    // disk): its folder comes back with the volume; a new share is refused
                    // without it (`validate_change`)
                    Err(_) => {}
                }
            }
            share_path(&s.path).map_err(|e| Invalid::at("path", format!("share {name}: {e}")))?;
            // encrypted folders (D-CRYPT E1): the mount point of a folder made by
            // `POST /crypt/folders`; a share on one is always marked encrypted. A share
            // marked by hand must be on one (`validate_change`: a share saved before keeps
            // its mark while its volume is missing)
            if self.crypt.state(&s.path) != CryptState::Missing {
                s.encrypted = true;
            }
            if s.encrypted {
                if s.subvolume.is_some() {
                    return Err(Invalid::at(
                        "subvolume",
                        format!("share {name}: an encrypted folder has its own ciphertext subvolume"),
                    ));
                }
                if s.show_snapshots {
                    return Err(Invalid::at(
                        "show_snapshots",
                        format!("share {name}: the snapshot folder is not available on an encrypted folder (its snapshots hold ciphertext)"),
                    ));
                }
            }
            // deduplication (D-DEDUP): nothing to share in a ciphertext, no extents to share
            // in a folder without copy-on-write
            s.dedup = rynas_api_types::dedup::normalize_share(s.dedup.take())
                .map_err(|e| Invalid::at("dedup", format!("share {name}: {e}")))?;
            if s.dedup.as_ref().is_some_and(|d| d.enabled) {
                if s.encrypted {
                    return Err(Invalid::at(
                        "dedup",
                        format!("share {name}: an encrypted folder cannot be deduplicated"),
                    ));
                }
                if s.subvolume.as_ref().is_some_and(|v| v.nocow) {
                    return Err(Invalid::at(
                        "dedup",
                        format!("share {name}: a folder without copy-on-write cannot be deduplicated"),
                    ));
                }
            }
            // a missing folder, or one that is no folder, is refused for a new or moved share
            // (`validate_change`); a share saved before keeps its place while its volume is
            // missing, so the rest of the document can still change (the drift report and
            // the apply's log show it). An unlocked encrypted folder is a FUSE mount
            if info.remote && !s.encrypted {
                return Err(Invalid::at(
                    "path",
                    format!(
                        "share {name}: {} is on a {} filesystem; shares must be on a local filesystem",
                        s.path, info.fs_type
                    ),
                ));
            }

            // permissions
            s.permissions
                .sort_by(|a, b| (a.kind, &a.name).cmp(&(b.kind, &b.name)));
            for w in s.permissions.windows(2) {
                if w[0].kind == w[1].kind && w[0].name == w[1].name {
                    return Err(Invalid::at(
                        "permissions",
                        format!(
                            "share {name}: {} is listed twice in the permissions",
                            w[0].name
                        ),
                    ));
                }
            }
            for p in &s.permissions {
                if !account_name(&p.name) {
                    return Err(Invalid::at(
                        "permissions",
                        format!("share {name}: invalid principal {:?}", p.name),
                    ));
                }
            }

            // SMB
            let smb = &mut s.smb;
            smb.veto_files.retain(|v| !v.trim().is_empty());
            for v in &smb.veto_files {
                if v.contains('/') || v.chars().any(char::is_control) || v.len() > 255 {
                    return Err(Invalid::at(
                        "smb.veto_files",
                        format!("share {name}: invalid veto pattern {v:?}"),
                    ));
                }
            }
            if smb.recycle.retention_days > 3650 {
                return Err(Invalid::at(
                    "smb.recycle.retention_days",
                    format!("share {name}: recycle retention is at most 3650 days"),
                ));
            }
            {
                let d = &smb.shadow_copy.snapshot_dir;
                if smb.shadow_copy.enabled && d.is_empty() {
                    return Err(Invalid::at(
                        "smb.shadow_copy.snapshot_dir",
                        format!("share {name}: previous versions need the snapshot directory"),
                    ));
                }
                // the snapshot folder's mount unit names it too, without its trailing '/'
                // (also with previous versions off)
                let used = smb.shadow_copy.enabled || s.show_snapshots;
                let d = if smb.shadow_copy.enabled { d.as_str() } else { d.trim_end_matches('/') };
                if used
                    && !d.is_empty()
                    && (!d.starts_with('/')
                        || d.chars().any(|c| c.is_control() || c == '"' || c == '\\')
                        || d[1..]
                            .split('/')
                            .any(|c| c.is_empty() || c == "." || c == ".."))
                {
                    return Err(Invalid::at(
                        "smb.shadow_copy.snapshot_dir",
                        format!("share {name}: invalid snapshot directory {d:?}"),
                    ));
                }
                let p = &smb.shadow_copy.prefix;
                if smb.shadow_copy.enabled
                    && !p.is_empty()
                    && !p
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
                {
                    return Err(Invalid::at(
                        "smb.shadow_copy.prefix",
                        format!("share {name}: invalid snapshot prefix {p:?}"),
                    ));
                }
            }
            let tm = smb.timemachine_max_size.trim().to_ascii_uppercase();
            if !tm.is_empty() {
                let digits = tm.trim_end_matches(['K', 'M', 'G', 'T', 'P']);
                if digits.is_empty()
                    || !digits.bytes().all(|b| b.is_ascii_digit())
                    || tm.len() - digits.len() > 1
                {
                    return Err(Invalid::at(
                        "smb.timemachine_max_size",
                        format!("share {name}: Time Machine size {tm:?} must look like 500G or 2T"),
                    ));
                }
            }
            smb.timemachine_max_size = tm;
            validate::smb_extra(&smb.extra).map_err(|e| {
                Invalid::at("smb.extra", format!("share {name}: SMB extra options: {e}"))
            })?;

            // NFS
            let nfs = &mut s.nfs;
            if nfs.enabled {
                if nfs.rules.is_empty() {
                    return Err(Invalid::at(
                        "nfs.rules",
                        format!("share {name}: NFS needs at least one client rule"),
                    ));
                }
                for r in &mut nfs.rules {
                    r.client = r.client.trim().to_string();
                    if !validate::nfs_client(&r.client) {
                        return Err(Invalid::at(
                            "nfs.rules",
                            format!("share {name}: invalid NFS client {:?}", r.client),
                        ));
                    }
                }
                nfs.fsid = nfs.fsid.trim().to_ascii_lowercase();
                if nfs.fsid.is_empty() {
                    nfs.fsid = info
                        .subvolume_uuid
                        .clone()
                        .unwrap_or_else(validate::new_uuid);
                }
                if !validate::uuid(&nfs.fsid) {
                    return Err(Invalid::at(
                        "nfs.fsid",
                        format!("share {name}: fsid {:?} is not a UUID", nfs.fsid),
                    ));
                }
            }
        }
        c.shares.sort_by_key(|s| s.name.to_ascii_lowercase());
        // folders deleted with their share: only for shares that are gone
        c.remove_folders
            .retain(|r| !c.shares.iter().any(|s| s.name.eq_ignore_ascii_case(&r.share)));
        c.remove_folders.sort_by(|a, b| a.share.cmp(&b.share));
        c.remove_folders.dedup_by(|a, b| a.share == b.share);
        for r in &c.remove_folders {
            if !share_name(&r.share) || share_path(&r.path).is_err() || r.path == "/" {
                return Err(Invalid::at(
                    "remove_folders",
                    format!("invalid folder removal {:?} {:?}", r.share, r.path),
                ));
            }
            for s in &r.snapshots {
                let prefix_ok = !s.prefix.is_empty()
                    && s.prefix
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
                if share_path(&s.dir).is_err() || s.dir == "/" || !prefix_ok {
                    return Err(Invalid::at(
                        "remove_folders",
                        format!("share {}: invalid snapshot directory {:?}", r.share, s.dir),
                    ));
                }
            }
        }
        let mut paths = BTreeSet::new();
        let mut fsids = BTreeSet::new();
        for s in c.shares.iter().filter(|s| s.nfs.enabled) {
            if !paths.insert(&s.path) {
                return Err(Invalid::at(
                    "path",
                    format!("{} is exported over NFS by two shares", s.path),
                ));
            }
            if !fsids.insert(&s.nfs.fsid) {
                return Err(Invalid::at(
                    "nfs.fsid",
                    format!("share {}: fsid {} is used twice", s.name, s.nfs.fsid),
                ));
            }
        }
        // rsync: the global settings, module limits
        rsync::validate_settings(&mut c.rsync, &crate::firewall::normal_net)
            .map_err(|(f, m)| Invalid::at(format!("rsync.{f}"), m))?;
        if let Some(s) = c.shares.iter().find(|s| s.rsync.max_connections > rsync::MAX_CONNECTIONS) {
            return Err(Invalid::at(
                "rsync.max_connections",
                format!("share {}: connections at once must be 0-{}", s.name, rsync::MAX_CONNECTIONS),
            ));
        }
        Ok(c)
    }

    /// Remarks about a share that do not block it, in English.
    pub fn warnings(&self, c: &SharesConfig, s: &Share) -> Vec<String> {
        self.warning_items(c, s).iter().map(warning_text).collect()
    }

    /// Remarks about a share that do not block it, with codes.
    pub fn warning_items(&self, c: &SharesConfig, s: &Share) -> Vec<ShareWarning> {
        self.warning_items_with(c, s, &self.host.probe(&s.path), None)
    }

    /// [`SharesDomain::warning_items`] with the facts of the share's folder the caller has
    /// already probed (the shares list probes each folder once) and, for an encrypted share,
    /// the state of its folder when already read (`None`: read here, only when encrypted).
    pub fn warning_items_with(&self, c: &SharesConfig, s: &Share, info: &PathInfo, crypt: Option<CryptState>) -> Vec<ShareWarning> {
        let mut w = Vec::new();
        let at_path = |code| ShareWarning {
            code,
            args: ShareWarningArgs {
                path: Some(s.path.clone()),
                ..Default::default()
            },
        };
        if let (Some(sv), false) = (&s.subvolume, info.exists) {
            w.push(ShareWarning {
                code: if sv.nocow {
                    ShareWarningCode::SubvolumeOnApplyNocow
                } else if sv.compression {
                    ShareWarningCode::SubvolumeOnApply
                } else {
                    ShareWarningCode::SubvolumeOnApplyNoCompression
                },
                args: ShareWarningArgs {
                    path: Some(s.path.clone()),
                    volume: Some(sv.volume.clone()),
                    key: None,
                },
            });
        }
        // an encrypted folder is a mount point; its ciphertext is the subvolume
        if s.encrypted {
            if matches!(crypt.unwrap_or_else(|| self.crypt.state(&s.path)), CryptState::Locked | CryptState::InUse) {
                w.push(at_path(ShareWarningCode::CryptLocked));
            }
        } else if info.exists && !info.subvolume {
            w.push(at_path(ShareWarningCode::NotSubvolume));
        }
        if info.read_only && !s.encrypted {
            w.push(at_path(ShareWarningCode::ReadOnlyDisk));
        }
        let managed: Vec<smb::Line> = smb::share_lines(
            &Share {
                smb: rynas_api_types::ShareSmb {
                    extra: String::new(),
                    ..s.smb.clone()
                },
                ..s.clone()
            },
            info.fs_type == "btrfs",
        );
        for k in smb::overridden_keys(&managed, &s.smb.extra) {
            w.push(ShareWarning {
                code: ShareWarningCode::ExtraOverrides,
                args: ShareWarningArgs {
                    key: Some(k),
                    ..Default::default()
                },
            });
        }
        if s.nfs.enabled {
            w.push(warn(ShareWarningCode::NfsUids));
            if !c.nfs.enabled {
                w.push(warn(ShareWarningCode::NfsServiceOff));
            }
        }
        if s.smb.enabled && !c.smb.enabled {
            w.push(warn(ShareWarningCode::SmbServiceOff));
        }
        if s.rsync.enabled && !c.rsync.enabled && !c.rsync.ssh {
            w.push(warn(ShareWarningCode::RsyncServiceOff));
        }
        if s.smb.preset == SmbPreset::Timemachine && s.smb.timemachine_max_size.is_empty() {
            w.push(warn(ShareWarningCode::TimemachineNoLimit));
        }
        if s.smb.preset == SmbPreset::Multiprotocol && !s.nfs.enabled {
            w.push(warn(ShareWarningCode::MultiprotocolWithoutNfs));
        }
        if s.permissions.is_empty() {
            // a new folder is made by rynasd (root, umask 077): nobody else gets in
            let new_folder = s.subvolume.is_some() && !info.exists;
            w.push(if new_folder || (info.exists && info.root_only) {
                at_path(ShareWarningCode::NoPermissionsRootOnly)
            } else {
                warn(ShareWarningCode::NoPermissions)
            });
        } else if s.permissions.iter().all(|p| p.access == Access::Deny) {
            w.push(warn(ShareWarningCode::AllDenied));
        }
        if s.show_snapshots {
            if snapview::wanted(s).is_none() {
                w.push(warn(ShareWarningCode::SnapshotFolderNoJob));
            } else if s.nfs.enabled && !s.nfs.crossmnt {
                w.push(warn(ShareWarningCode::SnapshotFolderNfs));
            }
        }
        w
    }

    /// Snapshot folders: stops the ones that go or change, then starts the wanted ones.
    fn reconcile_views(
        &self,
        from: &SharesConfig,
        to: &SharesConfig,
        ctx: &ApplyCtx,
    ) -> Result<(), String> {
        let (old, new) = (views(from), views(to));
        for (unit, (name, path, _)) in &old {
            if new.get(unit) == Some(&old[unit]) {
                continue;
            }
            (ctx.log)(&format!("snapshot folder of {name}: stopping {unit}"));
            if let Err(e) = ctx.system.stop_unit(unit) {
                (ctx.log)(&format!("{unit}: {e}"));
            }
            if !new.contains_key(unit) {
                self.host.remove_empty_dir(&snapview::mount_point(path));
            }
        }
        if old == new && new.is_empty() {
            return Ok(());
        }
        ctx.system.daemon_reload()?;
        if new.is_empty() {
            return Ok(());
        }
        ctx.system.set_unit_enabled(snapview::TARGET, true)?;
        for (unit, (name, path, dir)) in &new {
            // a share whose folder is missing (its volume failed or is unplugged): nothing to
            // show, and its snapshot directory must not be made on the disk below the
            // volume's mount point
            if !self.host.probe(path).exists {
                (ctx.log)(&format!("snapshot folder of {name}: {path} is missing, {unit} not started"));
                continue;
            }
            // the job's directory may come with the same apply (snapshots, after shares)
            self.host.ensure_dir(dir)?;
            if old.get(unit) != new.get(unit) || !ctx.system.unit_active(unit)? {
                (ctx.log)(&format!("snapshot folder of {name}: starting {unit}"));
                ctx.system.start_unit(unit)?;
            }
        }
        Ok(())
    }

    /// Shares deleted with their folder (the ones whose folder stays are recorded once the
    /// apply is committed: [`SharesDomain::record_removed`]).
    fn reconcile_removed(
        &self,
        from: &SharesConfig,
        to: &SharesConfig,
        ctx: &ApplyCtx,
    ) -> Result<(), String> {
        let volumes = self.volumes();
        for s in &from.shares {
            if to.shares.iter().any(|x| x.name == s.name) {
                continue;
            }
            match to
                .remove_folders
                .iter()
                .find(|r| r.share == s.name && r.path == s.path)
            {
                // a rollback takes back a share the failed apply added: a removal still
                // listed in the previous document ran when that one was applied, and must
                // not delete a folder shared again under the same name since
                Some(r) if ctx.rolling_back() => {
                    (ctx.log)(&format!("{}: the folder stays (rollback)", r.path));
                }
                Some(r) if to.shares.iter().any(|x| folders::is_within(&x.path, &r.path)) => {
                    (ctx.log)(&format!(
                        "{}: another share uses it, the folder stays",
                        r.path
                    ));
                }
                Some(r) => {
                    (ctx.log)(&format!(
                        "share {}: deleting {} with its snapshots",
                        s.name, r.path
                    ));
                    folders::remove_folder(
                        ctx.system,
                        self.host.as_ref(),
                        self.crypt.as_ref(),
                        &volumes,
                        &r.path,
                        &r.snapshots,
                        ctx.log,
                    )?;
                    self.removed.forget(&[&r.path])?;
                }
                None => {}
            }
        }
        Ok(())
    }

    /// Shares that went away while their folder stays are recorded with their settings;
    /// folders shared again are forgotten.
    fn record_removed(&self, from: &SharesConfig, to: &SharesConfig) {
        let now = rynas_tasks::now_ms();
        for s in &from.shares {
            if to.shares.iter().any(|x| x.name == s.name)
                || to.remove_folders.iter().any(|r| r.share == s.name && r.path == s.path)
            {
                continue;
            }
            if let Err(e) = self.removed.record(s, now) {
                tracing::warn!("recording the settings of the removed share {}: {e}", s.name);
            }
        }
        let paths: Vec<&str> = to.shares.iter().map(|s| s.path.as_str()).collect();
        if let Err(e) = self.removed.forget(&paths) {
            tracing::warn!("removed shares record: {e}");
        }
    }

    /// The folder of a new or moved share: it is a folder (or a subvolume the apply creates,
    /// on a mounted volume), and no symbolic link is in its place or above it (rynasd writes
    /// its ACL as root and the kernel exports it: through a link both would reach the target).
    fn check_new_folder(&self, s: &Share) -> Result<(), Invalid> {
        let name = &s.name;
        let info = self.host.probe(&s.path);
        if !info.exists {
            let Some(sv) = &s.subvolume else {
                return Err(Invalid::at(
                    "path",
                    format!("share {name}: {} does not exist", s.path),
                ));
            };
            let c = self.subvolumes.as_ref().ok_or_else(|| {
                Invalid::at("path", format!("share {name}: subvolumes cannot be created by this rynasd"))
            })?;
            c.volume_path(&sv.volume)
                .map_err(|e| Invalid::at("path", format!("share {name}: {e}")))?;
            return Ok(());
        }
        if !info.is_dir {
            return Err(Invalid::at(
                "path",
                format!("share {name}: {} is not a directory", s.path),
            ));
        }
        if info.symlink || self.host.through_link(&s.path) {
            return Err(Invalid::at(
                "path",
                format!(
                    "share {name}: {} is a symbolic link or inside one: share the folder it points to",
                    s.path
                ),
            ));
        }
        Ok(())
    }

    fn manage_unit(&self, ctx: &ApplyCtx, unit: &str, enabled: bool) -> Result<bool, String> {
        if !self.host.unit_installed(unit) {
            if enabled {
                (ctx.log)(&format!("{unit} is not installed: skipped"));
            }
            return Ok(false);
        }
        (ctx.log)(&format!(
            "{} {unit}",
            if enabled { "enabling" } else { "disabling" }
        ));
        ctx.system.set_unit_enabled(unit, enabled)?;
        Ok(true)
    }
}

impl Applier for SharesDomain {
    fn key(&self) -> &str {
        SHARES_KEY
    }

    fn order(&self) -> i32 {
        20
    }

    /// `smb.conf` names the host (`netbios name`): a new host name writes it again. The ACLs
    /// name the members of a denied group: a change of the users rewrites those.
    fn follows(&self, key: &str) -> bool {
        key == rynas_config::HOSTNAME_KEY || key == crate::users::USERS_KEY
    }

    /// The ACLs that expand a denied group, when the membership they were written with
    /// changed (only those that differ are written). A new host name: smbd reads the new
    /// `smb.conf`, nmbd and wsdd2 start again to announce it. Nothing else of the reconcile
    /// (subvolumes, other ACLs, snapshot folders, exports): a missing volume never stops a
    /// rename or a change of the users.
    fn follow_reload(&self, value: &Value, ctx: &ApplyCtx) -> Result<(), String> {
        let c = parse(Some(value))?;
        self.refresh_deny_acls(&c, ctx);
        if !ctx.hostname_changes() || !smb_running(&c) {
            return Ok(());
        }
        if ctx.system.unit_active(SMBD).unwrap_or(false) {
            (ctx.log)("reloading smbd for the host name");
            ctx.system.reload_or_restart_unit(SMBD)?;
        }
        restart_announcers(&c, ctx);
        Ok(())
    }

    /// Once the change is committed (a rolled back one leaves both as they were): the record
    /// of the removed shares, and the firewall's rsync row, which follows the port of the
    /// rsync daemon set here.
    fn committed(&self, old: Option<&Value>, new: Option<&Value>) {
        if let (Ok(from), Ok(to)) = (parse(old), parse(new)) {
            self.record_removed(&from, &to);
        }
        let (Some(fw), Some(c)) = (&self.firewall, new.and_then(|v| parse(Some(v)).ok())) else {
            return;
        };
        let port = rynas_api_types::firewall::FwPorts::one(rynas_api_types::firewall::FwProto::Tcp, c.rsync.port);
        match fw.follow_service_ports("rsync", &[port]) {
            Ok(true) => tracing::info!("firewall: the rsync row follows port {}", c.rsync.port),
            Ok(false) => {}
            Err(e) => tracing::warn!("firewall: the rsync row cannot follow port {}: {e}", c.rsync.port),
        }
    }

    fn templates(&self) -> Vec<(String, String)> {
        vec![
            (smb::TEMPLATE_SMB.into(), smb::SMB_CONF_TEMPLATE.into()),
            (smb::TEMPLATE_AVAHI.into(), smb::AVAHI_TEMPLATE.into()),
            (nfs::TEMPLATE_EXPORTS.into(), nfs::EXPORTS_TEMPLATE.into()),
            (nfs::TEMPLATE_NFS_CONF.into(), nfs::NFS_CONF_TEMPLATE.into()),
        ]
    }

    fn validate(&self, value: Value) -> Result<Value, Invalid> {
        let c = self.normalize(parse(Some(&value))?)?;
        serde_json::to_value(c).map_err(|e| e.to_string().into())
    }

    /// The folder of a new share, or of a share moved to another folder, is checked for
    /// what only new input refuses ([`validate::new_share_path`]) and must be there
    /// ([`SharesDomain::check_new_folder`]); a share marked encrypted by hand must be on an
    /// encrypted folder. A folder already shared keeps working while its volume is missing,
    /// and the rest of the document can still change.
    fn validate_change(&self, old: Option<&Value>, new: &Value) -> Result<(), Invalid> {
        let old = parse(old).unwrap_or_default();
        let new = parse(Some(new))?;
        for s in &new.shares {
            let before = old.shares.iter().find(|o| o.path == s.path);
            if s.encrypted
                && !before.is_some_and(|o| o.encrypted)
                && self.crypt.state(&s.path) == CryptState::Missing
            {
                return Err(Invalid::at(
                    "path",
                    format!("share {}: {} is not an encrypted folder: create it first", s.name, s.path),
                ));
            }
            if before.is_some() {
                continue;
            }
            validate::new_share_path(&s.path).map_err(|e| Invalid::at("path", format!("share {}: {e}", s.name)))?;
            self.check_new_folder(s)?;
        }
        Ok(())
    }

    fn render(&self, value: &Value, ctx: &ApplyCtx) -> Result<Vec<ManagedFile>, String> {
        let c = parse(Some(value))?;
        // the name of this apply when it changes the host name (the NetBIOS name follows it)
        let hostname = ctx.hostname().unwrap_or_default();
        let smb_shares: Vec<&Share> = c.shares.iter().filter(|s| s.smb.enabled).collect();
        let conf = smb::SmbConfCtx {
            global: smb::global_lines(&c.smb, &hostname),
            shares: smb_shares
                .iter()
                .map(|s| smb::SmbShareCtx {
                    name: s.name.clone(),
                    lines: smb::share_lines(s, self.host.probe(&s.path).fs_type == "btrfs"),
                })
                .chain(c.smb.homes.enabled.then(|| smb::SmbShareCtx {
                    name: "homes".into(),
                    lines: smb::homes_lines(&c.smb.homes),
                }))
                .collect(),
        };
        let mut files = vec![ManagedFile::whole(
            smb::SMB_CONF,
            ctx.render(smb::TEMPLATE_SMB, &to_value(&conf))?,
            true,
        )];
        if c.smb.enabled && c.smb.mdns && !smb_shares.is_empty() {
            let avahi = smb::AvahiCtx {
                model: smb::DEVICE_MODEL.into(),
                timemachine: smb_shares
                    .iter()
                    .filter(|s| s.smb.preset == SmbPreset::Timemachine)
                    .map(|s| s.name.clone())
                    .collect(),
            };
            // XML: no '#' header, the stored hash alone detects drift
            files.push(ManagedFile::whole(
                smb::AVAHI_SERVICE,
                ctx.render(smb::TEMPLATE_AVAHI, &to_value(&avahi))?,
                false,
            ));
        } else {
            files.push(ManagedFile::absent(smb::AVAHI_SERVICE));
        }
        let exports: Vec<String> = if c.nfs.enabled {
            c.shares
                .iter()
                .filter(|s| {
                    // the kernel would export the target of a link put in place of the
                    // folder (or above it), with the share's client rules
                    let linked = s.nfs.enabled && self.host.through_link(&s.path);
                    if linked {
                        (ctx.log)(&format!(
                            "share {}: {} is reached through a symbolic link: not exported over NFS",
                            s.name, s.path
                        ));
                    }
                    !linked
                })
                .filter_map(nfs::export_line)
                .collect()
        } else {
            Vec::new()
        };
        files.push(ManagedFile::whole(
            nfs::EXPORTS,
            ctx.render(
                nfs::TEMPLATE_EXPORTS,
                &serde_json::json!({ "exports": exports }),
            )?,
            true,
        ));
        files.push(ManagedFile::whole(
            nfs::NFS_CONF,
            ctx.render(nfs::TEMPLATE_NFS_CONF, &to_value(&nfs::conf_ctx(&c.nfs)))?,
            true,
        ));
        files.extend(self.rsync_files(&c, ctx));
        // snapshot folders: one mount unit each, the target, and our units that went away
        let wanted = views(&c);
        for (unit, (name, path, dir)) in &wanted {
            files.push(ManagedFile::whole(
                format!("{}/{unit}", snapview::UNIT_DIR),
                snapview::unit(name, path, dir),
                true,
            ));
        }
        let units: Vec<String> = wanted.keys().cloned().collect();
        files.push(ManagedFile::whole(
            format!("{}/{}", snapview::UNIT_DIR, snapview::TARGET),
            snapview::target(&units),
            true,
        ));
        if let Ok(rd) = std::fs::read_dir(ctx.path(Path::new(snapview::UNIT_DIR))) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if !name.ends_with(".mount") || wanted.contains_key(&name) {
                    continue;
                }
                let ours = std::fs::read_to_string(e.path()).is_ok_and(|t| {
                    t.starts_with(HEADER_PREFIX) && t.lines().any(|l| l == snapview::MARKER)
                });
                if ours {
                    files.push(ManagedFile::absent(format!(
                        "{}/{name}",
                        snapview::UNIT_DIR
                    )));
                }
            }
        }
        Ok(files)
    }

    fn check_files(&self, files: &[Candidate], ctx: &ApplyCtx) -> Result<(), String> {
        for c in files
            .iter()
            .filter(|c| c.file.path.as_os_str() == smb::SMB_CONF)
        {
            let staged = c.staged.to_string_lossy().into_owned();
            (ctx.log)(&format!("testparm -s {}", c.file.path.display()));
            match ctx.system.run(&Cmd::new("testparm").args(["-s", &staged])) {
                Ok(o) => {
                    let p = smb::testparm_problems(&o.stderr);
                    if !p.is_empty() {
                        return Err(format!("testparm: {}", p.join("; ")));
                    }
                }
                // Samba not installed: nothing can read the file yet
                Err(e) if e.contains("cannot start") => {
                    (ctx.log)("testparm is not installed (samba missing): check skipped")
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn reconcile(
        &self,
        from: Option<&Value>,
        to: Option<&Value>,
        ctx: &ApplyCtx,
    ) -> Result<(), String> {
        let Some(to) = to else {
            (ctx.log)("shares: no longer managed, services left as they are");
            return Ok(());
        };
        let from = parse(from)?;
        let to = parse(Some(to))?;
        // folders get shared, unshared, created or deleted: their sizes are measured again
        self.sizes.clear();

        // 0. subvolumes asked for by new shares (an empty one left by a failed apply is
        // harmless and reused by the next one)
        for s in &to.shares {
            let Some(sv) = &s.subvolume else { continue };
            if self.host.probe(&s.path).exists {
                continue;
            }
            let c = self
                .subvolumes
                .as_ref()
                .ok_or_else(|| format!("share {}: cannot create its subvolume", s.name))?;
            // the volume of a share saved before may be missing (failed, unplugged): its
            // folder comes back with it (a new share was refused without its volume)
            if let Err(e) = c.volume_path(&sv.volume) {
                (ctx.log)(&format!("share {}: {e}: its subvolume is not created", s.name));
                continue;
            }
            (ctx.log)(&format!(
                "creating subvolume {} on volume {}",
                s.path, sv.volume
            ));
            c.create(&s.path, sv.compression, sv.nocow, ctx.log)?;
        }

        // 1. ACLs first, so a share never appears with the wrong permissions (the users and
        // groups read once for all of them)
        let mut principals = None;
        for s in to.shares.iter().filter(|s| !s.permissions.is_empty()) {
            if let Some(why) = self.acl_blocked(s, &self.host.probe(&s.path)) {
                (ctx.log)(&format!("ACL of {}: {why}", s.path));
                continue;
            }
            if principals.is_none() {
                principals = Some(self.principals()?);
            }
            let Some(p) = principals.as_ref() else { continue };
            let (plan, unknown) = p.acl(s);
            if !unknown.is_empty() {
                (ctx.log)(&format!(
                    "ACL of {}: {} left out (not a user or group of this system)",
                    s.path,
                    unknown.join(", ")
                ));
            }
            (ctx.log)(&format!("ACL of {}: {}", s.path, plan.spec()));
            self.host.set_acl(&s.path, &plan)?;
        }

        // 1b. snapshot folders, before the services that show them
        self.reconcile_views(&from, &to, ctx)?;

        // 2. SMB
        if smb_running(&to) {
            if self.manage_unit(ctx, SMBD, true)? {
                if smb_needs_restart(&from.smb, &to.smb) {
                    (ctx.log)("restarting smbd (listening setup changed)");
                    ctx.system.restart_unit(SMBD)?;
                } else if self.smbd_announces_itself(ctx) {
                    // a restart cuts every open copy and Time Machine backup: only when no
                    // client is connected, else deferred to a later apply (review
                    // 2026-11-07, M7)
                    match self.host.smb_sessions() {
                        Some(n) if n > 0 => {
                            (ctx.log)(&format!(
                                "smbd restart deferred: {n} clients connected (it still announces itself through Avahi until a later apply restarts it)"
                            ));
                            ctx.system.reload_or_restart_unit(SMBD)?;
                        }
                        _ => {
                            (ctx.log)(
                                "restarting smbd once: it was started before rynas turned off its own mDNS announcement",
                            );
                            ctx.system.restart_unit(SMBD)?;
                        }
                    }
                } else {
                    ctx.system.reload_or_restart_unit(SMBD)?;
                }
            }
            if to.smb.netbios || from.smb.netbios {
                self.manage_unit(ctx, NMBD, to.smb.netbios)?;
            }
            self.manage_unit(ctx, WSDD2, to.smb.wsdd)?;
            restart_announcers(&to, ctx);
        } else if smb_running(&from) || ctx.system.unit_active(SMBD)? {
            // the Debian package starts smbd at install: "off" stops it even then
            self.manage_unit(ctx, SMBD, false)?;
            if from.smb.netbios {
                self.manage_unit(ctx, NMBD, false)?;
            }
            self.manage_unit(ctx, WSDD2, false)?;
        }

        // 3. NFS
        if self.host.unit_installed(NFS_SERVER) {
            if nfs_running(&to) {
                self.manage_unit(ctx, NFS_SERVER, true)?;
                if from.nfs != to.nfs && nfs_running(&from) {
                    (ctx.log)("restarting nfs-server (settings changed)");
                    ctx.system.restart_unit(NFS_SERVER)?;
                }
            }
            if nfs_running(&to) || nfs_running(&from) {
                (ctx.log)("exportfs -ra");
                // exportfs exports the other folders and exits 1 when a folder is missing
                // ("Failed to stat"): a share whose volume is missing must not fail the apply
                let missing: Vec<&str> = to
                    .shares
                    .iter()
                    .filter(|s| to.nfs.enabled && s.nfs.enabled && !self.host.probe(&s.path).exists)
                    .map(|s| s.path.as_str())
                    .collect();
                match ctx.system.output(&Cmd::new("exportfs").arg("-ra")) {
                    Ok(o) => {
                        for l in o.stderr.lines().filter(|l| !l.trim().is_empty()) {
                            (ctx.log)(&format!("exportfs: {l}"));
                        }
                        if !o.success() {
                            let why = format!(
                                "exportfs: exit code {}",
                                o.code.map_or_else(|| "none (killed)".to_string(), |c| c.to_string())
                            );
                            if missing.is_empty() {
                                return Err(why);
                            }
                            (ctx.log)(&format!("{why}: {} missing, the other folders are exported", missing.join(", ")));
                        }
                    }
                    Err(e) if !missing.is_empty() => {
                        (ctx.log)(&format!("{e}: {} missing, the other folders are exported", missing.join(", ")));
                    }
                    Err(e) => return Err(e),
                }
            }
            // also when it was never rynas's: the Debian package starts it at install, and an
            // "off" that leaves it serving would be shown as off while it runs
            if !nfs_running(&to) && (nfs_running(&from) || ctx.system.unit_active(NFS_SERVER)?) {
                self.manage_unit(ctx, NFS_SERVER, false)?;
            }
        } else if nfs_running(&to) {
            (ctx.log)(&format!("{NFS_SERVER} is not installed: skipped"));
        }

        // 4. rsync (the daemon reads its files at every connection: nothing to reload)
        self.reconcile_rsync(&from, &to, ctx)?;

        // 5. shares that went away, once no service uses their folder any more
        self.reconcile_removed(&from, &to, ctx)
    }


    fn health(&self, value: Option<&Value>, ctx: &ApplyCtx) -> Result<(), String> {
        let c = parse(value)?;
        if smb_running(&c) && self.host.unit_installed(SMBD) && !ctx.system.unit_active(SMBD)? {
            return Err(format!("{SMBD} is not active after the reload"));
        }
        if nfs_running(&c)
            && self.host.unit_installed(NFS_SERVER)
            && !ctx.system.unit_active(NFS_SERVER)?
        {
            // the kernel server may be unavailable (containers): not a reason to roll back SMB
            (ctx.log)(&format!("warning: {NFS_SERVER} is not active"));
        }
        if c.rsync.enabled && self.host.unit_installed(rsync::SOCKET) && !ctx.system.unit_active(rsync::SOCKET)? {
            return Err(format!("{} is not listening after the apply", rsync::SOCKET));
        }
        Ok(())
    }

    fn state_drift(
        &self,
        applied: Option<&Value>,
        _ctx: &ApplyCtx,
    ) -> Result<Vec<StateDrift>, String> {
        let Some(applied) = applied else {
            return Ok(Vec::new());
        };
        let c = parse(Some(applied))?;
        let mut out = Vec::new();
        // the users and groups read once for every share
        let mut principals = None;
        for s in &c.shares {
            let object = format!("share:{}", s.name);
            let info = self.host.probe(&s.path);
            if !info.exists {
                out.push(crate::drift(
                    SHARES_KEY,
                    object,
                    StateDriftKind::Missing,
                    StateDriftCode::SharePathMissing,
                    StateDriftArgs {
                        path: Some(s.path.clone()),
                        ..Default::default()
                    },
                ));
                continue;
            }
            // a folder reached through a link has no ACL of rynas to compare (none is written)
            if s.permissions.is_empty() || self.acl_blocked(s, &info).is_some() {
                continue;
            }
            if principals.is_none() {
                principals = Some(self.principals()?);
            }
            let Some(p) = principals.as_ref() else { continue };
            let want = p.acl(s).0.canonical();
            if let Some(have) = self.host.get_acl(&s.path)?
                && have != want
            {
                let extra = have.difference(&want).cloned().collect();
                let missing = want.difference(&have).cloned().collect();
                out.push(crate::drift(
                    SHARES_KEY,
                    object,
                    StateDriftKind::Mismatch,
                    StateDriftCode::ShareAclDiffers,
                    StateDriftArgs {
                        path: Some(s.path.clone()),
                        missing,
                        extra,
                        ..Default::default()
                    },
                ));
            }
        }
        Ok(out)
    }
}

/// Removes a principal from every permission matrix (used when a user or group is deleted).
pub fn drop_principal(c: &mut SharesConfig, kind: PrincipalKind, name: &str) -> bool {
    let mut changed = false;
    for s in &mut c.shares {
        let before = s.permissions.len();
        s.permissions
            .retain(|p| !(p.kind == kind && p.name == name));
        changed |= s.permissions.len() != before;
    }
    changed
}

fn to_value<T: serde::Serialize>(t: &T) -> Value {
    serde_json::to_value(t).unwrap_or(Value::Null)
}
