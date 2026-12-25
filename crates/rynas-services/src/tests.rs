//! Both domains in a real configuration store, on a scratch root, with the in-memory
//! system, accounts and filesystem.
//!
//! Golden files live in `src/golden/`; regenerate them with
//! `RYNAS_UPDATE_GOLDEN=1 cargo test -p rynas-services`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rynas_api_types::{
    Access, LocalGroup, LocalUser, NfsRule, NfsSquash, Permission, PrincipalKind,
    ShadowCopySettings, Share, ShareNfs, ShareSmb, SharesConfig, ShellAccess, SmbPreset,
    StateDriftKind, UsersConfig,
};
use rynas_config::{Config, ConfigError, ConfigOptions, MemorySystem};
use tempfile::TempDir;

use crate::accounts::{MemoryAccounts, Secret, SysUser};
use crate::host::MemoryShares;
use crate::users::set_password;
use crate::{SHARES_KEY, SharesDomain, USERS_KEY, UsersDomain};

struct Env {
    _dir: TempDir,
    root: PathBuf,
    sys: Arc<MemorySystem>,
    acc: Arc<MemoryAccounts>,
    host: Arc<MemoryShares>,
    creator: Arc<TestCreator>,
    removed: Arc<crate::removed::RemovedShares>,
    crypt: Arc<crate::crypt::MemoryCrypt>,
    cfg: Config,
}

/// Volume "vol1" mounted at /srv/vol1; created subvolumes appear in the memory filesystem.
struct TestCreator {
    host: Arc<MemoryShares>,
    calls: Mutex<Vec<String>>,
}

impl crate::SubvolumeCreator for TestCreator {
    fn volume_path(&self, volume: &str) -> Result<String, String> {
        match volume {
            "vol1" => Ok("/srv/vol1".into()),
            v => Err(format!("volume {v} is not mounted")),
        }
    }

    fn create(&self, path: &str, compression: bool, nocow: bool, _log: &dyn Fn(&str)) -> Result<(), String> {
        self.calls.lock().unwrap().push(if nocow {
            format!("{path} compression={compression} nocow")
        } else {
            format!("{path} compression={compression}")
        });
        self.host
            .add_dir(path, Some("99999999-2222-4333-8444-555555555555"));
        self.host.set_nocow(path, nocow);
        Ok(())
    }

    fn volumes(&self) -> Vec<(String, String)> {
        vec![("vol1".into(), "/srv/vol1".into())]
    }
}

fn env() -> Env {
    env_with(None)
}

/// [`env`] with the firewall the shares domain reads (the rsync daemon's local networks, its
/// port's row).
fn env_with(fw: Option<Arc<crate::firewall::Firewall>>) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(root.join("etc/samba")).unwrap();
    std::fs::write(
        root.join("etc/samba/smb.conf"),
        "# Debian default\n[global]\n",
    )
    .unwrap();
    let sys = Arc::new(MemorySystem::new("nas"));
    let acc = Arc::new(MemoryAccounts::new());
    let host = Arc::new(MemoryShares::new());
    for (p, uuid) in [
        (
            "/srv/vol1/docs",
            Some("11111111-2222-4333-8444-555555555555"),
        ),
        (
            "/srv/vol1/media",
            Some("66666666-7777-4888-9999-aaaaaaaaaaaa"),
        ),
        ("/srv/vol1/tm", None),
        ("/srv/vol1/scans", None),
    ] {
        host.add_dir(p, uuid);
    }
    let creator = Arc::new(TestCreator {
        host: host.clone(),
        calls: Mutex::new(Vec::new()),
    });
    let removed = Arc::new(crate::removed::RemovedShares::memory());
    let crypt = Arc::new(crate::crypt::MemoryCrypt::new(true).with_shares(host.clone()));
    let cfg = Config::open(
        ConfigOptions::new(dir.path().join("state"), &root),
        sys.clone(),
        vec![
            Arc::new(rynas_config::HostnameDomain::new()),
            Arc::new(UsersDomain::new(acc.clone())),
            Arc::new({
                let d = SharesDomain::new(host.clone(), acc.clone())
                    .with_subvolumes(creator.clone())
                    .with_removed(removed.clone())
                    .with_crypt(crypt.clone());
                match fw {
                    Some(f) => d.with_firewall(f),
                    None => d,
                }
            }),
        ],
    )
    .unwrap();
    Env {
        _dir: dir,
        root,
        sys,
        acc,
        host,
        creator,
        removed,
        crypt,
        cfg,
    }

}

fn apply(e: &Env) -> Result<u64, ConfigError> {
    let lines = Mutex::new(Vec::<String>::new());
    let r = e.cfg.apply(
        "admin",
        "admin",
        "test",
        &|l| lines.lock().unwrap().push(l.into()),
        &|| false,
    );
    if r.is_err() {
        eprintln!("apply log:\n{}", lines.lock().unwrap().join("\n"));
    }
    r
}

fn read(root: &Path, p: &str) -> String {
    std::fs::read_to_string(root.join(p.trim_start_matches('/'))).unwrap()
}

fn golden(name: &str, actual: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/golden")
        .join(name);
    if std::env::var_os("RYNAS_UPDATE_GOLDEN").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, actual).unwrap();
    }
    let want = std::fs::read_to_string(&path)
        .unwrap_or_else(|_| panic!("missing golden file {name}: run with RYNAS_UPDATE_GOLDEN=1"));
    assert_eq!(actual, want, "golden file {name} differs");
}

fn perm(kind: PrincipalKind, name: &str, access: Access) -> Permission {
    Permission {
        kind,
        name: name.into(),
        access,
    }
}

fn user(name: &str, groups: &[&str]) -> LocalUser {
    LocalUser {
        name: name.into(),
        full_name: format!("{} Test", name.to_uppercase()),
        groups: groups.iter().map(|g| g.to_string()).collect(),
        ..Default::default()
    }
}

fn group(name: &str) -> LocalGroup {
    LocalGroup {
        name: name.into(),
        gid: 0,
        description: format!("{name} group"),
    }
}

fn users_doc() -> UsersConfig {
    UsersConfig {
        users: vec![
            LocalUser {
                admin: true,
                shell: ShellAccess::Shell,
                ..user("alice", &["office"])
            },
            user("bob", &["office", "interns"]),
            LocalUser {
                shell: ShellAccess::Sftp,
                expires: Some("2030-01-31".into()),
                ..user("carol", &[])
            },
        ],
        groups: vec![group("office"), group("interns")],
        remove_homes: vec![],
        retired_ids: vec![],
    }
}

/// One share per preset; docs also over NFS.
fn shares_doc() -> SharesConfig {
    SharesConfig {
        shares: vec![
            Share {
                name: "docs".into(),
                path: "/srv/vol1/docs".into(),
                description: "Office documents".into(),
                smb: ShareSmb {
                    preset: SmbPreset::Multiprotocol,
                    shadow_copy: ShadowCopySettings {
                        enabled: true,
                        snapshot_dir: "/srv/vol1/.snapshots".into(),
                        prefix: String::new(),
                    },
                    ..Default::default()
                },
                nfs: ShareNfs {
                    enabled: true,
                    rules: vec![
                        NfsRule {
                            client: "192.168.1.0/24".into(),
                            ..Default::default()
                        },
                        NfsRule {
                            client: "backup.lan".into(),
                            read_only: true,
                            squash: NfsSquash::All,
                            anonuid: 1001,
                            anongid: 100,
                            sync: true,
                        },
                    ],
                    fsid: String::new(),
                    crossmnt: false,
                },
                permissions: vec![
                    perm(PrincipalKind::Group, "office", Access::Rw),
                    perm(PrincipalKind::User, "carol", Access::Ro),
                    perm(PrincipalKind::Group, "interns", Access::Deny),
                ],
                subvolume: None,
                show_snapshots: false,
                encrypted: false,
                dedup: None,
                rsync: rynas_api_types::ShareRsync { enabled: true, ..Default::default() },
            },
            Share {
                name: "media".into(),
                path: "/srv/vol1/media".into(),
                smb: ShareSmb {
                    preset: SmbPreset::Standard,
                    encryption_required: true,
                    extra: "strict sync = yes\n".into(),
                    ..Default::default()
                },
                permissions: vec![perm(PrincipalKind::Group, "office", Access::Ro)],
                ..Default::default()
            },
            Share {
                name: "TimeMachine".into(),
                path: "/srv/vol1/tm".into(),
                smb: ShareSmb {
                    preset: SmbPreset::Timemachine,
                    timemachine_max_size: "1t".into(),
                    recycle: rynas_api_types::RecycleSettings {
                        enabled: false,
                        retention_days: 0,
                    },
                    ..Default::default()
                },
                permissions: vec![perm(PrincipalKind::User, "alice", Access::Rw)],
                ..Default::default()
            },
            Share {
                name: "scans".into(),
                path: "/srv/vol1/scans".into(),
                smb: ShareSmb {
                    preset: SmbPreset::Hugefolders,
                    browseable: false,
                    ..Default::default()
                },
                ..Default::default()
            },
        ],
        ..Default::default()
    }
}

fn stage<T: serde::Serialize>(e: &Env, key: &str, v: &T) -> Result<bool, ConfigError> {
    e.cfg
        .stage("admin", key, Some(serde_json::to_value(v).unwrap()))
}

#[test]
fn users_and_shares_render_golden_files_and_acls() {
    let e = env();
    stage(&e, USERS_KEY, &users_doc()).unwrap();
    stage(&e, SHARES_KEY, &shares_doc()).unwrap();
    // the docs share is a subvolume: its UUID became the fsid
    let staged: SharesConfig = serde_json::from_value(
        e.cfg
            .pending_value("admin", SHARES_KEY)
            .unwrap()
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        staged.shares[0].nfs.fsid,
        "11111111-2222-4333-8444-555555555555"
    );
    assert_eq!(staged.shares[3].smb.timemachine_max_size, "1T");
    apply(&e).unwrap();

    golden("smb.conf", &read(&e.root, "/etc/samba/smb.conf"));
    golden(
        "rynas.exports",
        &read(&e.root, "/etc/exports.d/rynas.exports"),
    );
    golden("nfs.conf", &read(&e.root, "/etc/nfs.conf.d/rynas.conf"));
    golden(
        "rynas-smb.service",
        &read(&e.root, "/etc/avahi/services/rynas-smb.service"),
    );

    // accounts: groups before users, the special groups created on demand
    let log = e.acc.state().log.clone();
    let pos = |s: &str| {
        log.iter()
            .position(|l| l.starts_with(s))
            .unwrap_or_else(|| panic!("{s} not in {log:#?}"))
    };
    assert!(pos("groupadd rynas-admin") < pos("useradd alice"));
    assert!(pos("groupadd office (gid 1000)") < pos("useradd alice (uid 1000)"));
    assert!(pos("useradd carol") < pos("gpasswd: add carol to rynas-sftp"));
    assert!(log.contains(&"gpasswd: add alice to rynas-ssh".to_string()));
    let carol = e
        .acc
        .state()
        .users
        .iter()
        .find(|u| u.name == "carol")
        .cloned()
        .unwrap();
    assert_eq!(carol.shell, crate::users::NOLOGIN);
    assert_eq!(
        carol.expire_days,
        crate::validate::date_to_days("2030-01-31")
    );

    // ACLs: deny of interns expanded to bob, carol RO, office RW, alice in office
    let acls = e.host.state().acls.clone();
    let docs = &acls["/srv/vol1/docs"];
    for l in [
        "user:bob:---",
        "user:carol:r-x",
        "group:office:rwx",
        "group:interns:---",
        "default:group:office:rwx",
        "other::---",
    ] {
        assert!(docs.contains(l), "{l} missing in {docs:?}");
    }
    assert!(
        !acls.contains_key("/srv/vol1/scans"),
        "no matrix: ACL untouched"
    );

    // services: smbd enabled and reloaded, wsdd2 on, NFS exported
    let calls = e.sys.state().calls.clone();
    for c in [
        "run testparm -s",
        "run systemctl enable --now smbd.service",
        "reload smbd.service",
        "run systemctl enable --now wsdd2.service",
        "run systemctl enable --now nfs-server.service",
        "run exportfs -ra",
    ] {
        assert!(
            calls.iter().any(|x| x.starts_with(c)),
            "{c} not in {calls:#?}"
        );
    }
    assert!(
        !calls.iter().any(|x| x.contains("nmbd")),
        "NetBIOS stays off"
    );

    // no drift right after the apply
    let d = e.cfg.drift().unwrap();
    assert!(d.entries.is_empty(), "{:?}", d.entries);
    let state: Vec<_> = d
        .state
        .iter()
        .filter(|s| s.kind != StateDriftKind::MissingInSamba)
        .collect();
    assert!(state.is_empty(), "{state:?}");
    // SMB users without a password yet are reported
    assert_eq!(
        d.state
            .iter()
            .filter(|s| s.kind == StateDriftKind::MissingInSamba)
            .count(),
        3
    );
}

#[test]
fn rsync_service_renders_modules_socket_and_the_gate() {
    let e = env();
    std::fs::create_dir_all(e.root.join("etc/ssh/sshd_config.d")).unwrap();
    let mut users = users_doc();
    users.users[1].rsync = true; // bob: no shell
    users.users[2].rsync = true; // carol: SFTP
    stage(&e, USERS_KEY, &users).unwrap();
    let mut d = shares_doc();
    d.rsync = rynas_api_types::RsyncSettings {
        enabled: true,
        ssh: true,
        port: 8873,
        allow_from: vec!["192.0.2.0/24".into()],
        send_limit_kib: 2048,
        ..Default::default()
    };
    stage(&e, SHARES_KEY, &d).unwrap();
    apply(&e).unwrap();

    let conf = read(&e.root, crate::rsync::CONF);
    assert!(conf.contains("hosts allow = 127.0.0.0/8 ::1 192.0.2.0/24\n"), "{conf}");
    assert!(conf.contains("\n[docs]\npath = /srv/vol1/docs\n"), "{conf}");
    assert!(conf.contains("auth users = @interns:deny, @office:rw, carol:ro\n"), "{conf}");
    assert!(!conf.contains("[media]"), "rsync off for media: {conf}");
    assert!(read(&e.root, crate::rsync::SSH_CONF).contains("[docs]"));
    assert!(read(&e.root, crate::rsync::SOCKET_DROPIN).contains("ListenStream=8873"));
    assert!(read(&e.root, crate::rsync::SERVICE_DROPIN).contains("--bwlimit=2048"));
    let sshd = read(&e.root, crate::rsync::SSHD_DROPIN);
    assert!(sshd.contains("Match Group rynas-rsync,!rynas-ssh") && sshd.contains("    AllowGroups rynas-rsync\n"), "{sshd}");
    assert!(!sshd.contains("DenyGroups"), "{sshd}");
    let calls = e.sys.state().calls.clone();
    for c in ["run systemctl daemon-reload", "run systemctl enable --now rynas-rsyncd.socket", "run /usr/bin/rsync --contimeout=10 --timeout=20 rsync://127.0.0.1:8873/"] {
        assert!(calls.iter().any(|x| x.starts_with(c)), "{c} not in {calls:#?}");
    }
    // users with rsync access: the group, the gate as login shell when they have no shell
    let log = e.acc.state().log.clone();
    assert!(log.contains(&"gpasswd: add bob to rynas-rsync".to_string()), "{log:#?}");
    let shell = |n: &str| e.acc.state().users.iter().find(|u| u.name == n).unwrap().shell.clone();
    assert_eq!(shell("bob"), crate::users::RSYNC_SHELL);
    assert_eq!(shell("carol"), crate::users::RSYNC_SHELL);
    assert_eq!(shell("alice"), crate::users::LOGIN_SHELL);
    // the users read back from the system keep their rsync access and shell level
    let back = {
        let st = e.acc.state();
        crate::users::import_from(&st.users, &st.groups, None)
    };
    let bob = back.users.iter().find(|u| u.name == "bob").unwrap();
    assert!(bob.rsync && bob.shell == ShellAccess::None);

    // no drift after the apply
    assert!(e.cfg.drift().unwrap().entries.is_empty());

    // a password, then bob loses rsync access: his line goes
    let mut m = std::collections::BTreeMap::new();
    m.insert("bob".to_string(), "bob-password-1".to_string());
    m.insert("carol".to_string(), "carol-password".to_string());
    crate::rsync::write_secrets(&e.root, &m).unwrap();
    users.users[1].rsync = false;
    stage(&e, USERS_KEY, &users).unwrap();
    apply(&e).unwrap();
    assert_eq!(crate::rsync::read_secrets(&e.root).keys().collect::<Vec<_>>(), ["carol"]);
    assert_eq!(shell("bob"), crate::users::NOLOGIN);

    // off: the socket goes, the SSH files go
    e.sys.state().calls.clear();
    d.rsync.enabled = false;
    d.rsync.ssh = false;
    stage(&e, SHARES_KEY, &d).unwrap();
    apply(&e).unwrap();
    assert!(!e.root.join(crate::rsync::SSH_CONF.trim_start_matches('/')).exists());
    // the sshd restrictions stay with rsync over SSH off: the gate only, no forwarding, and
    // members without SFTP refused (no longer allowed by AllowGroups)
    let sshd = read(&e.root, crate::rsync::SSHD_DROPIN);
    assert!(sshd.contains("Match Group rynas-rsync,!rynas-ssh\n    ForceCommand ") && sshd.contains("    DisableForwarding yes\n"), "{sshd}");
    assert!(!sshd.contains("AllowGroups") && sshd.contains("    DenyGroups rynas-rsync\n"), "{sshd}");
    let calls = e.sys.state().calls.clone();
    assert!(calls.iter().any(|x| x.starts_with("run systemctl disable --now rynas-rsyncd.socket")), "{calls:#?}");
}

/// The rsync daemon's default `hosts allow` (the firewall's local networks) is written again
/// when the firewall's networks change, and the firewall's rsync row follows the daemon's port.
#[test]
fn rsync_follows_the_firewall_networks_and_the_port_row_follows_rsync() {
    use rynas_api_types::firewall::{FwAllow, FwPorts, FwProto, FwRule, FwRuleKind, FwZone};
    let d = tempfile::tempdir().unwrap();
    let run = Arc::new(crate::firewall::fake::FakeRunner::new(d.path().join("fake")));
    let fw = Arc::new(crate::firewall::Firewall::new(d.path().join("state"), run));
    let e = env_with(Some(fw.clone()));
    stage(&e, USERS_KEY, &users_doc()).unwrap();
    let mut doc = shares_doc();
    doc.rsync = rynas_api_types::RsyncSettings { enabled: true, ..Default::default() };
    stage(&e, SHARES_KEY, &doc).unwrap();
    apply(&e).unwrap();
    let net = "198.51.100.0/24";
    assert!(!read(&e.root, crate::rsync::CONF).contains(net));
    // nothing changed: nothing written
    assert!(!e.cfg.rerender(SHARES_KEY, &|_| {}).unwrap());

    // a local network added in the firewall (and a row for the rsync service)
    let mut s = fw.state(None, vec![], &[]).settings;
    s.local_networks.push(net.into());
    s.rules.insert(0, FwRule {
        id: "svc:rsync".into(),
        kind: FwRuleKind::Service,
        label: String::new(),
        ports: vec![FwPorts::one(FwProto::Tcp, 873)],
        allow: FwAllow { zones: vec![FwZone::Lan], addresses: vec![] },
    });
    s.enabled = false;
    fw.apply(s, None, "admin", None).unwrap();
    assert!(e.cfg.rerender(SHARES_KEY, &|_| {}).unwrap());
    let conf = read(&e.root, crate::rsync::CONF);
    let hosts = conf.lines().find(|l| l.starts_with("hosts allow =")).unwrap();
    assert!(hosts.contains(net), "{conf}");
    assert!(!e.cfg.rerender(SHARES_KEY, &|_| {}).unwrap());
    assert!(e.cfg.drift().unwrap().entries.is_empty());

    // the daemon's port changes: the row follows once the apply is committed
    doc.rsync.port = 8873;
    stage(&e, SHARES_KEY, &doc).unwrap();
    apply(&e).unwrap();
    let saved = fw.saved().unwrap();
    let row = saved.rules.iter().find(|r| r.id == "svc:rsync").unwrap();
    assert_eq!(row.ports, [FwPorts::one(FwProto::Tcp, 8873)]);
}

#[test]
fn testparm_failure_aborts_and_keeps_the_files() {
    let e = env();
    stage(&e, USERS_KEY, &users_doc()).unwrap();
    stage(&e, SHARES_KEY, &shares_doc()).unwrap();
    e.sys.state().fail_programs.push("testparm".into());
    let err = apply(&e).unwrap_err();
    assert!(err.to_string().contains("validation failed"), "{err}");
    assert_eq!(
        read(&e.root, "/etc/samba/smb.conf"),
        "# Debian default\n[global]\n"
    );
    assert!(!e.root.join("etc/samba/smb.conf.rynas-new").exists());
    assert!(!e.root.join("etc/exports.d/rynas.exports").exists());
    // validation runs before any system change
    assert!(e.acc.state().log.is_empty());
    assert!(e.host.state().acls.is_empty());
    assert_eq!(
        e.cfg.pending("admin").unwrap().changes.len(),
        2,
        "still pending"
    );
}

#[test]
fn a_failing_share_rolls_the_users_back() {
    let e = env();
    stage(&e, USERS_KEY, &users_doc()).unwrap();
    stage(&e, SHARES_KEY, &shares_doc()).unwrap();
    e.host.state().fail_acl.push("/srv/vol1/media".into());
    let err = apply(&e).unwrap_err();
    assert!(err.to_string().contains("Operation not supported"), "{err}");
    let st = e.acc.state();
    assert!(
        st.users.is_empty(),
        "users created by the failed apply are removed: {:?}",
        st.users
    );
    assert!(!st.groups.iter().any(|g| g.name == "office"));
    assert_eq!(
        read(&e.root, "/etc/samba/smb.conf"),
        "# Debian default\n[global]\n"
    );
}

/// An account of the system adopted by an apply that fails was there before it: the rollback
/// leaves it (and its group), and deletes only what the apply created.
#[test]
fn a_rolled_back_adoption_keeps_the_account() {
    use crate::Accounts;
    let e = env();
    {
        let mut s = e.acc.state();
        s.groups.push(crate::accounts::SysGroup { name: "family".into(), gid: 1500, members: vec!["zoe".into()] });
        s.users.push(SysUser {
            name: "zoe".into(),
            uid: 1500,
            gid: 100,
            home: "/home/zoe".into(),
            shell: "/bin/bash".into(),
            ..Default::default()
        });
    }
    let mut doc = users_doc();
    let sys = crate::users::import_from(&e.acc.users().unwrap(), &e.acc.groups().unwrap(), None);
    crate::users::adopt(&mut doc, &sys, rynas_api_types::IdKind::User, &["zoe".into()]).unwrap();
    stage(&e, USERS_KEY, &doc).unwrap();
    stage(&e, SHARES_KEY, &shares_doc()).unwrap();
    e.host.state().fail_acl.push("/srv/vol1/media".into());
    apply(&e).unwrap_err();
    let st = e.acc.state();
    let left: Vec<&str> = st.users.iter().map(|u| u.name.as_str()).collect();
    assert_eq!(left, ["zoe"], "{:?}", st.log);
    assert!(st.groups.iter().any(|g| g.name == "family") && !st.groups.iter().any(|g| g.name == "office"));
}

#[test]
fn user_lifecycle_and_password_transaction() {
    let e = env();
    stage(&e, USERS_KEY, &users_doc()).unwrap();
    apply(&e).unwrap();

    // password: chpasswd first, then the Samba account
    e.acc.state().log.clear();
    set_password(
        e.acc.as_ref(),
        "bob",
        &Secret::new("correct horse"),
        true,
        false,
        &|_| {},
    )
    .unwrap();
    assert_eq!(
        e.acc.state().log,
        [
            "chpasswd: new password for bob",
            "pdbedit: Samba account for bob"
        ]
    );
    // a second change goes through smbpasswd (the Samba account exists)
    set_password(
        e.acc.as_ref(),
        "bob",
        &Secret::new("battery staple"),
        true,
        false,
        &|_| {},
    )
    .unwrap();
    assert_eq!(e.acc.state().samba_pw["bob"], "hash(battery staple)");

    // Samba failure: the shadow password goes back to what it was
    let before = e.acc.state().shadow["alice"].clone();
    e.acc.state().fail.push("pdbedit-add".into());
    let err = set_password(
        e.acc.as_ref(),
        "alice",
        &Secret::new("new password"),
        true,
        false,
        &|_| {},
    )
    .unwrap_err();
    assert!(err.contains("Linux password was not changed"), "{err}");
    let log = e.acc.state().log.clone();
    assert_eq!(
        &log[log.len() - 3..],
        [
            "chpasswd: new password for alice",
            "pdbedit: Samba account for alice",
            "chpasswd: previous password of alice restored"
        ]
    );
    assert_eq!(e.acc.state().shadow["alice"], before);
    e.acc.state().fail.clear();
    // rules
    assert!(
        set_password(
            e.acc.as_ref(),
            "bob",
            &Secret::new("short"),
            true,
            false,
            &|_| {}
        )
        .is_err()
    );
    assert!(
        set_password(
            e.acc.as_ref(),
            "nobody",
            &Secret::new("long enough"),
            true,
            false,
            &|_| {}
        )
        .is_err()
    );

    // modify: disable bob, take him out of interns, no SMB for carol
    let mut doc = users_doc();
    doc.users[1].disabled = true;
    doc.users[1].groups = vec!["office".into()];
    doc.users[2].smb = false;
    e.acc.state().log.clear();
    stage(&e, USERS_KEY, &doc).unwrap();
    apply(&e).unwrap();
    let log = e.acc.state().log.clone();
    assert!(
        log.contains(&"usermod bob: disabled".to_string()),
        "{log:#?}"
    );
    assert!(log.contains(&"gpasswd: remove bob from interns".to_string()));
    assert!(log.contains(&"pdbedit: Samba account of bob disabled".to_string()));
    assert_eq!(
        e.acc
            .state()
            .users
            .iter()
            .find(|u| u.name == "bob")
            .unwrap()
            .expire_days,
        Some(1)
    );

    // a user created outside rynas is reported, not touched
    e.acc.state().users.push(SysUser {
        name: "eve".into(),
        uid: 1500,
        gid: 100,
        home: "/home/eve".into(),
        shell: "/bin/bash".into(),
        ..Default::default()
    });
    let d = e.cfg.drift().unwrap();
    assert!(
        d.state
            .iter()
            .any(|s| s.object == "user:eve" && s.kind == StateDriftKind::Unmanaged)
    );
    assert!(
        d.state
            .iter()
            .any(|s| s.object == "user:alice" && s.kind == StateDriftKind::MissingInSamba)
    );
    // each drift carries a code and the values of its English text
    let eve = d.state.iter().find(|s| s.object == "user:eve").unwrap();
    assert_eq!(eve.detail_code, Some(rynas_api_types::StateDriftCode::UserUnmanaged));
    assert_eq!(eve.detail_args.name.as_deref(), Some("eve"));
    assert_eq!(eve.detail_args.id, Some(1500));
    assert_eq!(eve.detail, "eve (uid 1500) was created outside rynas");
    assert!(d.state.iter().all(|s| s.detail_code.is_some() && !s.detail.is_empty()));

    // delete bob with his home, and the interns group
    let mut doc2 = doc.clone();
    doc2.users.retain(|u| u.name != "bob");
    doc2.groups.retain(|g| g.name != "interns");
    doc2.remove_homes = vec!["bob".into()];
    e.acc.state().log.clear();
    stage(&e, USERS_KEY, &doc2).unwrap();
    apply(&e).unwrap();
    let log = e.acc.state().log.clone();
    // the Samba account goes after the user (a failed userdel keeps it)
    assert_eq!(
        log,
        [
            "userdel bob (home removed)",
            "pdbedit: Samba account of bob removed",
            "groupdel interns"
        ]
    );
    assert!(
        e.acc.state().users.iter().any(|u| u.name == "eve"),
        "unmanaged user kept"
    );
}

/// userdel refuses a user with processes (an open SMB session): the apply rolls back and the
/// user keeps the Samba account, which was not touched yet.
#[test]
fn a_failed_userdel_keeps_the_samba_account() {
    let e = env();
    stage(&e, USERS_KEY, &users_doc()).unwrap();
    apply(&e).unwrap();
    set_password(e.acc.as_ref(), "bob", &Secret::new("correct horse"), true, false, &|_| {}).unwrap();
    let mut doc = users_doc();
    doc.users.retain(|u| u.name != "bob");
    stage(&e, USERS_KEY, &doc).unwrap();
    e.acc.state().fail.push("userdel".into());
    apply(&e).unwrap_err();
    let st = e.acc.state();
    assert!(st.users.iter().any(|u| u.name == "bob"));
    assert!(st.samba.as_ref().is_some_and(|m| m.contains_key("bob")), "{:?}", st.samba);
    assert!(!st.log.iter().any(|l| l == "pdbedit: Samba account of bob removed"), "{:?}", st.log);
}

/// A new account gets one past the highest id in use, so a deleted account's id (on its
/// files and in copied ACL entries) does not go to the next new one at once.
#[test]
fn new_accounts_never_take_a_deleted_accounts_id_at_once() {
    use crate::users::next_free_id;
    use rynas_api_types::{LOCAL_ID_MAX, LOCAL_ID_MIN};
    let set = |v: &[u32]| v.iter().copied().collect::<std::collections::BTreeSet<u32>>();
    assert_eq!(next_free_id(&set(&[])), Some(LOCAL_ID_MIN));
    // 1001 was bob's: dave gets 1003, not 1001
    assert_eq!(next_free_id(&set(&[100, 1000, 1002])), Some(1003));
    // system ids outside the range do not count
    assert_eq!(next_free_id(&set(&[0, 65534])), Some(LOCAL_ID_MIN));
    // the top taken: the lowest free one
    assert_eq!(next_free_id(&set(&[LOCAL_ID_MIN, LOCAL_ID_MAX])), Some(LOCAL_ID_MIN + 1));
    let full: std::collections::BTreeSet<u32> = (LOCAL_ID_MIN..=LOCAL_ID_MAX).collect();
    assert_eq!(next_free_id(&full), None);

    // through the domain: carol (1002) stays, bob (1001) goes, dave comes
    let e = env();
    stage(&e, USERS_KEY, &users_doc()).unwrap();
    apply(&e).unwrap();
    let mut doc: UsersConfig = serde_json::from_value(e.cfg.current(USERS_KEY).unwrap().unwrap()).unwrap();
    doc.users.retain(|u| u.name != "bob");
    stage(&e, USERS_KEY, &doc).unwrap();
    apply(&e).unwrap();
    doc.users.push(user("dave", &[]));
    stage(&e, USERS_KEY, &doc).unwrap();
    apply(&e).unwrap();
    let uid = |n: &str| e.acc.state().users.iter().find(|u| u.name == n).map(|u| u.uid);
    assert_eq!((uid("bob"), uid("carol"), uid("dave")), (None, Some(1002), Some(1003)));
}

#[test]
fn a_share_can_ask_for_its_subvolume() {
    let e = env();
    stage(&e, USERS_KEY, &users_doc()).unwrap();
    let mut d = shares_doc();
    d.shares.push(Share {
        name: "video".into(),
        subvolume: Some(rynas_api_types::ShareSubvolume {
            volume: "vol1".into(),
            compression: false,
            nocow: false,
        }),
        ..Default::default()
    });
    stage(&e, SHARES_KEY, &d).unwrap();
    let staged: SharesConfig = serde_json::from_value(
        e.cfg
            .pending_value("admin", SHARES_KEY)
            .unwrap()
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let video = staged.shares.iter().find(|s| s.name == "video").unwrap();
    assert_eq!(video.path, "/srv/vol1/video");
    // nothing is created before the apply
    assert!(e.creator.calls.lock().unwrap().is_empty());
    apply(&e).unwrap();
    assert_eq!(
        e.creator.calls.lock().unwrap().as_slice(),
        ["/srv/vol1/video compression=false"]
    );
    assert!(read(&e.root, "/etc/samba/smb.conf").contains("[video]"));
    // applying again does not create it twice
    let mut d2 = staged.clone();
    d2.shares
        .iter_mut()
        .find(|s| s.name == "video")
        .unwrap()
        .description = "films".into();
    stage(&e, SHARES_KEY, &d2).unwrap();
    apply(&e).unwrap();
    assert_eq!(e.creator.calls.lock().unwrap().len(), 1);

    // refusals: unknown volume, a path elsewhere
    let bad = |doc: SharesConfig| stage(&e, SHARES_KEY, &doc).unwrap_err().to_string();
    let mut d = shares_doc();
    d.shares.push(Share {
        name: "x".into(),
        subvolume: Some(rynas_api_types::ShareSubvolume {
            volume: "vol9".into(),
            compression: true,
            nocow: false,
        }),
        ..Default::default()
    });
    assert!(bad(d.clone()).contains("vol9 is not mounted"));
    d.shares
        .last_mut()
        .unwrap()
        .subvolume
        .as_mut()
        .unwrap()
        .volume = "vol1".into();
    d.shares.last_mut().unwrap().path = "/srv/other/x".into();
    assert!(bad(d).contains("is created at /srv/vol1/x"));
}

#[test]
fn an_encrypted_folder_share_follows_its_lock_state() {
    use crate::crypt::CryptHost;
    let e = env();
    stage(&e, USERS_KEY, &users_doc()).unwrap();
    let pw = Secret::new("correct horse");
    e.crypt.create("/srv/vol1/secret", &pw, &|_| {}).unwrap();
    let mut d = shares_doc();
    // not marked: validation marks it
    d.shares.push(Share {
        name: "secret".into(),
        path: "/srv/vol1/secret".into(),
        permissions: vec![perm(PrincipalKind::User, "alice", Access::Rw)],
        nfs: ShareNfs {
            enabled: true,
            rules: vec![NfsRule { client: "192.0.2.0/24".into(), ..Default::default() }],
            ..Default::default()
        },
        ..Default::default()
    });
    stage(&e, SHARES_KEY, &d).unwrap();
    let staged: SharesConfig =
        serde_json::from_value(e.cfg.pending_value("admin", SHARES_KEY).unwrap().unwrap().unwrap()).unwrap();
    assert!(staged.shares.iter().find(|s| s.name == "secret").unwrap().encrypted);
    apply(&e).unwrap();
    let conf = read(&e.root, "/etc/samba/smb.conf");
    assert!(conf.contains("root preexec = /usr/bin/mountpoint -q '/srv/vol1/secret'"), "{conf}");
    assert!(read(&e.root, "/etc/exports.d/rynas.exports").contains(",mp)"));
    assert!(e.host.state().log.iter().any(|l| l.starts_with("/srv/vol1/secret ")), "unlocked: ACL written");

    // locked: the apply leaves the ACL alone and drift ignores it
    e.crypt.lock("/srv/vol1/secret", &|_| {}).unwrap();
    let before = e.host.state().log.len();
    let mut d2 = staged.clone();
    d2.shares.iter_mut().find(|s| s.name == "secret").unwrap().description = "private".into();
    stage(&e, SHARES_KEY, &d2).unwrap();
    apply(&e).unwrap();
    assert!(!e.host.state().log[before..].iter().any(|l| l.starts_with("/srv/vol1/secret ")));
    let drift = e.cfg.drift().unwrap();
    assert!(!drift.state.iter().any(|x| x.object == "share:secret"), "{:?}", drift.state);

    // refusals: snapshot folder, a subvolume request, a path that is no encrypted folder
    let bad = |doc: SharesConfig| stage(&e, SHARES_KEY, &doc).unwrap_err().to_string();
    let mut d3 = d2.clone();
    d3.shares.iter_mut().find(|s| s.name == "secret").unwrap().show_snapshots = true;
    assert!(bad(d3).contains("not available on an encrypted folder"));
    let mut d4 = d2.clone();
    let s = d4.shares.iter_mut().find(|s| s.name == "docs").unwrap();
    s.encrypted = true;
    assert!(bad(d4).contains("not an encrypted folder"));
}

#[test]
fn a_share_can_ask_for_a_subvolume_without_copy_on_write() {
    let e = env();
    stage(&e, USERS_KEY, &users_doc()).unwrap();
    let mut d = shares_doc();
    d.shares.push(Share {
        name: "cams".into(),
        subvolume: Some(rynas_api_types::ShareSubvolume {
            volume: "vol1".into(),
            compression: true,
            nocow: true,
        }),
        ..Default::default()
    });
    stage(&e, SHARES_KEY, &d).unwrap();
    let staged: SharesConfig = serde_json::from_value(
        e.cfg.pending_value("admin", SHARES_KEY).unwrap().unwrap().unwrap(),
    )
    .unwrap();
    let cams = staged.shares.iter().find(|s| s.name == "cams").unwrap();
    // the remark before the apply names the missing copy-on-write
    let domain = crate::SharesDomain::new(e.host.clone(), e.acc.clone());
    let codes: Vec<_> = domain.warning_items(&staged, cams).into_iter().map(|w| w.code).collect();
    assert!(codes.contains(&rynas_api_types::ShareWarningCode::SubvolumeOnApplyNocow), "{codes:?}");
    apply(&e).unwrap();
    assert_eq!(
        e.creator.calls.lock().unwrap().as_slice(),
        ["/srv/vol1/cams compression=true nocow"]
    );
    assert_eq!(crate::ShareHost::probe(e.host.as_ref(), "/srv/vol1/cams").nocow, Some(true));
}

#[test]
fn a_share_only_root_can_use_is_called_out() {
    use rynas_api_types::ShareWarningCode as W;
    let e = env();
    let domain = crate::SharesDomain::new(e.host.clone(), e.acc.clone());
    let codes = |c: &SharesConfig, s: &Share| -> Vec<W> {
        domain.warning_items(c, s).into_iter().map(|w| w.code).collect()
    };
    let mut d = shares_doc();
    // a new folder without permissions: rynasd makes it root's, nobody else gets in
    let mut new = Share {
        name: "sistema".into(),
        path: "/srv/vol1/sistema".into(),
        subvolume: Some(rynas_api_types::ShareSubvolume {
            volume: "vol1".into(),
            compression: true,
            nocow: false,
        }),
        ..Default::default()
    };
    let got = codes(&d, &new);
    assert!(got.contains(&W::NoPermissionsRootOnly) && !got.contains(&W::NoPermissions), "{got:?}");
    let item = domain
        .warning_items(&d, &new)
        .into_iter()
        .find(|w| w.code == W::NoPermissionsRootOnly)
        .unwrap();
    assert_eq!(item.args.path.as_deref(), Some("/srv/vol1/sistema"));
    assert!(domain.warnings(&d, &new).iter().any(|t| t.contains("nobody but root")));
    // the defaults of the UI: no remark about permissions
    new.permissions = vec![
        perm(PrincipalKind::User, "alice", Access::Rw),
        perm(PrincipalKind::Group, rynas_api_types::ADMIN_GROUP, Access::Rw),
    ];
    let got = codes(&d, &new);
    assert!(!got.contains(&W::NoPermissionsRootOnly) && !got.contains(&W::NoPermissions), "{got:?}");
    // an existing folder keeps its own permissions; when only root may use it, it says so
    d.shares[3].permissions.clear();
    let scans = d.shares[3].clone();
    assert_eq!(scans.path, "/srv/vol1/scans");
    assert!(codes(&d, &scans).contains(&W::NoPermissions));
    e.host.set_root_only("/srv/vol1/scans", true);
    let got = codes(&d, &scans);
    assert!(got.contains(&W::NoPermissionsRootOnly) && !got.contains(&W::NoPermissions), "{got:?}");
    // a folder with permissions is fine whatever its mode
    assert!(!codes(&d, &d.shares[0]).contains(&W::NoPermissionsRootOnly));
    assert!(crate::host::root_only(0, 0o40700));
    assert!(!crate::host::root_only(0, 0o40770));
    assert!(!crate::host::root_only(1000, 0o40700));
}

#[test]
fn warnings_use_the_crypt_state_already_read() {
    use rynas_api_types::{CryptState, ShareWarningCode as W};
    let e = env();
    // the default backend knows no encrypted folder: read here, the state is Missing
    let domain = crate::SharesDomain::new(e.host.clone(), e.acc.clone());
    let d = shares_doc();
    let s = Share { name: "cassaforte".into(), path: "/srv/vol1/cassaforte".into(), encrypted: true, ..Default::default() };
    let info = crate::host::PathInfo::default();
    let codes = |crypt| -> Vec<W> { domain.warning_items_with(&d, &s, &info, crypt).into_iter().map(|w| w.code).collect() };
    assert!(codes(Some(CryptState::Locked)).contains(&W::CryptLocked));
    assert!(codes(Some(CryptState::InUse)).contains(&W::CryptLocked));
    assert!(!codes(Some(CryptState::Unlocked)).contains(&W::CryptLocked));
    assert!(!codes(None).contains(&W::CryptLocked));
}

fn calls(e: &Env) -> Vec<String> {
    std::mem::take(&mut e.sys.state().calls)
}

#[test]
fn snapshot_folder_mount_units_follow_the_option() {
    let e = env();
    let mut doc = shares_doc();
    let docs = &mut doc.shares[0];
    docs.show_snapshots = true;
    docs.smb.shadow_copy.snapshot_dir = "/srv/vol1/.snapshots/docs".into();
    stage(&e, SHARES_KEY, &doc).unwrap();
    stage(&e, USERS_KEY, &users_doc()).unwrap();
    apply(&e).unwrap();
    let unit = "/etc/systemd/system/srv-vol1-docs-\\x23snapshot.mount";
    let text = read(&e.root, unit);
    assert!(text.contains("What=/srv/vol1/.snapshots/docs\n"), "{text}");
    assert!(text.contains("Where=/srv/vol1/docs/#snapshot\n"));
    let target = read(&e.root, "/etc/systemd/system/rynas-snapshot-folders.target");
    assert!(target.contains("Wants=srv-vol1-docs-\\x23snapshot.mount"));
    let c = calls(&e);
    let pos = |needle: &str| c.iter().position(|x| x.contains(needle));
    let reload = pos("daemon-reload").expect("daemon-reload");
    let enable = pos("enable --now rynas-snapshot-folders.target").expect("target enabled");
    assert!(reload < enable, "{c:?}");
    assert!(e.host.state().dir_log.contains(&"mkdir /srv/vol1/.snapshots/docs".to_string()));
    // SMB shows the folder: not vetoed, excluded from the recycle bin
    let smb = read(&e.root, "/etc/samba/smb.conf");
    assert!(smb.contains("recycle:exclude_dir = #snapshot"), "{smb}");

    // off again: the unit goes, it is stopped and its empty mount point removed
    doc.shares[0].show_snapshots = false;
    stage(&e, SHARES_KEY, &doc).unwrap();
    apply(&e).unwrap();
    assert!(!e.root.join(unit.trim_start_matches('/')).exists());
    let c = calls(&e);
    assert!(
        c.iter().any(|x| x.contains("stop srv-vol1-docs-\\x23snapshot.mount")),
        "{c:?}"
    );
    assert!(e.host.state().dir_log.contains(&"rmdir /srv/vol1/docs/#snapshot".to_string()));
    let target = read(&e.root, "/etc/systemd/system/rynas-snapshot-folders.target");
    assert!(!target.contains("Wants="));
}

#[test]
fn deleted_shares_are_recorded_or_removed_with_their_folder() {
    let e = env();
    let mut doc = shares_doc();
    stage(&e, SHARES_KEY, &doc).unwrap();
    stage(&e, USERS_KEY, &users_doc()).unwrap();
    apply(&e).unwrap();
    calls(&e);
    // "media" goes without its folder, "scans" with it
    e.host.state().snapshots.insert(
        "/srv/vol1/.snapshots/scans".into(),
        vec!["scans.20261105T1200".into()],
    );
    doc.shares.retain(|s| s.name != "media" && s.name != "scans");
    doc.remove_folders.push(rynas_api_types::FolderRemoval {
        share: "scans".into(),
        path: "/srv/vol1/scans".into(),
        snapshots: vec![rynas_api_types::SnapshotSource {
            dir: "/srv/vol1/.snapshots/scans".into(),
            prefix: "scans".into(),
        }],
    });
    stage(&e, SHARES_KEY, &doc).unwrap();
    apply(&e).unwrap();
    let c = calls(&e);
    let smb_reload = c.iter().position(|x| x.contains("reload smbd")).unwrap();
    let snap = c
        .iter()
        .position(|x| x.contains("btrfs subvolume delete /srv/vol1/.snapshots/scans/scans.20261105T1200"))
        .expect("snapshot deleted");
    let rm = c
        .iter()
        .position(|x| x.contains("rm -rf --one-file-system --preserve-root=all -- /srv/vol1/scans"))
        .expect("folder deleted");
    assert!(smb_reload < snap && snap < rm, "{c:?}");
    assert!(!c.iter().any(|x| x.contains("/srv/vol1/media") && x.starts_with("run ")));
    let rec = e.removed.find("/srv/vol1/media").expect("media recorded");
    assert_eq!(rec.share.permissions.len(), 1);
    assert!(e.removed.find("/srv/vol1/scans").is_none());

    // a removal entry for a share that still exists is dropped by validation
    let mut again = doc.clone();
    again.remove_folders.push(rynas_api_types::FolderRemoval {
        share: "docs".into(),
        path: "/srv/vol1/docs".into(),
        snapshots: Vec::new(),
    });
    stage(&e, SHARES_KEY, &again).unwrap();
    // normalized away: nothing differs from the applied document
    let pending = e.cfg.pending_value("admin", SHARES_KEY).unwrap().flatten();
    let staged: SharesConfig = pending
        .map(|v| serde_json::from_value(v).unwrap())
        .unwrap_or_default();
    assert!(staged.remove_folders.iter().all(|r| r.share != "docs"));

    // the folder is shared again under the same name in an apply that fails: its rollback
    // goes back to the document that still lists the old removal, and must not run it again
    e.cfg.discard("admin").ok();
    calls(&e);
    let mut back = doc.clone();
    back.shares.push(Share {
        name: "scans".into(),
        path: "/srv/vol1/scans".into(),
        permissions: vec![perm(PrincipalKind::Group, "office", Access::Ro)],
        ..Default::default()
    });
    back.shares.push(Share {
        name: "media".into(),
        path: "/srv/vol1/media".into(),
        description: "again".into(),
        permissions: vec![perm(PrincipalKind::Group, "office", Access::Ro)],
        ..Default::default()
    });
    stage(&e, SHARES_KEY, &back).unwrap();
    e.host.state().fail_acl.push("/srv/vol1/scans".into());
    apply(&e).unwrap_err();
    let c = calls(&e);
    assert!(!c.iter().any(|x| x.contains("rm -rf") || x.contains("subvolume delete")), "{c:?}");
    // and the record of the removed shares is what it was
    assert_eq!(e.removed.find("/srv/vol1/media"), Some(rec));
    assert!(e.removed.find("/srv/vol1/scans").is_none());
}

/// A share saved before '%' was refused keeps its folder, and the rest of the document can
/// still change; a new share, or a share moved, into such a folder is refused.
#[test]
fn a_saved_share_with_percent_keeps_its_folder() {
    use rynas_config::Applier;
    let d = SharesDomain::new(Arc::new(MemoryShares::new()), Arc::new(MemoryAccounts::new()));
    let mut old = shares_doc();
    old.shares[1].path = "/srv/vol1/100%".into();
    let old_v = serde_json::to_value(&old).unwrap();
    let mut edited = old.clone();
    edited.shares[0].description = "changed".into();
    edited.smb.workgroup = "OFFICE".into();
    edited.shares[1].name = "renamed".into();
    assert!(d.validate_change(Some(&old_v), &serde_json::to_value(&edited).unwrap()).is_ok());
    let mut moved = old.clone();
    moved.shares[1].path = "/srv/vol1/%U".into();
    let e = d.validate_change(Some(&old_v), &serde_json::to_value(&moved).unwrap()).unwrap_err();
    assert!(e.to_string().contains("'%'"), "{e}");
    assert!(d.validate_change(None, &old_v).is_err());
}

/// A trailing backslash would join the next smb.conf line to the comment or the server
/// string: it is dropped, never a reason to refuse a document saved with it.
#[test]
fn a_trailing_backslash_is_dropped() {
    let e = env();
    let mut d = shares_doc();
    d.shares[0].description = "archive \\\\".into();
    d.smb.server_string = "nas\\".into();
    stage(&e, SHARES_KEY, &d).unwrap();
    let staged: SharesConfig =
        serde_json::from_value(e.cfg.pending_value("admin", SHARES_KEY).unwrap().unwrap().unwrap()).unwrap();
    assert_eq!(staged.shares[0].description, "archive");
    assert_eq!(staged.smb.server_string, "nas");
    // a value saved before is written without it too
    let lines = crate::smb::share_lines(&d.shares[0], false);
    assert!(lines.iter().any(|(k, v)| k == "comment" && v == "archive"), "{lines:?}");
    let g = crate::smb::global_lines(&d.smb, "nas");
    assert!(g.iter().any(|(k, v)| k == "server string" && v == "nas"), "{g:?}");
    // backslashes and blanks mixed at the end: none of them stays
    for s in ["x\\ \\", "x\\ \\ ", "x \\\t\\"] {
        assert_eq!(crate::smb::conf_text(s), "x", "{s:?}");
    }
    assert_eq!(crate::smb::conf_text("a\\b"), "a\\b");
}

#[test]
fn validation_errors() {
    let e = env();
    let bad = |doc: SharesConfig| stage(&e, SHARES_KEY, &doc).unwrap_err().to_string();
    let mut d = shares_doc();
    d.shares[0].path = "/srv/vol1/nope".into();
    assert!(bad(d).contains("does not exist"));
    let mut d = shares_doc();
    d.shares[1].name = "DOCS".into();
    assert!(bad(d).contains("twice"));
    let mut d = shares_doc();
    d.shares[1].smb.extra = "[evil]\npath = /etc".into();
    assert!(bad(d).contains("extra options"));
    let mut d = shares_doc();
    d.shares[0].nfs.rules[0].client = "x(rw,no_root_squash)".into();
    assert!(bad(d).contains("invalid NFS client"));
    let mut d = shares_doc();
    d.shares[0].path = "/etc".into();
    assert!(bad(d).contains("cannot be shared"));
    // a new share in a folder with '%' (Samba would read `%U` & co. as variables)
    e.host.add_dir("/srv/vol1/100%", None);
    let mut d = shares_doc();
    d.shares[1].path = "/srv/vol1/100%".into();
    assert!(bad(d).contains("'%'"));
    // the snapshot folder's mount unit names the directory, also without previous versions
    let mut d = shares_doc();
    d.shares[1].show_snapshots = true;
    d.shares[1].smb.shadow_copy.snapshot_dir = "/srv/vol1/.snapshots\nOptions=bind".into();
    assert!(bad(d).contains("invalid snapshot directory"));
    let mut d = shares_doc();
    d.shares[1].show_snapshots = true;
    d.shares[1].smb.shadow_copy.snapshot_dir = "/srv/vol1/../etc".into();
    assert!(bad(d).contains("invalid snapshot directory"));
    e.host.state().paths.insert(
        "/srv/remote".into(),
        crate::host::PathInfo {
            exists: true,
            is_dir: true,
            fs_type: "nfs".into(),
            remote: true,
            ..Default::default()
        },
    );
    let mut d = shares_doc();
    d.shares[3].path = "/srv/remote".into();
    assert!(bad(d).contains("local filesystem"));

    let bad_users = |doc: UsersConfig| stage(&e, USERS_KEY, &doc).unwrap_err().to_string();
    let mut u = users_doc();
    u.users[0].groups.push("nosuchgroup".into());
    assert!(bad_users(u).contains("not a local group"));
    let mut u = users_doc();
    u.users[0].name = "root".into();
    assert!(bad_users(u).contains("system account"));
    let mut u = users_doc();
    u.users[0].expires = Some("2030-02-30".into());
    assert!(bad_users(u).contains("not a date"));
    let mut u = users_doc();
    u.users[0].full_name = "Smith, Alice".into();
    assert!(bad_users(u).contains("cannot contain"));
}

#[test]
fn turning_services_off_removes_the_avahi_file() {
    let e = env();
    stage(&e, SHARES_KEY, &shares_doc()).unwrap();
    // the matrix names users that do not exist: they are left out of the ACLs (the API
    // checks principals before staging; a restored revision may still name them)
    apply(&e).unwrap();
    assert!(e.root.join("etc/avahi/services/rynas-smb.service").exists());
    let mut d = shares_doc();
    d.smb.mdns = false;
    d.smb.enabled = false;
    d.nfs.enabled = false;
    e.sys.state().calls.clear();
    stage(&e, SHARES_KEY, &d).unwrap();
    apply(&e).unwrap();
    assert!(!e.root.join("etc/avahi/services/rynas-smb.service").exists());
    assert!(!read(&e.root, "/etc/exports.d/rynas.exports").contains("/srv"));
    let calls = e.sys.state().calls.clone();
    for c in [
        "run systemctl disable --now smbd.service",
        "run systemctl disable --now wsdd2.service",
        "run exportfs -ra",
        "run systemctl disable --now nfs-server.service",
    ] {
        assert!(calls.iter().any(|x| x == c), "{c} not in {calls:#?}");
    }
    // and back on: the file returns
    stage(&e, SHARES_KEY, &shares_doc()).unwrap();
    apply(&e).unwrap();
    assert!(e.root.join("etc/avahi/services/rynas-smb.service").exists());
}

#[test]
fn a_new_host_name_renames_the_netbios_name() {
    let e = env();
    let mut d = shares_doc();
    d.smb.netbios = true;
    d.smb.wsdd = true;
    stage(&e, SHARES_KEY, &d).unwrap();
    apply(&e).unwrap();
    assert!(read(&e.root, "/etc/samba/smb.conf").contains("netbios name = NAS\n"));
    // the host name alone: smb.conf follows with the new name, NetBIOS and WS-Discovery
    // announce it again, the shares document stays as it was
    e.sys.state().calls.clear();
    let before = e.cfg.applied(SHARES_KEY).unwrap();
    e.cfg
        .stage("admin", rynas_config::HOSTNAME_KEY, Some(serde_json::json!({ "hostname": "store" })))
        .unwrap();
    apply(&e).unwrap();
    let conf = read(&e.root, "/etc/samba/smb.conf");
    assert!(conf.contains("netbios name = STORE\n"), "{conf}");
    let calls = e.sys.state().calls.clone();
    for c in [
        "set-hostname store",
        "reload smbd.service",
        "run systemctl restart nmbd.service",
        "run systemctl restart wsdd2.service",
    ] {
        assert!(calls.iter().any(|x| x == c), "{c} missing from {calls:?}");
    }
    assert_eq!(e.cfg.applied(SHARES_KEY).unwrap(), before);
    assert!(e.cfg.drift().unwrap().entries.is_empty());
}

/// The shares follow a rename with the light pass only: smb.conf, smbd, nmbd, wsdd2. A share
/// whose folder can no longer take its ACLs (a missing volume) never stops the rename.
#[test]
fn a_rename_skips_the_rest_of_the_shares_reconcile() {
    let e = env();
    let mut d = shares_doc();
    d.smb.netbios = true;
    d.smb.wsdd = true;
    stage(&e, SHARES_KEY, &d).unwrap();
    apply(&e).unwrap();
    for s in &d.shares {
        e.host.state().fail_acl.push(s.path.clone());
    }
    e.host.state().log.clear();
    e.sys.state().calls.clear();
    e.cfg
        .stage("admin", rynas_config::HOSTNAME_KEY, Some(serde_json::json!({ "hostname": "store" })))
        .unwrap();
    apply(&e).unwrap();
    assert!(read(&e.root, "/etc/samba/smb.conf").contains("netbios name = STORE\n"));
    // no ACL, no export, no folder touched
    assert!(e.host.state().log.is_empty(), "{:?}", e.host.state().log);
    let calls = e.sys.state().calls.clone();
    assert!(!calls.iter().any(|c| c.contains("exportfs")), "{calls:?}");
    // nmbd and wsdd2 start again after smbd read the new file
    let at = |c: &str| calls.iter().position(|x| x == c).unwrap_or_else(|| panic!("{c} missing from {calls:?}"));
    assert!(at("reload smbd.service") < at("run systemctl restart nmbd.service"));
    at("run systemctl restart wsdd2.service");
}

/// A rename rolled back (the name did not take): smb.conf has the old NetBIOS name again,
/// and nmbd and wsdd2 start again once the old name is back, so they announce it.
#[test]
fn a_failed_rename_announces_the_old_name_again() {
    let e = env();
    let mut d = shares_doc();
    d.smb.netbios = true;
    d.smb.wsdd = true;
    stage(&e, SHARES_KEY, &d).unwrap();
    apply(&e).unwrap();
    e.cfg
        .apply_value("admin", rynas_config::HOSTNAME_KEY, Some(serde_json::json!({ "hostname": "nas" })), "", &|_| {})
        .unwrap();
    e.sys.state().ignore_set_hostname = true;
    e.sys.state().calls.clear();
    e.cfg
        .stage("admin", rynas_config::HOSTNAME_KEY, Some(serde_json::json!({ "hostname": "store" })))
        .unwrap();
    let err = apply(&e).unwrap_err();
    assert!(err.to_string().contains("health check"), "{err}");
    assert!(read(&e.root, "/etc/samba/smb.conf").contains("netbios name = NAS\n"));
    let calls = e.sys.state().calls.clone();
    let last = |c: &str| calls.iter().rposition(|x| x == c).unwrap_or_else(|| panic!("{c} missing from {calls:?}"));
    for unit in ["nmbd", "wsdd2"] {
        let restart = format!("run systemctl restart {unit}.service");
        assert_eq!(calls.iter().filter(|c| **c == restart).count(), 2, "{calls:?}");
        // the second start comes after the old name and the old smb.conf are back
        assert!(last(&restart) > last("set-hostname nas"), "{calls:?}");
    }
}

/// The first apply of the name the host already has (never applied by rynas) changes
/// nothing: no share pass, no restart.
#[test]
fn applying_the_running_name_restarts_nothing() {
    let e = env();
    let mut d = shares_doc();
    d.smb.netbios = true;
    d.smb.wsdd = true;
    stage(&e, SHARES_KEY, &d).unwrap();
    apply(&e).unwrap();
    e.sys.state().calls.clear();
    // never applied by rynas (no previous value), the same name as the host's
    e.cfg
        .apply_value("admin", rynas_config::HOSTNAME_KEY, Some(serde_json::json!({ "hostname": "nas" })), "", &|_| {})
        .unwrap();
    let calls = e.sys.state().calls.clone();
    assert!(!calls.iter().any(|c| c.contains("nmbd") || c.contains("wsdd2") || c.contains("smbd")), "{calls:?}");
}


/// NFS off from the start, but the Debian package started nfs-server at install: the first
/// apply stops it; once it is stopped, later applies leave it alone.
#[test]
fn nfs_off_stops_a_server_the_package_started() {
    let e = env();
    let mut d = shares_doc();
    d.nfs.enabled = false;
    stage(&e, SHARES_KEY, &d).unwrap();
    apply(&e).unwrap();
    let calls = e.sys.state().calls.clone();
    assert!(calls.iter().any(|x| x == "run systemctl disable --now nfs-server.service"), "{calls:#?}");
    e.sys.state().inactive.push("nfs-server.service".into());
    e.sys.state().calls.clear();
    d.smb.workgroup = "OTHER".into();
    stage(&e, SHARES_KEY, &d).unwrap();
    apply(&e).unwrap();
    let calls = e.sys.state().calls.clone();
    assert!(!calls.iter().any(|x| x.contains("nfs-server")), "{calls:#?}");
}

#[test]
fn imported_users_keep_their_login_shell() {
    let e = env();
    {
        let mut s = e.acc.state();
        s.users.push(SysUser {
            name: "alice".into(),
            uid: 1000,
            gid: 1000,
            full_name: "Alice".into(),
            home: "/home/alice".into(),
            shell: "/bin/zsh".into(),
            expire_days: None,
        });
        s.groups.push(crate::accounts::SysGroup {
            name: "alice".into(),
            gid: 1000,
            members: vec![],
        });
    }
    // never applied: the current value is the system
    let cur: UsersConfig =
        serde_json::from_value(e.cfg.current(USERS_KEY).unwrap().unwrap()).unwrap();
    assert_eq!(cur.users.len(), 1);
    assert_eq!(cur.users[0].shell, ShellAccess::Shell);
    // add a user on top of the import
    let mut doc = cur.clone();
    doc.users.push(user("dave", &[]));
    stage(&e, USERS_KEY, &doc).unwrap();
    apply(&e).unwrap();
    let st = e.acc.state();
    assert_eq!(
        st.users.iter().find(|u| u.name == "alice").unwrap().shell,
        "/bin/zsh"
    );
    let dave = st.users.iter().find(|u| u.name == "dave").unwrap();
    assert_eq!(dave.uid, 1001, "next free uid after the imported one");
    assert!(
        st.log.iter().all(|l| !l.starts_with("usermod marco")),
        "{:?}",
        st.log
    );
}

#[test]
fn drift_codes_keep_their_english_text() {
    use rynas_api_types::{StateDriftArgs, StateDriftCode};
    let a = StateDriftArgs {
        path: Some("/volume1/photos".into()),
        missing: vec!["group:staff:rwx".into()],
        ..Default::default()
    };
    assert_eq!(
        crate::drift_text(StateDriftCode::ShareAclDiffers, &a),
        r#"ACL of /volume1/photos differs (group membership changed or edited by hand): missing ["group:staff:rwx"], unexpected []"#
    );
    let d = crate::drift(
        SHARES_KEY,
        "share:photos".into(),
        StateDriftKind::Missing,
        StateDriftCode::SharePathMissing,
        a.clone(),
    );
    assert_eq!(d.detail, "/volume1/photos does not exist any more");
    let j = serde_json::to_value(&d).unwrap();
    assert_eq!(j["detail_code"], "share_path_missing");
    assert_eq!(j["detail_args"]["path"], "/volume1/photos");
    assert!(j["detail_args"].get("extra").is_none());
    let back: rynas_api_types::StateDrift = serde_json::from_str(
        r#"{"key":"k","object":"o","kind":"missing","detail":"x","detail_code":"new_thing"}"#,
    )
    .unwrap();
    assert_eq!(back.detail_code, Some(StateDriftCode::Other));
}

#[test]
fn homes_service_users_get_subvolume_homes_and_lose_them_with_remove_home() {
    use crate::homes::{HomesDomain, MemoryHomes};
    use crate::homes::HomesHost as _;
    use rynas_api_types::{HOMES_KEY, HomesConfig};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(root.join("etc/samba")).unwrap();
    let sys = Arc::new(MemorySystem::new("nas"));
    let acc = Arc::new(MemoryAccounts::new());
    let shares_host = Arc::new(MemoryShares::new());
    let homes = Arc::new(MemoryHomes::new());
    homes.add_volume("/volume1", "btrfs", 1 << 40);
    let removed = Arc::new(Mutex::new(Vec::<String>::new()));
    let heard = removed.clone();
    let users_domain = UsersDomain::new(acc.clone())
        .with_homes(homes.clone())
        .with_on_removed(move |u| heard.lock().unwrap().push(u.into()));
    let cfg = Config::open(
        ConfigOptions::new(dir.path().join("state"), &root),
        sys,
        vec![
            Arc::new(HomesDomain::new(homes.clone(), acc.clone())),
            Arc::new(users_domain),
            Arc::new(SharesDomain::new(shares_host, acc.clone())),
        ],
    )
    .unwrap();
    let apply = |cfg: &Config| {
        let lines = Mutex::new(Vec::<String>::new());
        let r = cfg.apply("admin", "admin", "t", &|l| lines.lock().unwrap().push(l.into()), &|| false);
        if r.is_err() {
            eprintln!("{}", lines.lock().unwrap().join("\n"));
        }
        r
    };
    // service on, a new user in the homes folder, an old-style user, the [homes] share
    let mut doc = UsersConfig {
        users: vec![
            LocalUser {
                home: crate::homes::home_of("alice"),
                home_volume: "/volume1".into(),
                shell: ShellAccess::Shell,
                ..user("alice", &[])
            },
            user("bob", &[]),
        ],
        ..Default::default()
    };
    cfg.stage(
        "admin",
        HOMES_KEY,
        Some(serde_json::to_value(HomesConfig { enabled: true, volume: "/volume1".into() }).unwrap()),
    )
    .unwrap();
    cfg.stage("admin", USERS_KEY, Some(serde_json::to_value(&doc).unwrap())).unwrap();
    let mut shares = SharesConfig::default();
    shares.smb.homes.enabled = true;
    cfg.stage("admin", SHARES_KEY, Some(serde_json::to_value(&shares).unwrap())).unwrap();
    apply(&cfg).unwrap();

    let log = homes.state().log.clone();
    assert_eq!(
        log,
        [
            "mkdir /srv/rynas 0:0 755",
            "mkdir /srv/rynas/homes 0:0 711",
            "subvolume /volume1/homes 0:0 711",
            "subvolume /volume1/homes/alice 1000:100 700",
            "skel /volume1/homes/alice 1000:100",
            "link /srv/rynas/homes/alice -> /volume1/homes/alice",
        ],
        "the folders first (order 5), then alice's home and link before useradd -M"
    );
    let users = acc.state().users.clone();
    let home = |n: &str| users.iter().find(|u| u.name == n).unwrap().home.clone();
    assert_eq!(home("alice"), "/srv/rynas/homes/alice");
    assert_eq!(home("bob"), "/home/bob");
    let conf = std::fs::read_to_string(root.join("etc/samba/smb.conf")).unwrap();
    assert!(conf.contains("[homes]") && conf.contains("path = %H"), "{conf}");

    // a share named "homes" would hide the home folders
    let mut clash = shares.clone();
    clash.shares.push(Share {
        name: "Homes".into(),
        path: "/srv/vol1/docs".into(),
        ..Default::default()
    });
    assert!(cfg.stage("admin", SHARES_KEY, Some(serde_json::to_value(&clash).unwrap())).is_err());

    // bob's home moved (copied by the move task): the document's home changes, usermod -d
    homes.add_dir("/volume1/homes/bob", 1001, 0);
    homes.set_link("/srv/rynas/homes/bob", "/volume1/homes/bob", &|_| {}).unwrap();
    doc.users[1].home = crate::homes::home_of("bob");
    doc.users[1].home_volume = "/volume1".into();
    let v = serde_json::to_value(&doc).unwrap();
    acc.state().log.clear();
    cfg.apply_value("admin", USERS_KEY, Some(v), "home of bob moved", &|_| {}).unwrap();
    assert_eq!(acc.state().log, ["usermod bob: home /srv/rynas/homes/bob"]);
    // a home that does not exist is refused (and nothing changes)
    let mut bad = doc.clone();
    bad.users[0].home = "/srv/nowhere/alice".into();
    assert!(
        cfg.apply_value("admin", USERS_KEY, Some(serde_json::to_value(&bad).unwrap()), "x", &|_| {})
            .is_err()
    );
    assert_eq!(
        acc.state().users.iter().find(|u| u.name == "alice").unwrap().home,
        "/srv/rynas/homes/alice"
    );

    // alice deleted with her home: userdel without -r, then her subvolume
    let mut del = doc.clone();
    del.users.retain(|u| u.name != "alice");
    del.remove_homes = vec!["alice".into()];
    acc.state().log.clear();
    homes.state().log.clear();
    assert!(removed.lock().unwrap().is_empty());
    cfg.stage("admin", USERS_KEY, Some(serde_json::to_value(&del).unwrap())).unwrap();
    apply(&cfg).unwrap();
    assert!(acc.state().log.iter().any(|l| l == "userdel alice"), "{:?}", acc.state().log);
    assert_eq!(*removed.lock().unwrap(), ["alice"], "rynasd drops what it keeps of the account");
    assert_eq!(
        homes.state().log,
        ["subvolume-delete /volume1/homes/alice", "unlink /srv/rynas/homes/alice"]
    );
    assert!(!homes.probe("/volume1/homes/alice").exists);
}

#[test]
fn smbd_started_before_its_mdns_was_turned_off_is_restarted_once() {
    const SMBD: &str = "smbd.service";
    let e = env();
    // smbd running since long before rynas wrote `multicast dns register = no` (it still
    // announces SYNODEB _device-info._tcp model=MacSamba through Avahi)
    e.host
        .state()
        .unit_started
        .insert(SMBD.into(), 1_600_000_000_000);
    // clients connected: the restart waits (review 2026-11-07, M7)
    e.host.state().smb_sessions = Some(2);
    stage(&e, SHARES_KEY, &shares_doc()).unwrap();
    apply(&e).unwrap();
    let calls = e.sys.state().calls.clone();
    assert!(!calls.iter().any(|c| c.contains("restart smbd")), "{calls:#?}");
    assert!(calls.iter().any(|c| c == "reload smbd.service"), "{calls:#?}");
    // idle at the next apply: restarted once
    e.host.state().smb_sessions = Some(0);
    e.sys.state().calls.clear();
    let mut d0 = shares_doc();
    d0.smb.workgroup = "LATER".into();
    stage(&e, SHARES_KEY, &d0).unwrap();
    apply(&e).unwrap();
    let calls = e.sys.state().calls.clone();
    assert!(
        calls.iter().any(|c| c == "run systemctl restart smbd.service"),
        "{calls:#?}"
    );
    assert!(!calls.iter().any(|c| c == "reload smbd.service"));
    let marker = e.root.join("var/lib/rynas/smbd-mdns-off");
    let since: i64 = std::fs::read_to_string(&marker)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(since % 1000, 0, "whole seconds, like systemd's timestamp");
    // one announcement: Samba's own is off, rynas's file carries the same model as fruit
    let conf = read(&e.root, "/etc/samba/smb.conf");
    assert!(conf.contains("multicast dns register = no"));
    assert!(conf.contains(&format!("fruit:model = {}", crate::smb::DEVICE_MODEL)));
    let avahi = read(&e.root, "/etc/avahi/services/rynas-smb.service");
    assert!(avahi.contains(&format!("model={}", crate::smb::DEVICE_MODEL)));

    // restarted since: the next change only reloads
    e.host.state().unit_started.insert(SMBD.into(), since);
    e.sys.state().calls.clear();
    let mut d = shares_doc();
    d.smb.workgroup = "OFFICE".into();
    stage(&e, SHARES_KEY, &d).unwrap();
    apply(&e).unwrap();
    let calls = e.sys.state().calls.clone();
    assert!(calls.iter().any(|c| c == "reload smbd.service"), "{calls:#?}");
    assert!(!calls.iter().any(|c| c.contains("restart smbd")));
}

#[test]
fn smb_session_count() {
    use crate::host::parse_smb_session_count as n;
    assert_eq!(n(r#"{"sessions":{"1":{"username":"a"},"2":{"username":"b"}}}"#), Some(2));
    assert_eq!(n(r#"{"timestamp":"x"}"#), Some(0));
    assert_eq!(n("not json"), None);
}

#[test]
fn active_enter_timestamp() {
    assert_eq!(
        crate::host::parse_active_enter("ActiveEnterTimestamp=@1762500000\n"),
        Some(1_762_500_000_000)
    );
    assert_eq!(
        crate::host::parse_active_enter("ActiveEnterTimestamp=\n"),
        None
    );
    assert_eq!(
        crate::host::parse_active_enter("ActiveEnterTimestamp=@0\n"),
        None
    );
}

/// Users of the Debian installer (uid 1000) and made by hand are adopted as they are; a UID
/// and a GID change go through `usermod -u`/`groupmod -g` only with the task's permission.
#[test]
fn adoption_and_id_changes() {
    use crate::users::{adopt, import_from};
    use crate::Accounts;
    use rynas_api_types::IdKind;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    let acc = Arc::new(MemoryAccounts::new());
    {
        let mut s = acc.state();
        s.samba = Some(Default::default());
        for (n, g) in [("users", 100), ("family", 1001), ("sudo", 27)] {
            s.groups.push(crate::accounts::SysGroup {
                name: n.into(),
                gid: g,
                members: if n == "family" || n == "sudo" {
                    vec!["marco".into()]
                } else {
                    vec![]
                },
            });
        }
        for (n, u) in [("marco", 1000), ("anna", 1005), ("backup", 34)] {
            s.users.push(SysUser {
                name: n.into(),
                uid: u,
                gid: 100,
                home: format!("/home/{n}"),
                shell: "/bin/bash".into(),
                ..Default::default()
            });
        }
    }
    let users = Arc::new(UsersDomain::new(acc.clone()));
    let cfg = Config::open(
        ConfigOptions::new(dir.path().join("state"), &root),
        Arc::new(MemorySystem::new("nas")),
        vec![users.clone()],
    )
    .unwrap();
    let log = |_: &str| {};

    // 1. adoption: system users in range only, with their groups; sudo is not taken
    let sys = import_from(&acc.users().unwrap(), &acc.groups().unwrap(), None);
    let mut doc = UsersConfig::default();
    let added = adopt(&mut doc, &sys, IdKind::User, &["marco".into()]).unwrap();
    assert_eq!(added, vec!["marco"]);
    assert_eq!(doc.users[0].uid, 1000);
    assert_eq!(doc.users[0].groups, vec!["family"]);
    assert_eq!(doc.groups.len(), 1);
    assert!(adopt(&mut doc, &sys, IdKind::User, &["backup".into()]).is_err());
    let added = adopt(&mut doc, &sys, IdKind::User, &[]).unwrap();
    assert_eq!(added, vec!["anna"]);
    cfg.apply_value(
        "admin",
        USERS_KEY,
        Some(serde_json::to_value(&doc).unwrap()),
        "adopt",
        &log,
    )
    .unwrap();
    // nothing was created or changed: the accounts were already there
    let l = acc.state().log.clone();
    assert!(
        l.iter().all(|l| !l.starts_with("useradd") && !l.contains("uid")),
        "{l:?}"
    );

    // 2. a uid change without the task's permission is refused (restored revision...)
    let mut changed = doc.clone();
    changed.users.iter_mut().find(|u| u.name == "anna").unwrap().uid = 1026;
    let v = serde_json::to_value(&changed).unwrap();
    assert!(
        cfg.apply_value("admin", USERS_KEY, Some(v.clone()), "x", &log)
            .is_err()
    );
    // to an id in use: refused even with it
    {
        let mut bad = doc.clone();
        bad.users.iter_mut().find(|u| u.name == "anna").unwrap().uid = 1000;
        let _g = users.allow_id_change(IdKind::User, "anna", 1005, 1000);
        let v = serde_json::to_value(&bad).unwrap();
        assert!(cfg.apply_value("admin", USERS_KEY, Some(v), "x", &log).is_err());
    }
    {
        let _g = users.allow_id_change(IdKind::User, "anna", 1005, 1026);
        cfg.apply_value("admin", USERS_KEY, Some(v), "uid", &log)
            .unwrap();
    }
    let anna = acc
        .users()
        .unwrap()
        .into_iter()
        .find(|u| u.name == "anna")
        .unwrap();
    assert_eq!(anna.uid, 1026);
    let l = acc.state().log.clone();
    assert!(l.contains(&"usermod anna: uid 1026".to_string()), "{l:?}");
    assert!(l.contains(&"net cache flush".to_string()), "{l:?}");

    // 3. a gid change; the primary group of users follows (groupmod)
    let mut changed2 = changed.clone();
    changed2
        .groups
        .iter_mut()
        .find(|g| g.name == "family")
        .unwrap()
        .gid = 2001;
    {
        let _g = users.allow_id_change(IdKind::Group, "family", 1001, 2001);
        cfg.apply_value(
            "admin",
            USERS_KEY,
            Some(serde_json::to_value(&changed2).unwrap()),
            "gid",
            &log,
        )
        .unwrap();
    }
    assert!(
        acc.groups()
            .unwrap()
            .iter()
            .any(|g| g.name == "family" && g.gid == 2001)
    );
    // the guard is gone: the old value of anna no longer passes for the new system state
    assert!(users.normalize(doc.clone()).is_err());
}

/// The applied shares document, to edit.
fn applied_shares(e: &Env) -> SharesConfig {
    serde_json::from_value(e.cfg.current(SHARES_KEY).unwrap().unwrap()).unwrap()
}

/// A share whose folder went missing (a failed or unplugged volume) blocks nothing: the
/// others still change, the apply skips its ACL, a deleted user still leaves the matrices,
/// and a missing exported folder does not fail `exportfs`; a new share still needs its folder.
#[test]
fn a_missing_share_folder_blocks_no_other_change() {
    let e = env();
    stage(&e, USERS_KEY, &users_doc()).unwrap();
    stage(&e, SHARES_KEY, &shares_doc()).unwrap();
    apply(&e).unwrap();
    for p in ["/srv/vol1/media", "/srv/vol1/docs"] {
        e.host.state().paths.remove(p);
    }
    e.host.state().log.clear();
    let mut d = applied_shares(&e);
    d.shares.iter_mut().find(|s| s.name == "TimeMachine").unwrap().description = "backups".into();
    crate::shares::drop_principal(&mut d, PrincipalKind::User, "carol");
    stage(&e, SHARES_KEY, &d).unwrap();
    // exportfs exits 1 for the missing docs (an NFS export) and exports the others
    e.sys.state().fail_programs.push("exportfs".into());
    apply(&e).unwrap();
    let log = e.host.state().log.clone();
    assert!(log.iter().any(|l| l.starts_with("/srv/vol1/tm ")), "{log:?}");
    assert!(!log.iter().any(|l| l.starts_with("/srv/vol1/media ") || l.starts_with("/srv/vol1/docs ")), "{log:?}");
    let drift = e.cfg.drift().unwrap();
    assert!(drift.state.iter().any(|s| s.object == "share:media" && s.kind == StateDriftKind::Missing), "{:?}", drift.state);
    // a new share needs its folder
    let mut d2 = applied_shares(&e);
    d2.shares.push(Share { name: "gone".into(), path: "/srv/vol1/gone".into(), ..Default::default() });
    assert!(stage(&e, SHARES_KEY, &d2).unwrap_err().to_string().contains("does not exist"));
    // every exported folder there: a failing exportfs fails the apply again
    e.host.add_dir("/srv/vol1/docs", Some("11111111-2222-4333-8444-555555555555"));
    let mut d3 = applied_shares(&e);
    d3.shares.iter_mut().find(|s| s.name == "docs").unwrap().description = "again".into();
    stage(&e, SHARES_KEY, &d3).unwrap();
    assert!(apply(&e).is_err());
}

/// A share folder a user swapped for a symbolic link (to /etc, say) gets no ACL and no NFS
/// export from rynasd, and the drift check does not read through it; a new share on a link
/// is refused.
#[test]
fn a_share_folder_replaced_by_a_link_gets_no_acl_and_no_export() {
    let e = env();
    stage(&e, USERS_KEY, &users_doc()).unwrap();
    stage(&e, SHARES_KEY, &shares_doc()).unwrap();
    apply(&e).unwrap();
    assert!(read(&e.root, "/etc/exports.d/rynas.exports").contains("/srv/vol1/docs"));
    e.host.state().links.push("/srv/vol1/docs".into());
    e.host.state().log.clear();
    let mut d = applied_shares(&e);
    d.shares.iter_mut().find(|s| s.name == "media").unwrap().description = "films".into();
    stage(&e, SHARES_KEY, &d).unwrap();
    apply(&e).unwrap();
    let log = e.host.state().log.clone();
    assert!(!log.iter().any(|l| l.starts_with("/srv/vol1/docs ")), "{log:?}");
    assert!(log.iter().any(|l| l.starts_with("/srv/vol1/media ")), "{log:?}");
    assert!(!read(&e.root, "/etc/exports.d/rynas.exports").contains("/srv/vol1/docs"));
    let drift = e.cfg.drift().unwrap();
    assert!(!drift.state.iter().any(|s| s.object == "share:docs"), "{:?}", drift.state);
    e.host.add_dir("/srv/vol1/via", None);
    e.host.state().links.push("/srv/vol1/via".into());
    let mut d2 = d.clone();
    d2.shares.push(Share { name: "via".into(), path: "/srv/vol1/via".into(), ..Default::default() });
    assert!(stage(&e, SHARES_KEY, &d2).unwrap_err().to_string().contains("symbolic link"));
}

/// Members of a denied group are entries of their own in the ACL: an apply of the users
/// alone that changes the group rewrites the ACLs of the shares that deny it, only those,
/// and only when the membership changed.
#[test]
fn a_users_apply_rewrites_the_acls_that_deny_a_group() {
    let e = env();
    stage(&e, USERS_KEY, &users_doc()).unwrap();
    stage(&e, SHARES_KEY, &shares_doc()).unwrap();
    apply(&e).unwrap();
    let docs = || e.host.state().acls["/srv/vol1/docs"].clone();
    assert!(docs().contains("user:carol:r-x"));
    e.host.state().log.clear();
    // carol joins interns, denied on docs
    let mut u: UsersConfig = serde_json::from_value(e.cfg.current(USERS_KEY).unwrap().unwrap()).unwrap();
    u.users.iter_mut().find(|x| x.name == "carol").unwrap().groups = vec!["interns".into()];
    stage(&e, USERS_KEY, &u).unwrap();
    apply(&e).unwrap();
    assert!(docs().contains("user:carol:---"), "{:?}", docs());
    let log = e.host.state().log.clone();
    assert_eq!(log.len(), 1, "only docs denies a group: {log:?}");
    // a change that leaves the groups alone writes nothing
    e.host.state().log.clear();
    u.users.iter_mut().find(|x| x.name == "carol").unwrap().full_name = "Carol T.".into();
    stage(&e, USERS_KEY, &u).unwrap();
    apply(&e).unwrap();
    assert!(e.host.state().log.is_empty(), "{:?}", e.host.state().log);
    // out of interns again: her own entry gives read access back
    u.users.iter_mut().find(|x| x.name == "carol").unwrap().groups.clear();
    stage(&e, USERS_KEY, &u).unwrap();
    apply(&e).unwrap();
    assert!(docs().contains("user:carol:r-x"), "{:?}", docs());
}

/// A principal the system does not know (a restored revision, an account removed outside
/// rynas) is left out of the ACL instead of failing every apply of the shares.
#[test]
fn an_unknown_principal_is_left_out_of_the_acl() {
    let e = env();
    stage(&e, USERS_KEY, &users_doc()).unwrap();
    let mut d = shares_doc();
    d.shares[0].permissions.push(perm(PrincipalKind::User, "ghost", Access::Rw));
    d.shares[0].permissions.push(perm(PrincipalKind::Group, "gone", Access::Deny));
    stage(&e, SHARES_KEY, &d).unwrap();
    apply(&e).unwrap();
    let acl = e.host.state().acls["/srv/vol1/docs"].clone();
    assert!(acl.contains("group:office:rwx"), "{acl:?}");
    assert!(!acl.iter().any(|l| l.contains("ghost") || l.contains("gone")), "{acl:?}");
    let drift = e.cfg.drift().unwrap();
    assert!(!drift.state.iter().any(|s| s.object == "share:docs"), "{:?}", drift.state);
}
