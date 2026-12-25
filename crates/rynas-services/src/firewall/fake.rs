//! A stand-in for nft, ss, ip and systemctl (tests and `--dry-system`): the loaded table is a
//! file next to the state, the listening services and cards are those of a small NAS.

use std::path::PathBuf;
use std::sync::Mutex;

use super::{FwRunner, NFT, Out};

/// What a NAS with SMB, NFS, SSH, the web interface, the web access proxy, Avahi, WSD and
/// Tailscale shows in `ss -H -lntup`.
pub const SS: &str = r#"udp UNCONN 0 0 0.0.0.0:3702 0.0.0.0:* users:(("wsdd2",pid=1137,fd=3))
udp UNCONN 0 0 192.168.1.20%eth0:68 0.0.0.0:* users:(("systemd-network",pid=586,fd=26))
udp UNCONN 0 0 0.0.0.0:111 0.0.0.0:* users:(("rpcbind",pid=640,fd=5),("systemd",pid=1,fd=197))
udp UNCONN 0 0 0.0.0.0:39112 0.0.0.0:* users:(("avahi-daemon",pid=713,fd=14))
udp UNCONN 0 0 0.0.0.0:41641 0.0.0.0:* users:(("tailscaled",pid=722,fd=20))
udp UNCONN 0 0 0.0.0.0:5353 0.0.0.0:* users:(("avahi-daemon",pid=713,fd=12))
udp UNCONN 0 0 *:443 *:* users:(("rynas-caddy",pid=945,fd=9))
udp UNCONN 0 0 0.0.0.0:1900 0.0.0.0:*
tcp LISTEN 0 4096 0.0.0.0:111 0.0.0.0:* users:(("rpcbind",pid=640,fd=4),("systemd",pid=1,fd=196))
tcp LISTEN 0 128 0.0.0.0:22 0.0.0.0:* users:(("sshd",pid=900,fd=3))
tcp LISTEN 0 50 0.0.0.0:445 0.0.0.0:* users:(("smbd",pid=1200,fd=31))
tcp LISTEN 0 64 0.0.0.0:2049 0.0.0.0:*
tcp LISTEN 0 64 0.0.0.0:32768 0.0.0.0:*
tcp LISTEN 0 128 127.0.0.1:8080 0.0.0.0:* users:(("rynas-web",pid=800,fd=9))
tcp LISTEN 0 16 127.0.0.1:3493 0.0.0.0:* users:(("upsd",pid=990,fd=4))
tcp LISTEN 0 128 *:80 *:* users:(("rynas-caddy",pid=945,fd=7))
tcp LISTEN 0 1024 *:8443 *:* users:(("rynas-web",pid=800,fd=10))
tcp LISTEN 0 128 *:443 *:* users:(("rynas-caddy",pid=945,fd=8))
tcp LISTEN 0 4096 0.0.0.0:8384 0.0.0.0:* users:(("jellyfin",pid=1500,fd=40))
tcp LISTEN 0 4096 0.0.0.0:8096 0.0.0.0:* users:(("docker-proxy",pid=1600,fd=4))
"#;

pub const IP: &str = r#"[{"ifname":"lo","flags":["LOOPBACK","UP"],"addr_info":[{"local":"127.0.0.1","prefixlen":8}]},
{"ifname":"eth0","flags":["BROADCAST","UP","LOWER_UP"],"addr_info":[{"local":"192.168.1.20","prefixlen":24},{"local":"fe80::2","prefixlen":64}]},
{"ifname":"eth1","flags":["NO-CARRIER","BROADCAST","MULTICAST","UP"],"addr_info":[]},
{"ifname":"tailscale0","flags":["UP"],"addr_info":[{"local":"100.101.102.103","prefixlen":32}]},
{"ifname":"docker0","flags":["UP"],"addr_info":[{"local":"172.17.0.1","prefixlen":16}]}]"#;

pub struct FakeRunner {
    dir: PathBuf,
    nft: bool,
    /// Every command, in order.
    pub log: Mutex<Vec<String>>,
    /// `nft -f` fails while set.
    pub refuse: Mutex<bool>,
    /// What `ip -j addr` says ([`IP`]).
    pub ip: Mutex<String>,
}

impl FakeRunner {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        FakeRunner { dir: dir.into(), nft: true, log: Mutex::new(Vec::new()), refuse: Mutex::new(false), ip: Mutex::new(IP.into()) }
    }

    pub fn without_nft(mut self) -> Self {
        self.nft = false;
        self
    }

    fn loaded_path(&self) -> PathBuf {
        self.dir.join("fake-nft-loaded")
    }

    /// The table loaded now, if any.
    pub fn loaded(&self) -> Option<String> {
        std::fs::read_to_string(self.loaded_path()).ok()
    }
}

fn out(code: i32, stdout: &str) -> Out {
    Out { code: Some(code), stdout: stdout.into(), stderr: String::new() }
}

impl FwRunner for FakeRunner {
    fn run(&self, argv: &[&str]) -> Result<Out, String> {
        self.log.lock().expect("log").push(argv.join(" "));
        Ok(match argv {
            ["ss", ..] => out(0, SS),
            ["ip", "-j", "addr"] => out(0, &self.ip.lock().expect("ip")),
            ["systemctl", "is-active", ..] => out(3, "inactive\n"),
            ["systemctl", ..] | ["systemd-run", ..] => out(0, ""),
            [NFT, "list", "table", ..] => out(if self.loaded().is_some() { 0 } else { 1 }, ""),
            [NFT, "-c", "-f", _] => out(0, ""),
            [NFT, "-f", path] => {
                if *self.refuse.lock().expect("refuse") {
                    return Ok(Out { code: Some(1), stdout: String::new(), stderr: "Error: refused".into() });
                }
                let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
                let _ = std::fs::create_dir_all(&self.dir);
                // a removal followed by the new table, a removal only, or a set update
                if text.contains(" {\n") {
                    std::fs::write(self.loaded_path(), text).map_err(|e| e.to_string())?;
                } else if text.contains("delete table") {
                    let _ = std::fs::remove_file(self.loaded_path());
                } else if self.loaded().is_none() {
                    return Ok(Out { code: Some(1), stdout: String::new(), stderr: "Error: No such file or directory".into() });
                }
                out(0, "")
            }
            _ => Out { code: Some(127), stdout: String::new(), stderr: format!("{}: not in the stand-in", argv[0]) },
        })
    }

    fn has_nft(&self) -> bool {
        self.nft
    }
}
