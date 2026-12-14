//! Trusted browsers: "remember this browser" at a sign-in with TOTP.
//!
//! A browser that signed in with a TOTP (or recovery) code and asked to be remembered gets a
//! token `<id>.<secret>` in its own cookie ([`rynas_api_types::TRUST_COOKIE`]): the id is 96
//! random bits, the secret 256. The NAS keeps, per user, only the SHA-256 of the secret (a fast
//! hash is enough: there is nothing to guess from), the browser's user agent, the client
//! addresses and the times. A later sign-in of the same user from that browser skips the TOTP
//! step, never the password; any other user's sign-in ignores it.
//!
//! The lifetime counts from the sign-in that remembered the browser and is not extended by
//! use. It is the earlier of the lifetime set then and the current setting (`days`, passed in
//! by the caller): lowering the setting shortens what was remembered before, 0 turns every
//! remembered browser down.
//!
//! Records are dropped when TOTP is turned off or set up again ([`crate::totp::TotpManager`]),
//! and by the owner of the store when the password changes or the account is removed or
//! locked (rynasd). Files: one per user in their own directory (0700, files 0600, atomic
//! writes), apart from the TOTP secrets so that configuration backups never carry them.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use base64::Engine;
use rynas_api_types::TrustedBrowser;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::backend::TotpError;
use crate::totp::{private_dir, write_private};
use crate::{Clock, ct_eq, random_bytes, valid_username};

pub const DAY_MS: u64 = 86_400_000;
/// Browsers kept per user: remembering one more drops the one used longest ago.
pub const MAX_PER_USER: usize = 30;
/// Longest user agent kept.
const MAX_AGENT: usize = 512;

/// One remembered browser as stored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedRecord {
    pub id: String,
    /// Hex SHA-256 of the secret part of the token.
    pub hash: String,
    pub created_ms: u64,
    pub last_used_ms: u64,
    /// The end set when it was remembered.
    pub expires_ms: u64,
    #[serde(default)]
    pub first_ip: String,
    #[serde(default)]
    pub last_ip: String,
    #[serde(default)]
    pub user_agent: String,
}

impl TrustedRecord {
    /// The end under the setting `days` (0: already over).
    pub fn ends_ms(&self, days: u32) -> u64 {
        self.expires_ms
            .min(self.created_ms.saturating_add(u64::from(days) * DAY_MS))
    }

    /// The public view (`current`: this is the browser of the request).
    pub fn view(&self, days: u32, current: bool) -> TrustedBrowser {
        let (browser, os) = describe_agent(&self.user_agent);
        TrustedBrowser {
            id: self.id.clone(),
            browser,
            os,
            created_ms: self.created_ms,
            last_used_ms: self.last_used_ms,
            expires_ms: self.ends_ms(days),
            first_ip: self.first_ip.clone(),
            last_ip: self.last_ip.clone(),
            current,
        }
    }
}

/// The browsers of one user.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedFile {
    #[serde(default)]
    pub browsers: Vec<TrustedRecord>,
}

pub trait TrustedStorage: Send + Sync + 'static {
    fn load(&self, user: &str) -> io::Result<Option<TrustedFile>>;
    fn save(&self, user: &str, file: &TrustedFile) -> io::Result<()>;
    fn delete(&self, user: &str) -> io::Result<()>;
    /// The users with a file.
    fn users(&self) -> io::Result<Vec<String>>;
}

#[derive(Default)]
pub struct MemoryTrusted(Mutex<HashMap<String, TrustedFile>>);

impl MemoryTrusted {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, TrustedFile>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl TrustedStorage for MemoryTrusted {
    fn load(&self, user: &str) -> io::Result<Option<TrustedFile>> {
        Ok(self.map().get(user).cloned())
    }
    fn save(&self, user: &str, file: &TrustedFile) -> io::Result<()> {
        self.map().insert(user.into(), file.clone());
        Ok(())
    }
    fn delete(&self, user: &str) -> io::Result<()> {
        self.map().remove(user);
        Ok(())
    }
    fn users(&self) -> io::Result<Vec<String>> {
        Ok(self.map().keys().cloned().collect())
    }
}

/// One JSON file per user in `dir` (0700); files are 0600.
pub struct FileTrusted {
    dir: PathBuf,
}

impl FileTrusted {
    pub fn new(dir: impl Into<PathBuf>) -> io::Result<Self> {
        let dir = dir.into();
        private_dir(&dir)?;
        Ok(Self { dir })
    }

    fn path(&self, user: &str) -> io::Result<PathBuf> {
        if !valid_username(user) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid user name"));
        }
        Ok(self.dir.join(format!("{user}.json")))
    }
}

impl TrustedStorage for FileTrusted {
    fn load(&self, user: &str) -> io::Result<Option<TrustedFile>> {
        match fs::read(self.path(user)?) {
            Ok(b) => serde_json::from_slice(&b)
                .map(Some)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn save(&self, user: &str, file: &TrustedFile) -> io::Result<()> {
        let body = serde_json::to_vec_pretty(file).map_err(io::Error::other)?;
        write_private(&self.dir, &self.path(user)?, &body)
    }

    fn delete(&self, user: &str) -> io::Result<()> {
        match fs::remove_file(self.path(user)?) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    fn users(&self) -> io::Result<Vec<String>> {
        let mut out = Vec::new();
        for e in fs::read_dir(&self.dir)? {
            let name = e?.file_name();
            if let Some(u) = name.to_str().and_then(|n| n.strip_suffix(".json"))
                && valid_username(u)
            {
                out.push(u.to_string());
            }
        }
        Ok(out)
    }
}

/// The browser asking: its address and user agent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustClient {
    #[serde(default)]
    pub ip: String,
    #[serde(default)]
    pub user_agent: String,
}

/// A browser just remembered: the cookie value and when it ends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustGranted {
    pub id: String,
    pub token: String,
    pub expires_ms: u64,
}

/// The id part of a token (`<id>.<secret>`), when it has the shape of one.
pub fn token_id(token: &str) -> Option<&str> {
    let (id, secret) = token.split_once('.')?;
    let ok = |s: &str, n: usize| {
        s.len() == n && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    (ok(id, 16) && ok(secret, 43)).then_some(id)
}

fn hash_secret(secret: &str) -> String {
    Sha256::digest(secret.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn clip(s: &str, n: usize) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .take(n)
        .collect()
}

/// The remembered browsers of every user of one store.
pub struct TrustedBrowsers {
    storage: Box<dyn TrustedStorage>,
    clock: Arc<dyn Clock>,
    /// Serializes read-modify-write cycles.
    lock: Mutex<()>,
}

impl TrustedBrowsers {
    pub fn new(storage: impl TrustedStorage, clock: Arc<dyn Clock>) -> Self {
        Self {
            storage: Box::new(storage),
            clock,
            lock: Mutex::new(()),
        }
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn load(&self, user: &str) -> Result<TrustedFile, TotpError> {
        if !valid_username(user) {
            return Err(TotpError::InvalidUser);
        }
        self.storage
            .load(user)
            .map(Option::unwrap_or_default)
            .map_err(|e| TotpError::Unavailable(e.to_string()))
    }

    fn save(&self, user: &str, f: &TrustedFile) -> Result<(), TotpError> {
        let r = if f.browsers.is_empty() {
            self.storage.delete(user)
        } else {
            self.storage.save(user, f)
        };
        r.map_err(|e| TotpError::Unavailable(e.to_string()))
    }

    /// Remembers a browser of `user` for `days` (`None` when `days` is 0). `replace`: the
    /// token the browser had, dropped when it is one of this user's.
    pub fn trust(
        &self,
        user: &str,
        client: &TrustClient,
        days: u32,
        replace: Option<&str>,
    ) -> Result<Option<TrustGranted>, TotpError> {
        if days == 0 {
            return Ok(None);
        }
        let _g = self.guard();
        let mut f = self.load(user)?;
        let now = self.clock.now_ms();
        f.browsers.retain(|b| b.expires_ms > now);
        if let Some(old) = replace.and_then(token_id) {
            f.browsers.retain(|b| b.id != old);
        }
        while f.browsers.len() >= MAX_PER_USER {
            let oldest = f
                .browsers
                .iter()
                .enumerate()
                .min_by_key(|(_, b)| b.last_used_ms)
                .map(|(i, _)| i)
                .unwrap_or(0);
            f.browsers.remove(oldest);
        }
        let id = b64(&random_bytes::<12>());
        let secret = b64(&random_bytes::<32>());
        let expires_ms = now.saturating_add(u64::from(days) * DAY_MS);
        let ip = clip(&client.ip, 64);
        f.browsers.push(TrustedRecord {
            id: id.clone(),
            hash: hash_secret(&secret),
            created_ms: now,
            last_used_ms: now,
            expires_ms,
            first_ip: ip.clone(),
            last_ip: ip,
            user_agent: clip(&client.user_agent, MAX_AGENT),
        });
        self.save(user, &f)?;
        Ok(Some(TrustGranted {
            token: format!("{id}.{secret}"),
            id,
            expires_ms,
        }))
    }

    /// Whether `token` is a browser `user` remembered and still within `days`: its id, with
    /// the last use noted. Ended ones are dropped on the way.
    pub fn check(
        &self,
        user: &str,
        token: &str,
        client: &TrustClient,
        days: u32,
    ) -> Result<Option<String>, TotpError> {
        let Some(id) = token_id(token) else {
            return Ok(None);
        };
        let secret = &token[id.len() + 1..];
        let _g = self.guard();
        let mut f = self.load(user)?;
        let now = self.clock.now_ms();
        let before = f.browsers.len();
        // ended by their own lifetime: dropped; ended only by the setting: kept (the setting
        // may be raised again) but refused
        f.browsers.retain(|b| b.expires_ms > now);
        let hash = hash_secret(secret);
        let found = f
            .browsers
            .iter_mut()
            .find(|b| b.id == id)
            .filter(|b| ct_eq(&b.hash, &hash) && b.ends_ms(days) > now);
        let Some(b) = found else {
            if f.browsers.len() != before {
                self.save(user, &f)?;
            }
            return Ok(None);
        };
        b.last_used_ms = now;
        b.last_ip = clip(&client.ip, 64);
        let id = b.id.clone();
        self.save(user, &f)?;
        Ok(Some(id))
    }

    /// The browsers of `user` still within `days`, newest use first (stored as they are).
    pub fn list(&self, user: &str, days: u32) -> Result<Vec<TrustedRecord>, TotpError> {
        let now = self.clock.now_ms();
        let mut v: Vec<TrustedRecord> = self
            .load(user)?
            .browsers
            .into_iter()
            .filter(|b| b.ends_ms(days) > now)
            .collect();
        v.sort_by_key(|b| std::cmp::Reverse(b.last_used_ms));
        Ok(v)
    }

    /// Forgets one browser of `user` (`Some(id)`) or all of them: how many went.
    pub fn revoke(&self, user: &str, id: Option<&str>) -> Result<usize, TotpError> {
        let _g = self.guard();
        let mut f = self.load(user)?;
        let before = f.browsers.len();
        match id {
            Some(id) => f.browsers.retain(|b| b.id != id),
            None => f.browsers.clear(),
        }
        let n = before - f.browsers.len();
        if n > 0 {
            self.save(user, &f)?;
        }
        Ok(n)
    }

    /// The users with remembered browsers (ended ones included).
    pub fn users(&self) -> Result<Vec<String>, TotpError> {
        self.storage
            .users()
            .map_err(|e| TotpError::Unavailable(e.to_string()))
    }
}

/// Browser (with its major version) and operating system named from a user agent, for the
/// list; empty when not recognized. Not a security check: the agent is whatever the client
/// sent.
pub fn describe_agent(ua: &str) -> (String, String) {
    let version = |key: &str| -> Option<String> {
        let rest = &ua[ua.find(key)? + key.len()..];
        let v: String = rest.chars().take_while(char::is_ascii_digit).collect();
        (!v.is_empty()).then_some(v)
    };
    let named = |name: &str, key: &str| match version(key) {
        Some(v) => format!("{name} {v}"),
        None => name.to_string(),
    };
    let browser = if ua.contains("Edg/") || ua.contains("EdgA/") || ua.contains("EdgiOS/") {
        named("Edge", if ua.contains("Edg/") { "Edg/" } else if ua.contains("EdgA/") { "EdgA/" } else { "EdgiOS/" })
    } else if ua.contains("OPR/") {
        named("Opera", "OPR/")
    } else if ua.contains("SamsungBrowser/") {
        named("Samsung Internet", "SamsungBrowser/")
    } else if ua.contains("Vivaldi/") {
        named("Vivaldi", "Vivaldi/")
    } else if ua.contains("Firefox/") {
        named("Firefox", "Firefox/")
    } else if ua.contains("FxiOS/") {
        named("Firefox", "FxiOS/")
    } else if ua.contains("CriOS/") {
        named("Chrome", "CriOS/")
    } else if ua.contains("HeadlessChrome/") {
        named("Chrome", "HeadlessChrome/")
    } else if ua.contains("Chromium/") {
        named("Chromium", "Chromium/")
    } else if ua.contains("Chrome/") {
        named("Chrome", "Chrome/")
    } else if ua.contains("Safari/") && ua.contains("Version/") {
        named("Safari", "Version/")
    } else {
        String::new()
    };
    let os = if ua.contains("Android") {
        "Android"
    } else if ua.contains("iPhone") || ua.contains("iPad") || ua.contains("iPod") {
        "iOS"
    } else if ua.contains("Windows") {
        "Windows"
    } else if ua.contains("CrOS") {
        "ChromeOS"
    } else if ua.contains("Mac OS X") || ua.contains("Macintosh") {
        "macOS"
    } else if ua.contains("Linux") || ua.contains("X11") {
        "Linux"
    } else {
        ""
    };
    (browser, os.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ManualClock;

    const T0: u64 = 1_800_000_000_000;

    fn store() -> (TrustedBrowsers, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new(T0));
        (TrustedBrowsers::new(MemoryTrusted::default(), clock.clone()), clock)
    }

    fn client(ip: &str) -> TrustClient {
        TrustClient {
            ip: ip.into(),
            user_agent: "Mozilla/5.0 (X11; Linux x86_64; rv:146.0) Gecko/20100101 Firefox/146.0".into(),
        }
    }

    #[test]
    fn a_remembered_browser_passes_for_its_user_only_until_it_ends() {
        let (s, clock) = store();
        let g = s.trust("bob", &client("192.0.2.1"), 30, None).unwrap().unwrap();
        assert_eq!(token_id(&g.token), Some(g.id.as_str()));
        assert_eq!(g.expires_ms, T0 + 30 * DAY_MS);
        // only the hash is stored
        let rec = &s.list("bob", 30).unwrap()[0];
        assert!(!rec.hash.is_empty() && !g.token.contains(&rec.hash));
        assert_eq!(rec.first_ip, "192.0.2.1");

        clock.advance_ms(DAY_MS);
        assert_eq!(s.check("bob", &g.token, &client("192.0.2.9"), 30).unwrap(), Some(g.id.clone()));
        let rec = &s.list("bob", 30).unwrap()[0];
        assert_eq!((rec.last_used_ms, rec.last_ip.as_str()), (T0 + DAY_MS, "192.0.2.9"));
        // another user, a changed secret, garbage: refused
        assert_eq!(s.check("alice", &g.token, &client("x"), 30).unwrap(), None);
        let mut bad = g.token.clone();
        let last = bad.pop().unwrap();
        bad.push(if last == 'A' { 'B' } else { 'A' });
        assert_eq!(s.check("bob", &bad, &client("x"), 30).unwrap(), None);
        assert_eq!(s.check("bob", "nonsense", &client("x"), 30).unwrap(), None);
        // use does not extend it: after 30 days from the sign-in it is over and dropped
        clock.set_ms(T0 + 30 * DAY_MS);
        assert_eq!(s.check("bob", &g.token, &client("x"), 30).unwrap(), None);
        assert!(s.list("bob", 365).unwrap().is_empty());
        assert!(s.users().unwrap().is_empty());
    }

    #[test]
    fn the_setting_shortens_or_turns_down_what_was_remembered() {
        let (s, clock) = store();
        assert_eq!(s.trust("bob", &client("a"), 0, None).unwrap(), None);
        let g = s.trust("bob", &client("a"), 30, None).unwrap().unwrap();
        clock.advance_ms(8 * DAY_MS);
        // off: refused, but not dropped (turning it on again within 30 days accepts it)
        assert_eq!(s.check("bob", &g.token, &client("a"), 0).unwrap(), None);
        assert_eq!(s.list("bob", 30).unwrap().len(), 1);
        // 7 days: over for this one
        assert_eq!(s.check("bob", &g.token, &client("a"), 7).unwrap(), None);
        // a longer setting does not lengthen it past its own end
        let g2 = s.trust("bob", &client("a"), 10, None).unwrap().unwrap();
        clock.advance_ms(11 * DAY_MS);
        assert_eq!(s.check("bob", &g2.token, &client("a"), 365).unwrap(), None);
    }

    #[test]
    fn revoking_one_all_and_replacing_the_old_token() {
        let (s, _) = store();
        let a = s.trust("bob", &client("a"), 30, None).unwrap().unwrap();
        let b = s.trust("bob", &client("b"), 30, None).unwrap().unwrap();
        // the same browser remembered again: its old token goes
        let b2 = s.trust("bob", &client("b"), 30, Some(&b.token)).unwrap().unwrap();
        assert_eq!(s.list("bob", 30).unwrap().len(), 2);
        assert_eq!(s.check("bob", &b.token, &client("b"), 30).unwrap(), None);
        // someone else's token is not dropped by a replace
        let c = s.trust("carol", &client("c"), 30, None).unwrap().unwrap();
        s.trust("bob", &client("b"), 30, Some(&c.token)).unwrap().unwrap();
        assert!(s.check("carol", &c.token, &client("c"), 30).unwrap().is_some());

        assert_eq!(s.revoke("bob", Some(&a.id)).unwrap(), 1);
        assert_eq!(s.revoke("bob", Some(&a.id)).unwrap(), 0);
        assert_eq!(s.check("bob", &a.token, &client("a"), 30).unwrap(), None);
        assert!(s.check("bob", &b2.token, &client("b"), 30).unwrap().is_some());
        assert_eq!(s.revoke("bob", None).unwrap(), 2);
        assert!(s.list("bob", 30).unwrap().is_empty());
        assert_eq!(s.users().unwrap(), vec!["carol".to_string()]);
        assert_eq!(s.trust("../x", &client("a"), 30, None), Err(TotpError::InvalidUser));
    }

    #[test]
    fn the_oldest_goes_beyond_the_limit() {
        let (s, clock) = store();
        let first = s.trust("bob", &client("a"), 30, None).unwrap().unwrap();
        for _ in 0..MAX_PER_USER {
            clock.advance_ms(1000);
            s.trust("bob", &client("a"), 30, None).unwrap().unwrap();
        }
        assert_eq!(s.list("bob", 30).unwrap().len(), MAX_PER_USER);
        assert_eq!(s.check("bob", &first.token, &client("a"), 30).unwrap(), None);
    }

    #[test]
    fn file_store_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("rynas-auth-trusted-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let s = TrustedBrowsers::new(FileTrusted::new(&dir).unwrap(), Arc::new(ManualClock::new(T0)));
        let g = s.trust("bob", &client("a"), 30, None).unwrap().unwrap();
        let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join("bob.json")), 0o600);
        let text = fs::read_to_string(dir.join("bob.json")).unwrap();
        assert!(!text.contains(g.token.split_once('.').unwrap().1));
        assert_eq!(s.users().unwrap(), vec!["bob".to_string()]);
        s.revoke("bob", None).unwrap();
        assert!(!dir.join("bob.json").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn agents_are_named() {
        let cases = [
            ("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36", "Chrome 142", "Windows"),
            ("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36 Edg/142.0.0.0", "Edge 142", "Windows"),
            ("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Safari/605.1.15", "Safari 18", "macOS"),
            ("Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Mobile/15E148 Safari/604.1", "Safari 18", "iOS"),
            ("Mozilla/5.0 (Linux; Android 15) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Mobile Safari/537.36", "Chrome 142", "Android"),
            ("Mozilla/5.0 (X11; Linux x86_64; rv:146.0) Gecko/20100101 Firefox/146.0", "Firefox 146", "Linux"),
            ("curl/8.0", "", ""),
        ];
        for (ua, b, o) in cases {
            assert_eq!(describe_agent(ua), (b.to_string(), o.to_string()), "{ua}");
        }
    }
}
