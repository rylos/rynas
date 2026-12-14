//! B3 cloud sign-in, the pure part (docs/backup/b3-work-packages.md, package A): the checks
//! of the address the user pastes back, rclone's `config create --non-interactive` questions,
//! and the sealed configuration section. No process, no network: rynasd's
//! `restic_backup/cloud.rs` runs rclone.
//!
//! The flow (docs/backup/plan.md "B3 API"): rynasd runs `rclone authorize <type> […]
//! --auth-no-open-browser` on the NAS, requests rclone's local `/auth?state=…` link itself
//! and hands the provider's sign-in address (the 302 `Location`) to the browser. The provider
//! sends the browser to `http://127.0.0.1:53682/?code=…&state=…` (or `localhost`), which fails
//! on the user's machine; the user pastes that address, [`parse_redirect`] checks it, and
//! rynasd sends the same query to rclone on the NAS' loopback.

use std::path::PathBuf;
use std::sync::Mutex;

use rynas_api_types::backup::{CloudChoice, CloudProviderId, CloudQuestion, OwnClient, RCLONE_REDIRECT_PORT};

/// The longest pasted address accepted.
pub const MAX_REDIRECT_BYTES: usize = 4096;

/// What [`parse_redirect`] found in a pasted address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirect {
    /// The query exactly as pasted (`code=…&state=…`, pCloud's `hostname=…` too): forwarded
    /// unchanged to `http://127.0.0.1:53682/?<query>`.
    pub query: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedirectError {
    /// Not `http://127.0.0.1:53682/…` or `http://localhost:53682/…` (with or without the
    /// scheme), or not parseable.
    NotTheRedirect,
    /// No `code`.
    NoCode,
    /// `state` differs from the session's (missing is accepted only when `state_blank_ok`).
    StateMismatch,
    /// The provider answered `error=…` (access denied…): its text, shortened.
    Denied(String),
}

/// `%XX` and `+` decoded (a query value); invalid escapes are kept as they are.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                let hex = |c: u8| (c as char).to_digit(16);
                match (hex(b[i + 1]), hex(b[i + 2])) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        i += 3;
                        continue;
                    }
                    _ => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The pairs of a query, values decoded.
fn query_pairs(q: &str) -> Vec<(String, String)> {
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(p), String::new()),
        })
        .collect()
}

/// A provider's text for the user: control characters dropped, at most 200 characters.
fn short_text(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(200).collect()
}

/// Checks a pasted address against the sign-in's `state` (the one in rclone's `/auth` link).
/// pCloud returns no `state` (`state_blank_ok`, as rclone's own pCloud backend accepts).
/// At most 4 KiB; whitespace around it trimmed; percent-encoding left as it is.
pub fn parse_redirect(pasted: &str, state: &str, state_blank_ok: bool) -> Result<Redirect, RedirectError> {
    use RedirectError::*;
    let s = pasted.trim();
    if s.is_empty() || s.len() > MAX_REDIRECT_BYTES {
        return Err(NotTheRedirect);
    }
    // the query goes on an HTTP request line as it is: nothing that would split it
    if s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(NotTheRedirect);
    }
    let rest = match s.find("://") {
        Some(i) if s[..i].eq_ignore_ascii_case("http") => &s[i + 3..],
        Some(_) => return Err(NotTheRedirect),
        None => s,
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let Some((host, port)) = authority.rsplit_once(':') else {
        return Err(NotTheRedirect);
    };
    if !(host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost")) || port != RCLONE_REDIRECT_PORT.to_string() {
        return Err(NotTheRedirect);
    }
    // the fragment is never sent by a browser: dropped
    let tail = tail.split('#').next().unwrap_or("");
    let (path, query) = tail.split_once('?').unwrap_or((tail, ""));
    if !(path.is_empty() || path == "/") || query.is_empty() {
        return Err(NotTheRedirect);
    }
    let pairs = query_pairs(query);
    let get = |k: &str| pairs.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    if let Some(e) = get("error") {
        let text = get("error_description").filter(|d| !d.is_empty()).unwrap_or(e);
        return Err(Denied(short_text(text)));
    }
    match get("state").filter(|v| !v.is_empty()) {
        Some(v) if v == percent_decode(state) => {}
        None if state_blank_ok => {}
        _ => return Err(StateMismatch),
    }
    if get("code").is_none_or(str::is_empty) {
        return Err(NoCode);
    }
    Ok(Redirect { query: query.to_string() })
}

/// The `state` of rclone's local link `http://127.0.0.1:53682/auth?state=<state>` (from its
/// "Please go to the following link" line).
pub fn auth_link_state(line: &str) -> Option<String> {
    let marker = format!(":{RCLONE_REDIRECT_PORT}/auth?state=");
    let i = line.find(&marker)?;
    let host = &line[..i];
    if !(host.ends_with("http://127.0.0.1") || host.ends_with("http://localhost")) {
        return None;
    }
    let v: String = line[i + marker.len()..]
        .chars()
        .take_while(|c| !c.is_whitespace() && *c != '&' && *c != '#')
        .collect();
    (!v.is_empty() && v.len() <= 256).then_some(v)
}

/// The token between rclone authorize's `Paste the following into your remote machine --->`
/// and `<---End paste` lines.
pub fn authorize_result(stdout: &str) -> Option<String> {
    let mut lines = stdout.lines();
    lines.find(|l| l.contains("Paste the following into your remote machine --->"))?;
    let mut out = String::new();
    for l in lines {
        if l.contains("<---End paste") {
            let t = out.trim().to_string();
            return (!t.is_empty()).then_some(t);
        }
        out.push_str(l.trim());
    }
    None
}

/// One answer of `rclone config create … --non-interactive` (JSON `State`, `Option`,
/// `Error`): `None` when `State` is empty (done).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub state: String,
    pub question: CloudQuestion,
    pub error: String,
}

#[derive(serde::Deserialize)]
struct RawStep {
    #[serde(rename = "State", default)]
    state: String,
    #[serde(rename = "Option", default)]
    option: Option<RawOption>,
    #[serde(rename = "Error", default)]
    error: String,
}

#[derive(serde::Deserialize)]
struct RawOption {
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "Help", default)]
    help: String,
    #[serde(rename = "Examples", default)]
    examples: Option<Vec<RawExample>>,
    #[serde(rename = "Exclusive", default)]
    exclusive: bool,
}

#[derive(serde::Deserialize)]
struct RawExample {
    #[serde(rename = "Value", default)]
    value: String,
    #[serde(rename = "Help", default)]
    help: String,
}

/// Parses one answer of `rclone config create|update … --non-interactive`. `Ok(None)`: no
/// more questions. A final answer with an `Error` is an `Err` (its text).
pub fn parse_step(json: &str) -> Result<Option<Step>, String> {
    let raw: RawStep = serde_json::from_str(json.trim()).map_err(|e| format!("unexpected answer from rclone: {e}"))?;
    if raw.state.is_empty() {
        return if raw.error.is_empty() { Ok(None) } else { Err(short_text(&raw.error)) };
    }
    let o = raw.option.ok_or("rclone asked nothing in a step")?;
    let choices: Vec<CloudChoice> = o
        .examples
        .unwrap_or_default()
        .into_iter()
        .map(|e| CloudChoice {
            value: e.value,
            label: e.help,
        })
        .collect();
    Ok(Some(Step {
        state: raw.state,
        question: CloudQuestion {
            name: o.name,
            help: o.help,
            free_text: !o.exclusive || choices.is_empty(),
            choices,
        },
        error: raw.error,
    }))
}

/// The answer rynas gives itself (never asks the user): `config_is_local` → `false`,
/// `config_token` → the token, Drive's `config_change_team_drive` → `false`, OneDrive's
/// `config_type` → `onedrive`, its drive when there is only one… `None`: the user chooses.
pub fn auto_answer(provider: CloudProviderId, question: &CloudQuestion, token: &str) -> Option<String> {
    let only = || match question.choices.as_slice() {
        [one] => Some(one.value.clone()),
        _ => None,
    };
    match (provider, question.name.as_str()) {
        // the sign-in already happened in the user's browser
        (_, "config_is_local") => Some("false".into()),
        (_, "config_token") => Some(token.to_string()),
        // rclone's shared client for Drive is being retired: going on with it is what "no
        // own client" means (Advanced offers one)
        (CloudProviderId::Drive, "config_shared_client_id") => Some("true".into()),
        (CloudProviderId::Drive, "config_change_team_drive") => Some("false".into()),
        // OneDrive: the personal or business drive of the account (not a site or a search)
        (CloudProviderId::Onedrive, "config_type") => Some("onedrive".into()),
        (CloudProviderId::Onedrive, "config_driveid") => only(),
        (CloudProviderId::Onedrive, "config_drive_ok") => Some("true".into()),
        _ => None,
    }
}

/// The options rclone is given for a provider at the start (`scope = drive.file` for a
/// limited Drive access, the own client id and secret).
pub fn start_options(
    provider: CloudProviderId,
    limited_access: bool,
    own_client: Option<&OwnClient>,
) -> Vec<(String, String)> {
    let mut v = Vec::new();
    if let Some(c) = own_client.filter(|c| !c.client_id.trim().is_empty()) {
        v.push(("client_id".into(), c.client_id.trim().to_string()));
        if !c.client_secret.trim().is_empty() {
            v.push(("client_secret".into(), c.client_secret.trim().to_string()));
        }
    }
    if provider == CloudProviderId::Drive {
        v.push(("scope".into(), if limited_access { "drive.file" } else { "drive" }.into()));
    }
    v
}

/// The configuration section's name for a sign-in: `rynas-<rclone type>-<8 hex of id>`.
pub fn remote_name(provider: CloudProviderId, id: &str) -> String {
    let hex: String = id
        .chars()
        .filter(char::is_ascii_hexdigit)
        .map(|c| c.to_ascii_lowercase())
        .take(8)
        .collect();
    format!("rynas-{}-{hex}", provider.rclone_type())
}

/// The cloud drive of an rclone configuration (its section's `type = …`), for
/// [`BackupJobView::cloud_provider`](rynas_api_types::backup::BackupJobView::cloud_provider).
pub fn provider_of_config(rclone_config: &str) -> Option<CloudProviderId> {
    rclone_config.lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        (k.trim() == "type").then(|| CloudProviderId::from_rclone_type(v.trim())).flatten()
    })
}

/// A configuration file with one section, as rclone writes it (`key = value`). Option names
/// are `[A-Za-z0-9_]`; values with a line break are refused (they would start another key).
pub fn config_section(name: &str, typ: &str, options: &[(String, String)]) -> Result<String, String> {
    let mut s = format!("[{name}]\ntype = {typ}\n");
    for (k, v) in options {
        if k.is_empty() || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') || v.contains(['\n', '\r']) {
            return Err(format!("invalid option {k}"));
        }
        s.push_str(&format!("{k} = {v}\n"));
    }
    Ok(s)
}

/// The version in `rclone version`'s first line (`rclone v1.76.1` → `1.76.1`).
pub fn parse_version(out: &str) -> Option<String> {
    let l = out.lines().next()?.trim();
    let v = l.strip_prefix("rclone ")?.trim().trim_start_matches('v');
    let v: String = v
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
        .collect();
    v.split('.').next().is_some_and(|m| m.parse::<u32>().is_ok()).then_some(v)
}

/// `version` is at least `min` (numeric `major.minor.patch`; a suffix such as `-DEV` ignored).
pub fn version_at_least(version: &str, min: &str) -> bool {
    let nums = |s: &str| -> Vec<u32> {
        s.split(['-', '+'])
            .next()
            .unwrap_or("")
            .split('.')
            .map(|p| p.parse().unwrap_or(0))
            .collect()
    };
    let (a, b) = (nums(version), nums(min));
    for i in 0..3 {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y {
            return x > y;
        }
    }
    true
}

/// `rclone about <remote>: --json` → (total, free) bytes.
pub fn parse_about(json: &str) -> Option<(Option<u64>, Option<u64>)> {
    let v: serde_json::Value = serde_json::from_str(json.trim()).ok()?;
    let total = v.get("total").and_then(serde_json::Value::as_u64);
    let free = v.get("free").and_then(serde_json::Value::as_u64);
    (total.is_some() || free.is_some()).then_some((total, free))
}

/// Test hooks of the sign-in: set by a test binary, never reachable from the API; rynasd
/// honours them only when the backup worker runs as a plain child (tests, `--dry-system`),
/// never with its production launch.
#[derive(Debug, Clone, Default)]
pub struct TestHooks {
    /// The rclone binary.
    pub rclone: Option<PathBuf>,
    /// More options of the configuration section (a fake provider's `auth_url`,
    /// `token_url`).
    pub options: Vec<(String, String)>,
    /// Appended to the finished configuration (another section, e.g. a `local` remote).
    pub extra_config: String,
    /// A shorter life of a sign-in (seconds) than `CLOUD_SIGNIN_TTL_S`.
    pub ttl_s: Option<u64>,
}

static HOOKS: Mutex<Option<TestHooks>> = Mutex::new(None);

/// Sets (or clears) the [`TestHooks`].
pub fn set_test_hooks(h: Option<TestHooks>) {
    *HOOKS.lock().unwrap_or_else(|p| p.into_inner()) = h;
}

pub fn test_hooks() -> Option<TestHooks> {
    HOOKS.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ST: &str = "N6c18Qa4YvywZgb3ZJnlhA";

    #[test]
    fn a_pasted_address_is_checked() {
        let ok = |s: &str| parse_redirect(s, ST, false);
        let q = format!("code=4/0Ab-x_y&scope=a%20b&state={ST}");
        for p in [
            format!("http://127.0.0.1:53682/?{q}"),
            format!("  http://127.0.0.1:53682/?{q}\n"),
            format!("127.0.0.1:53682/?{q}"),
            format!("http://localhost:53682/?{q}"),
            format!("HTTP://LOCALHOST:53682?{q}"),
            format!("localhost:53682/?{q}#frag"),
        ] {
            assert_eq!(ok(&p), Ok(Redirect { query: q.clone() }), "{p}");
        }
        // the query forwarded byte for byte, percent-encoding kept
        let enc = "code=a%2Fb&state=N6c18Qa4YvywZgb3ZJnlhA";
        assert_eq!(ok(&format!("http://127.0.0.1:53682/?{enc}")).unwrap().query, enc);
        // a percent-encoded state matches
        let enc = "code=x&state=N6c18Qa4Yvy%77Zgb3ZJnlhA";
        assert_eq!(ok(&format!("http://127.0.0.1:53682/?{enc}")).unwrap().query, enc);
        for bad in [
            format!("https://127.0.0.1:53682/?{q}"),
            format!("ftp://127.0.0.1:53682/?{q}"),
            format!("http://127.0.0.2:53682/?{q}"),
            format!("http://evil.example:53682/?{q}"),
            format!("http://127.0.0.1:53683/?{q}"),
            format!("http://127.0.0.1/?{q}"),
            format!("http://user@127.0.0.1:53682/?{q}"),
            format!("http://127.0.0.1:53682/auth?{q}"),
            "http://127.0.0.1:53682/".to_string(),
            format!("http://127.0.0.1:53682/?{q} x"),
            format!("http://127.0.0.1:53682/?{q}{}", "a".repeat(MAX_REDIRECT_BYTES)),
            String::new(),
        ] {
            assert_eq!(ok(&bad), Err(RedirectError::NotTheRedirect), "{bad}");
        }
        assert_eq!(ok("http://127.0.0.1:53682/?code=x&state=other"), Err(RedirectError::StateMismatch));
        assert_eq!(ok("http://127.0.0.1:53682/?code=x"), Err(RedirectError::StateMismatch));
        assert_eq!(ok(&format!("http://127.0.0.1:53682/?state={ST}")), Err(RedirectError::NoCode));
        assert_eq!(ok(&format!("http://127.0.0.1:53682/?code=&state={ST}")), Err(RedirectError::NoCode));
        assert_eq!(
            ok(&format!("http://127.0.0.1:53682/?error=access_denied&state={ST}")),
            Err(RedirectError::Denied("access_denied".into()))
        );
        assert_eq!(
            ok("http://127.0.0.1:53682/?error=access_denied&error_description=The+user+said+no"),
            Err(RedirectError::Denied("The user said no".into()))
        );
    }

    #[test]
    fn pcloud_sends_no_state_and_its_hostname() {
        let p = "http://localhost:53682/?code=XYZ&locationid=2&hostname=eapi.pcloud.com";
        assert_eq!(parse_redirect(p, ST, true).unwrap().query, "code=XYZ&locationid=2&hostname=eapi.pcloud.com");
        assert_eq!(parse_redirect(p, ST, false), Err(RedirectError::StateMismatch));
        // a state that is there must still match
        assert_eq!(
            parse_redirect("http://localhost:53682/?code=XYZ&state=bad", ST, true),
            Err(RedirectError::StateMismatch)
        );
    }

    #[test]
    fn percent_decoding() {
        assert_eq!(percent_decode("a%20b+c%2F"), "a b c/");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz%4"), "%zz%4");
    }

    #[test]
    fn the_state_of_rclones_link() {
        let l = "2026/12/14 15:25:12 NOTICE: Please go to the following link: http://127.0.0.1:53682/auth?state=N6c18Qa4YvywZgb3ZJnlhA";
        assert_eq!(auth_link_state(l).as_deref(), Some(ST));
        assert_eq!(auth_link_state("NOTICE: Waiting for code..."), None);
        assert_eq!(auth_link_state("go to http://example.com:53682/auth?state=x"), None);
        assert_eq!(auth_link_state("http://localhost:53682/auth?state=abc def").as_deref(), Some("abc"));
    }

    #[test]
    fn the_token_of_rclone_authorize() {
        let out = "Paste the following into your remote machine --->\neyJ0b2tlbiI6\nIn0\n<---End paste\n";
        assert_eq!(authorize_result(out).as_deref(), Some("eyJ0b2tlbiI6In0"));
        let json = "x\nPaste the following into your remote machine --->\n{\"access_token\":\"a\"}\n<---End paste\n";
        assert_eq!(authorize_result(json).as_deref(), Some("{\"access_token\":\"a\"}"));
        assert_eq!(authorize_result("Paste the following into your remote machine --->\n\n<---End paste"), None);
        assert_eq!(authorize_result("Paste the following into your remote machine --->\nabc"), None);
        assert_eq!(authorize_result(""), None);
    }

    #[test]
    fn rclones_questions() {
        let j = r#"{"State":"teamdrive_ok","Option":{"Name":"config_change_team_drive","Help":"Configure this as a Shared Drive (Team Drive)?\n","Default":false,"Examples":[{"Value":"true","Help":"Yes"},{"Value":"false","Help":"No"}],"Exclusive":true},"Error":"","Result":""}"#;
        let s = parse_step(j).unwrap().unwrap();
        assert_eq!(s.state, "teamdrive_ok");
        assert_eq!(s.question.name, "config_change_team_drive");
        assert_eq!(s.question.choices.len(), 2);
        assert!(!s.question.free_text);
        assert_eq!(auto_answer(CloudProviderId::Drive, &s.question, "t").as_deref(), Some("false"));
        assert_eq!(parse_step(r#"{"State":"","Option":null,"Error":"","Result":""}"#), Ok(None));
        assert_eq!(parse_step(r#"{"State":"","Option":null,"Error":"bad token"}"#), Err("bad token".into()));
        assert!(parse_step("Error: couldn't find type").is_err());
        let tok = r#"{"State":"*oauth-authorize","Option":{"Name":"config_token","Help":"paste","Examples":null,"Exclusive":false},"Error":""}"#;
        let s = parse_step(tok).unwrap().unwrap();
        assert!(s.question.free_text);
        assert_eq!(auto_answer(CloudProviderId::Box, &s.question, "TOKEN").as_deref(), Some("TOKEN"));
        let drives = CloudQuestion {
            name: "config_driveid".into(),
            help: String::new(),
            choices: vec![
                CloudChoice { value: "a".into(), label: "OneDrive (personal)".into() },
                CloudChoice { value: "b".into(), label: "Documents".into() },
            ],
            free_text: false,
        };
        assert_eq!(auto_answer(CloudProviderId::Onedrive, &drives, "t"), None);
        let one = CloudQuestion { choices: drives.choices[..1].to_vec(), ..drives.clone() };
        assert_eq!(auto_answer(CloudProviderId::Onedrive, &one, "t").as_deref(), Some("a"));
        let other = CloudQuestion { name: "something_new".into(), ..drives };
        assert_eq!(auto_answer(CloudProviderId::Dropbox, &other, "t"), None);
    }

    #[test]
    fn start_options_and_names() {
        let own = OwnClient { client_id: " id ".into(), client_secret: "sec".into() };
        assert_eq!(
            start_options(CloudProviderId::Drive, true, Some(&own)),
            vec![
                ("client_id".to_string(), "id".to_string()),
                ("client_secret".to_string(), "sec".to_string()),
                ("scope".to_string(), "drive.file".to_string())
            ]
        );
        assert_eq!(start_options(CloudProviderId::Drive, false, None), vec![("scope".to_string(), "drive".to_string())]);
        assert!(start_options(CloudProviderId::Dropbox, true, None).is_empty());
        let blank = OwnClient::default();
        assert!(start_options(CloudProviderId::Box, true, Some(&blank)).is_empty());
        assert_eq!(remote_name(CloudProviderId::Onedrive, "0A1B2c3d4e5f6789"), "rynas-onedrive-0a1b2c3d");
        let cfg = "[rynas-drive-0a1b2c3d]\ntype = drive\nscope = drive.file\ntoken = {}\n";
        assert_eq!(provider_of_config(cfg), Some(CloudProviderId::Drive));
        assert_eq!(provider_of_config("[x]\ntype = s3\n"), None);
        assert_eq!(provider_of_config(""), None);
        assert_eq!(
            config_section("r", "drive", &[("scope".into(), "drive".into())]).unwrap(),
            "[r]\ntype = drive\nscope = drive\n"
        );
        assert!(config_section("r", "drive", &[("a".into(), "x\ny = z".into())]).is_err());
        assert!(config_section("r", "drive", &[("a b".into(), "x".into())]).is_err());
    }

    #[test]
    fn versions() {
        assert_eq!(parse_version("rclone v1.76.1\n- os/version: debian").as_deref(), Some("1.76.1"));
        assert_eq!(parse_version("rclone v1.60.1-DEV\n").as_deref(), Some("1.60.1-DEV"));
        assert_eq!(parse_version("something else"), None);
        assert!(version_at_least("1.60.1-DEV", "1.60.0"));
        assert!(version_at_least("1.76.1", "1.60.0"));
        assert!(version_at_least("1.60.0", "1.60.0"));
        assert!(!version_at_least("1.59.9", "1.60.0"));
        assert!(!version_at_least("0.99", "1.60.0"));
        assert_eq!(parse_about(r#"{"total":100,"used":40,"free":60}"#), Some((Some(100), Some(60))));
        assert_eq!(parse_about(r#"{"used":40}"#), None);
        assert_eq!(parse_about("nope"), None);
    }
}
