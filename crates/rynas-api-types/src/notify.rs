//! Notifications (`/api/v1/notifications`): events, targets (channels) and rules (matchers).
//!
//! Model (D-NOTIFY, Proxmox targets + matchers, TrueNAS stateful alerts):
//! - an **event** is emitted by a source with a `key`; `firing`/`resolved` events open and
//!   close a condition (notified only on transitions, with reminders while it stays open),
//!   `oneshot` events are single facts (deduplicated by key for a few minutes);
//! - a **target** is where notifications go (SMTP, ntfy, Telegram, Gotify, webhook, the web
//!   interface); its secrets are write-only;
//! - a **rule** selects events (severity, categories, source, fields) and sends them to
//!   targets, with quiet hours (never holding `critical`), a grouping window and a reminder
//!   interval.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// What an event is about.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum NotifyCategory {
    Storage,
    Hardware,
    Ups,
    #[default]
    System,
    Security,
    Update,
    Backup,
    App,
    Task,
    /// A user's own file transfers (`files.job_*`): selected only by rules that name this
    /// category, and delivered to `device` targets only when the device belongs to the
    /// event's `user` (docs/phase2/mobile-devices.md §4).
    Files,
    /// The Surveillance plugin's alerts (`surveillance.motion`): selected only by rules that
    /// name this category; never delivered to `device` targets through rules (rynasd pushes
    /// them to the devices of the users the plugin names, `docs/surveillance/01-architecture.md`
    /// §11).
    Surveillance,
}

impl NotifyCategory {
    pub const ALL: [NotifyCategory; 11] = [
        Self::Storage,
        Self::Hardware,
        Self::Ups,
        Self::System,
        Self::Security,
        Self::Update,
        Self::Backup,
        Self::App,
        Self::Task,
        Self::Files,
        Self::Surveillance,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Storage => "storage",
            Self::Hardware => "hardware",
            Self::Ups => "ups",
            Self::System => "system",
            Self::Security => "security",
            Self::Update => "update",
            Self::Backup => "backup",
            Self::App => "app",
            Self::Task => "task",
            Self::Files => "files",
            Self::Surveillance => "surveillance",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.as_str() == s)
    }

    /// Events of this category reach a rule only when the rule names it (personal events, not
    /// for the administrators' catch-all rules).
    pub fn opt_in(self) -> bool {
        matches!(self, Self::Files | Self::Surveillance)
    }
}

/// Ordered: `info < notice < warning < error < critical`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum NotifySeverity {
    #[default]
    Info,
    Notice,
    Warning,
    Error,
    Critical,
}

impl NotifySeverity {
    pub const ALL: [NotifySeverity; 5] = [
        Self::Info,
        Self::Notice,
        Self::Warning,
        Self::Error,
        Self::Critical,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Notice => "notice",
            Self::Warning => "warning",
            Self::Error => "error",
            Self::Critical => "critical",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.as_str() == s)
    }
}

/// `firing`/`resolved` open and close the condition named by the key; `oneshot` is a fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EventState {
    Firing,
    Resolved,
    #[default]
    Oneshot,
}

impl EventState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Firing => "firing",
            Self::Resolved => "resolved",
            Self::Oneshot => "oneshot",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [Self::Firing, Self::Resolved, Self::Oneshot]
            .into_iter()
            .find(|c| c.as_str() == s)
    }
}

/// How a notification body is meant to be shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BodyFormat {
    /// Prose: may be reflowed.
    #[default]
    Text,
    /// Command output or a log excerpt: monospace, line breaks kept.
    Log,
}

impl BodyFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Log => "log",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [Self::Text, Self::Log]
            .into_iter()
            .find(|c| c.as_str() == s)
    }
}

/// A link shown with a notification (UI page, documentation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EventAction {
    pub label: String,
    pub url: String,
}

/// What a source emits. `source` is set by the emitter inside rynas (plugins get
/// `plugin:<id>` from the core, synodeb events `synodeb:<source>`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct NewEvent {
    /// e.g. "storage", "auth", "task", "hardware", "synodeb:smartd".
    pub source: String,
    pub category: NotifyCategory,
    pub severity: NotifySeverity,
    /// State/dedup key, e.g. "storage:md:md2:degraded". Required for firing/resolved; for
    /// oneshot events it deduplicates repeats within a few minutes (default: source + title).
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub state: EventState,
    /// One line (at most 200 characters are kept).
    pub title: String,
    /// Plain text (at most 4000 characters are kept).
    #[serde(default)]
    pub body: String,
    /// Machine-readable details (disk, array, user...), usable by rules and templates.
    #[serde(default)]
    pub fields: BTreeMap<String, String>,
    #[serde(default)]
    pub actions: Vec<EventAction>,
    /// Stable event code (`hw.fan_stopped`, `synodeb.unit_failed`; empty = none). Clients
    /// translate the title and body from the code and `fields` (code table in
    /// `docs/phase1/plan.md`, "Event codes"); `title` and `body` stay the English fallback
    /// and are what rules see.
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub body_format: BodyFormat,
    /// Stored without a message to any target: a resolution of a condition the administrator
    /// ended by choice (automatic time sync turned off), nothing to tell; or a new firing
    /// event its sender delivers itself (a restore request pushed to the phones).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub quiet: bool,
}

/// `GET /api/v1/notifications`: one stored event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Notification {
    pub id: u64,
    pub ts_ms: u64,
    /// Last repetition of the same event (deduplicated while firing or within the oneshot
    /// window); equals `ts_ms` when it happened once.
    pub last_ms: u64,
    /// How many times it was emitted (1 = once).
    pub count: u32,
    pub source: String,
    pub category: NotifyCategory,
    pub severity: NotifySeverity,
    pub key: String,
    pub state: EventState,
    pub title: String,
    pub body: String,
    pub fields: BTreeMap<String, String>,
    pub actions: Vec<EventAction>,
    /// Stable event code (see [`NewEvent::code`]); empty = none.
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub body_format: BodyFormat,
    /// The key was silenced when it arrived: stored, not sent.
    pub silenced: bool,
    pub acked_ms: Option<u64>,
    pub acked_by: Option<String>,
    /// For a firing event: when its condition was resolved.
    pub resolved_ms: Option<u64>,
}

/// Change pushed on the `notification` event of `GET /api/v1/events`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum NotificationChangeKind {
    /// A new notification.
    #[default]
    Created,
    /// An existing one changed (repeated, escalated, resolved, acknowledged).
    Updated,
    /// Every notification up to `notification.id` was acknowledged (`notification` absent
    /// when there was nothing to acknowledge).
    AckedAll,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct NotificationEvent {
    pub kind: NotificationChangeKind,
    pub notification: Option<Notification>,
    /// Unacknowledged notifications after the change (the bell counter).
    pub unacked: u64,
}

/// `POST /api/v1/notifications/silence`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SilenceRequest {
    pub key: String,
    /// Seconds; `null` = until removed.
    pub duration_s: Option<u64>,
}

/// `GET /api/v1/notifications/silences`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Silence {
    pub id: u64,
    pub key: String,
    pub created_ms: u64,
    pub created_by: String,
    /// `null` = until removed.
    pub until_ms: Option<u64>,
}

/// `POST /api/v1/notifications/ack-all`: answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AckAllResult {
    pub acked: u64,
}

/// Language of a target's messages: a code of the interface's language table
/// (`crates/rynas-ui/assets/i18n/languages.txt`, docs/i18n.md), sent as that string
/// (`"en"`, `"it"`). Messages fall back to English for a language without texts.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct NotifyLanguage {
    code: [u8; NotifyLanguage::MAX],
    len: u8,
}

impl NotifyLanguage {
    /// The longest code (`zh-Hant-TW` is 10).
    pub const MAX: usize = 12;
    /// English: the default and the fallback.
    pub const EN: NotifyLanguage = NotifyLanguage::from_static("en");

    const fn from_static(s: &str) -> NotifyLanguage {
        let b = s.as_bytes();
        let mut code = [0u8; Self::MAX];
        let mut i = 0;
        while i < b.len() {
            code[i] = b[i];
            i += 1;
        }
        NotifyLanguage {
            code,
            len: b.len() as u8,
        }
    }

    /// A language tag of letters, digits and `-` (at most [`Self::MAX`]), else `None`.
    pub fn new(code: &str) -> Option<NotifyLanguage> {
        let ok = !code.is_empty()
            && code.len() <= Self::MAX
            && code.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-');
        ok.then(|| Self::from_static(code))
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.code[..usize::from(self.len)]).unwrap_or("en")
    }
}

impl Default for NotifyLanguage {
    fn default() -> Self {
        Self::EN
    }
}

impl std::fmt::Debug for NotifyLanguage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "NotifyLanguage({:?})", self.as_str())
    }
}

impl std::fmt::Display for NotifyLanguage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for NotifyLanguage {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for NotifyLanguage {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = std::borrow::Cow::<'de, str>::deserialize(d)?;
        NotifyLanguage::new(&s)
            .ok_or_else(|| serde::de::Error::custom(format!("invalid language code: {s:?}")))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SmtpSecurity {
    /// Plain connection upgraded with STARTTLS (port 587).
    #[default]
    Starttls,
    /// TLS from the start (port 465).
    Tls,
    /// No encryption (local relays only).
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WebhookMethod {
    Get,
    #[default]
    Post,
    Put,
}

/// One HTTP header of a webhook; `value` is a template (`{{ secrets.token }}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WebhookHeader {
    pub name: String,
    pub value: String,
}

/// Where notifications go. Secrets (passwords, tokens) are not part of it: they are set
/// with [`TargetRequest::secrets`] and never returned. Secret names per kind: smtp
/// `password`; ntfy `token` (or `password` with `username`); telegram `bot_token`; gotify
/// `token`; webhook: any name, used as `{{ secrets.<name> }}` in the URL, headers and body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TargetConfig {
    Smtp {
        host: String,
        port: u16,
        #[serde(default)]
        security: SmtpSecurity,
        #[serde(default)]
        username: Option<String>,
        from: String,
        to: Vec<String>,
    },
    Ntfy {
        /// e.g. "https://ntfy.sh".
        server: String,
        topic: String,
        #[serde(default)]
        username: Option<String>,
    },
    Telegram {
        chat_id: String,
        /// Bot API base URL; default "https://api.telegram.org".
        #[serde(default)]
        api_url: Option<String>,
    },
    Gotify {
        /// e.g. "https://gotify.example.org".
        server: String,
    },
    Webhook {
        /// Template, e.g. "https://hooks.example.org/{{ secrets.path }}".
        url: String,
        #[serde(default)]
        method: WebhookMethod,
        #[serde(default)]
        headers: Vec<WebhookHeader>,
        /// Body template (minijinja); `null` sends the default JSON document.
        #[serde(default)]
        body: Option<String>,
    },
    /// The notification center of the web interface: every event is listed there anyway;
    /// as a rule target it means "no external delivery".
    Ui {},
    /// A paired mobile device: Web Push (RFC 8291) to its push subscription, which the device
    /// store keeps (`docs/phase2/mobile-devices.md` §4). Created and removed with the
    /// subscription; never made by hand.
    Device { device_id: String },
}

impl TargetConfig {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Smtp { .. } => "smtp",
            Self::Ntfy { .. } => "ntfy",
            Self::Telegram { .. } => "telegram",
            Self::Gotify { .. } => "gotify",
            Self::Webhook { .. } => "webhook",
            Self::Ui {} => "ui",
            Self::Device { .. } => "device",
        }
    }
}

/// Delivery health of a target.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TargetStatus {
    pub last_ok_ms: Option<u64>,
    pub last_error_ms: Option<u64>,
    pub last_error: Option<String>,
    /// Messages waiting in the outbox (grouping, quiet hours, retries).
    pub queued: u64,
}

/// `GET /api/v1/notifications/targets`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NotifyTarget {
    pub id: u64,
    pub name: String,
    pub enabled: bool,
    pub language: NotifyLanguage,
    pub config: TargetConfig,
    /// Names of the secrets that are set (values are write-only).
    pub secrets: Vec<String>,
    pub status: TargetStatus,
}

/// `POST/PUT /api/v1/notifications/targets[/{id}]`. `secrets`: a string sets the secret,
/// `null` removes it, a missing name keeps it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TargetRequest {
    pub name: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub language: NotifyLanguage,
    pub config: TargetConfig,
    #[serde(default)]
    pub secrets: BTreeMap<String, Option<String>>,
}

fn yes() -> bool {
    true
}

/// `POST /api/v1/notifications/targets/{id}/test`: the outcome of a test message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TargetTestResult {
    pub ok: bool,
    /// Why it failed (server answer, connection error); never contains secrets.
    pub error: Option<String>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MatchMode {
    /// Every condition that is set must match.
    #[default]
    All,
    /// At least one condition that is set must match.
    Any,
}

/// A condition on an event field (`fields[field]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FieldMatch {
    pub field: String,
    /// Exact value, or a regular expression when `regex` is true.
    pub value: String,
    #[serde(default)]
    pub regex: bool,
}

/// A weekly quiet window, local time. `end` before `start` crosses midnight
/// ("23:00"–"07:00"). `days` are the days the window *starts* on, 1 = Monday … 7 = Sunday;
/// empty = every day.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct QuietWindow {
    #[serde(default)]
    pub days: Vec<u8>,
    /// "HH:MM".
    pub start: String,
    /// "HH:MM".
    pub end: String,
}

/// `GET /api/v1/notifications/rules`: a matcher. Conditions that are not set (lowest
/// severity, no categories, no source, no fields) do not take part in `mode`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct NotifyRule {
    #[serde(default)]
    pub id: u64,
    pub name: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Events at least this severe.
    #[serde(default)]
    pub min_severity: NotifySeverity,
    /// Empty = any category.
    #[serde(default)]
    pub categories: Vec<NotifyCategory>,
    /// Regular expression on the event source.
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub fields: Vec<FieldMatch>,
    #[serde(default)]
    pub mode: MatchMode,
    /// Negates the result of the conditions.
    #[serde(default)]
    pub invert: bool,
    /// Non-critical events matching during a quiet window are held and sent when it ends.
    #[serde(default)]
    pub quiet_hours: Vec<QuietWindow>,
    pub targets: Vec<u64>,
    /// Events for the same target within this window go out as one message (0 = at once).
    #[serde(default)]
    pub group_window_s: u64,
    /// Reminder interval while a condition stays firing (0 = no reminders).
    #[serde(default)]
    pub repeat_interval_s: u64,
}

/// Answer of synodeb's `notify` forward on `/run/rynas/notify.sock` (`POST /v1/notify`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct NotifyAccepted {
    /// The stored notification; `null` when it was a repeat within the dedup window.
    pub id: Option<u64>,
}

// ------------------------------------------------------------------------- event texts

/// Variants of a text, most specific first: `nev.<code>.title`, `….title_2`, `….title_3`.
/// The first one whose placeholders all have a non-empty field wins, so an optional field
/// gets a shorter variant without it.
const VARIANTS: [&str; 3] = ["", "_2", "_3"];

/// The CLDR plural category (`zero` `one` `two` `few` `many` `other`) of the whole number `n`
/// in the language `lang` (a BCP 47 tag, `pt-BR`), what `Intl.PluralRules` gives in a
/// browser: the server's channel messages pick the form of a counted text with it
/// (docs/i18n.md, "Plural forms"). Languages without plural forms (Chinese, Japanese…) have
/// `other` only; a language without a rule here counts like English (`one` for 1), and the
/// texts fall back to their `other` form for a category they do not have.
pub fn plural_category(lang: &str, n: u64) -> &'static str {
    let primary = lang.split(['-', '_']).next().unwrap_or("").to_ascii_lowercase();
    let (n10, n100) = (n % 10, n % 100);
    let teen = (11..=19).contains(&n100);
    match primary.as_str() {
        "zh" | "ja" | "ko" | "vi" | "th" | "id" | "ms" | "lo" | "my" | "km" | "yue" => "other",
        // 0 and 1 are singular (Portugal's Portuguese only 1)
        "fr" | "hi" | "bn" | "fa" | "gu" | "kn" | "am" | "zu" if n <= 1 => "one",
        "pt" if n <= 1 && !lang.eq_ignore_ascii_case("pt-PT") => "one",
        "ru" | "uk" | "be" | "pl" | "hr" | "sr" | "bs" | "cs" | "sk" | "lt" | "lv" | "ro" | "ar" | "he" => {
            more_forms(primary.as_str(), n, n10, n100, teen)
        }
        _ if n == 1 => "one",
        _ => "other",
    }
}

/// [`plural_category`] of the languages with more than two forms.
fn more_forms(primary: &str, n: u64, n10: u64, n100: u64, teen: bool) -> &'static str {
    let few_end = (2..=4).contains(&n10) && !(12..=14).contains(&n100);
    match primary {
        "ru" | "uk" | "be" if n10 == 1 && n100 != 11 => "one",
        "ru" | "uk" | "be" | "pl" if few_end => "few",
        "ru" | "uk" | "be" => "many",
        "pl" if n == 1 => "one",
        "pl" => "many",
        "hr" | "sr" | "bs" if n10 == 1 && n100 != 11 => "one",
        "hr" | "sr" | "bs" if few_end => "few",
        "cs" | "sk" if n == 1 => "one",
        "cs" | "sk" if (2..=4).contains(&n) => "few",
        "lt" if n10 == 1 && !teen => "one",
        "lt" if n10 >= 2 && !teen => "few",
        "lv" if n10 == 0 || teen => "zero",
        "lv" if n10 == 1 => "one",
        "ro" if n == 1 => "one",
        // CLDR: n = 0, or n != 1 and n % 100 = 1..19 (101 is `few`)
        "ro" if n == 0 || (1..=19).contains(&n100) => "few",
        "ar" if n == 0 => "zero",
        "ar" if n == 1 => "one",
        "ar" if n == 2 => "two",
        "ar" if (3..=10).contains(&n100) => "few",
        "ar" if n100 >= 11 => "many",
        "he" if n == 1 => "one",
        "he" if n == 2 => "two",
        _ => "other",
    }
}

/// `one` when `n` is 1, else `other`: the server's English texts (the fallback of every
/// event text, and what English channels send), "1 update", "2 updates".
pub fn english_plural<'a>(n: u64, one: &'a str, other: &'a str) -> &'a str {
    if n == 1 { one } else { other }
}

/// `[a-z0-9_]`, not empty: a value that can be part of a key.
fn key_word(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// `items` joined with the language's list separator: the text between `{a}` and `{b}` of
/// `nev.list_join` ("{a}, {b}"; "{a}、{b}" in Chinese), ", " without it.
pub fn join_list<S: AsRef<str>>(items: &[S], lookup: &dyn Fn(&str) -> Option<&'static str>) -> String {
    let sep = lookup("nev.list_join")
        .and_then(|t| t.split_once("{a}"))
        .and_then(|(_, rest)| rest.split_once("{b}"))
        .map_or(", ", |(sep, _)| sep);
    items.iter().map(AsRef::as_ref).collect::<Vec<_>>().join(sep)
}

/// md array state flags ([`crate::storage::MdStateFlag`] codes, see
/// [`crate::storage::MdArray::state_codes`]) as text, from `nev.md_state.<code>`, joined as a
/// list ([`join_list`]); a code without a text (mdadm's own word) stays as it is. The web
/// interface's array card and the RAID events read the same words.
pub fn md_state_text<'a>(
    codes: impl IntoIterator<Item = &'a str>,
    lookup: &dyn Fn(&str) -> Option<&'static str>,
) -> String {
    let words: Vec<&str> = codes
        .into_iter()
        .filter(|c| !c.is_empty())
        .map(|c| lookup(&format!("nev.md_state.{c}")).unwrap_or(c))
        .collect();
    join_list(&words, lookup)
}

/// A field that holds a list of codes, as text: `state_codes` (md state flags, comma
/// separated: [`md_state_text`]) and `member_roles` (md members as `device:role` pairs, comma
/// separated: `nev.md_member` with the role from `nev.md_role.<role>`). `None` for any other
/// field.
fn code_list(name: &str, v: &str, lookup: &dyn Fn(&str) -> Option<&'static str>) -> Option<String> {
    match name {
        "state_codes" => Some(md_state_text(v.split(','), lookup)),
        "member_roles" => {
            let tpl = lookup("nev.md_member").unwrap_or("{device} ({role})");
            let members: Vec<String> = v
                .split(',')
                .map(|pair| match pair.rsplit_once(':') {
                    Some((device, role)) => {
                        let role = lookup(&format!("nev.md_role.{role}")).unwrap_or(role);
                        tpl.replace("{role}", role).replace("{device}", device)
                    }
                    None => pair.to_string(),
                })
                .collect();
            Some(join_list(&members, lookup))
        }
        _ => None,
    }
}

/// One placeholder value as shown: `nev.<code>.<field>.<value in lowercase>` when the
/// dictionary has it (closed sets: SMART fail types, mdadm events, UPS reasons…), the task
/// name `task.<value>` for a field `type`, a decimal number with a comma when `comma`,
/// otherwise the value itself.
fn shown_value(
    code: &str,
    name: &str,
    v: &str,
    lookup: &dyn Fn(&str) -> Option<&'static str>,
    comma: bool,
) -> String {
    if let Some(s) = code_list(name, v, lookup) {
        return s;
    }
    // md levels ("raid1", "linear") of the storage events, shared by every RAID event
    if name == "level"
        && code.starts_with("storage.")
        && key_word(v)
        && let Some(s) = lookup(&format!("nev.md_level.{v}"))
    {
        return s.to_string();
    }
    let lower = v.to_ascii_lowercase();
    if key_word(&lower)
        && let Some(s) = lookup(&format!("nev.{code}.{name}.{lower}"))
    {
        return s.to_string();
    }
    if name == "type"
        && let Some(s) = lookup(&format!("task.{v}"))
    {
        return s.to_string();
    }
    // a number, or a size the server wrote with `units::human_bytes` ("1.50 GiB")
    let number = match v.split_once(' ') {
        Some((n, unit)) if crate::units::is_size_unit(unit) => n,
        _ => v,
    };
    let decimal = number.split_once('.').is_some_and(|(i, d)| {
        let i = i.strip_prefix('-').unwrap_or(i);
        !i.is_empty() && !d.is_empty() && i.bytes().chain(d.bytes()).all(|b| b.is_ascii_digit())
    });
    if comma && decimal {
        v.replace('.', ",")
    } else {
        v.to_string()
    }
}

/// `tpl` with every `{field}` replaced; `None` when a field is missing or empty.
fn fill(
    tpl: &str,
    code: &str,
    fields: &BTreeMap<String, String>,
    lookup: &dyn Fn(&str) -> Option<&'static str>,
    comma: bool,
) -> Option<String> {
    let mut out = String::with_capacity(tpl.len() + 32);
    let mut rest = tpl;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let close = after.find('}')?;
        let name = &after[..close];
        let v = fields.get(name).filter(|v| !v.trim().is_empty())?;
        out.push_str(&shown_value(code, name, v, lookup, comma));
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    Some(out)
}

/// The plural form of a counted text `key`: `<key>.<field>.<category>` for the first field
/// (by name) that holds a whole number and has forms, `category` being what `plural` gives
/// for that number in the reader's language, else the field's `<key>.<field>.other`. A text
/// names the field that counts so that it reads right at 1 ("1 update available") in every
/// language; one count per text.
fn counted(
    key: &str,
    fields: &BTreeMap<String, String>,
    lookup: &dyn Fn(&str) -> Option<&'static str>,
    plural: &dyn Fn(u64) -> &'static str,
) -> Option<&'static str> {
    fields.iter().find_map(|(name, v)| {
        let n: u64 = v.trim().parse().ok()?;
        let base = format!("{key}.{name}");
        lookup(&format!("{base}.{}", plural(n))).or_else(|| lookup(&format!("{base}.other")))
    })
}

/// The translated `part` (`"title"` or `"body"`) of an event: the first variant of
/// `nev.<code>.<part>` that `lookup` knows (its plural form for a count: [`counted`], with
/// `plural` the language's [`plural_category`]; else the key itself) and whose placeholders all
/// have a non-empty field. `None` when there is no code, no key or a field is missing: the
/// caller shows the English `title`/`body` of the event. Shared by the web interface and the
/// channel templates, so both read the dictionary the same way.
pub fn event_text(
    code: &str,
    part: &str,
    fields: &BTreeMap<String, String>,
    lookup: &dyn Fn(&str) -> Option<&'static str>,
    plural: &dyn Fn(u64) -> &'static str,
    comma: bool,
) -> Option<String> {
    if code.is_empty() {
        return None;
    }
    VARIANTS.iter().find_map(|v| {
        let key = format!("nev.{code}.{part}{v}");
        // the forms first: the dictionary the NAS serves also has the plain key of a counted
        // text (its `other` form) for clients that know no plural forms
        counted(&key, fields, lookup, plural)
            .or_else(|| lookup(&key))
            .and_then(|tpl| fill(tpl, code, fields, lookup, comma))
    })
}

fn run_result(
    result: &str,
    exit_code: Option<&str>,
    signal: Option<&str>,
    lookup: &dyn Fn(&str) -> Option<&'static str>,
) -> String {
    let label = match result {
        "success" => lookup("sch.run.ok").map(str::to_owned),
        "timeout" => lookup("sch.run.timeout").map(str::to_owned),
        "signal" | "core-dump" => signal
            .filter(|s| !s.is_empty())
            .and_then(|s| lookup("sch.run.signal").map(|tpl| tpl.replace("{sig}", s))),
        "exit-code" => exit_code
            .filter(|s| s.parse::<i32>().is_ok())
            .and_then(|s| lookup("sch.run.exit").map(|tpl| tpl.replace("{code}", s))),
        _ => None,
    };
    label
        .or_else(|| (result != "success").then(|| lookup("sch.run.failed")).flatten().map(str::to_owned))
        .unwrap_or_else(|| result.to_owned())
}

/// Render an event for the web interface or a delivery channel, including the human-readable
/// scheduler result. Raw log bodies and the original event fields remain available to callers.
pub fn notification_text(
    n: &Notification,
    part: &str,
    lookup: &dyn Fn(&str) -> Option<&'static str>,
    plural: &dyn Fn(u64) -> &'static str,
    comma: bool,
) -> Option<String> {
    if part == "body" && n.body_format == BodyFormat::Log {
        return None;
    }
    let run_body = part == "body" && n.code.rsplit_once('_').is_some_and(|(family, outcome)| {
        matches!(family, "backup.job" | "snapshot.job" | "sched.task")
            && matches!(outcome, "failed" | "ok" | "finished")
    });
    let result = n.fields.get("result").filter(|s| run_body && !s.is_empty());
    let Some(result) = result else {
        return event_text(&n.code, part, &n.fields, lookup, plural, comma);
    };
    let field = |k: &str| n.fields.get(k).map(String::as_str);
    let formatted = run_result(result, field("exit_code"), field("signal"), lookup);
    let mut fields = n.fields.clone();
    fields.insert("result".into(), formatted);
    event_text(&n.code, part, &fields, lookup, plural, comma)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dict(k: &str) -> Option<&'static str> {
        Some(match k {
            "nev.x.y.title" => "RAID {array}: {event} ({device})",
            "nev.x.y.title_2" => "RAID {array}: {event}",
            "nev.x.y.event.fail" => "device failed",
            "nev.x.y.body" => "{pct}% of {total}",
            "nev.t.f.title" => "Failed: {type}",
            "task.smart.test" => "SMART test",
            _ => return None,
        })
    }

    fn fields(kv: &[(&str, &str)]) -> BTreeMap<String, String> {
        kv.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn en(n: u64) -> &'static str {
        plural_category("en", n)
    }

    /// A counted text picks the form of its count's plural category in the reader's
    /// language, falls back to its `other` form, and keeps its variants.
    #[test]
    fn plural_forms_of_counted_texts() {
        let dict = |k: &str| -> Option<&'static str> {
            Some(match k {
                "nev.u.a.title.updates.one" => "{updates} update available, {security} for security",
                "nev.u.a.title.updates.other" => "{updates} updates available, {security} for security",
                "nev.u.a.title_2.updates.one" => "{updates} update available",
                "nev.u.a.title_2.updates.other" => "{updates} updates available",
                _ => return None,
            })
        };
        let title = |kv: &[(&str, &str)], plural: &dyn Fn(u64) -> &'static str| {
            event_text("u.a", "title", &fields(kv), &dict, plural, false)
        };
        assert_eq!(title(&[("updates", "1")], &en).as_deref(), Some("1 update available"));
        assert_eq!(title(&[("updates", "2")], &en).as_deref(), Some("2 updates available"));
        assert_eq!(title(&[("updates", "0")], &en).as_deref(), Some("0 updates available"));
        assert_eq!(
            title(&[("updates", "1"), ("security", "1")], &en).as_deref(),
            Some("1 update available, 1 for security")
        );
        // a category the text has no form for: its `other` form
        assert_eq!(title(&[("updates", "3")], &|_| "few").as_deref(), Some("3 updates available"));
        // no count, or not a whole number: the server's English text
        assert_eq!(title(&[("updates", "")], &en), None);
        assert_eq!(title(&[("updates", "1.5")], &en), None);
        assert_eq!(title(&[("packages", "1")], &en), None);
        // the plain key the NAS also serves to clients without plural forms: the forms win
        let served = |k: &str| match k {
            "nev.u.a.title_2" => Some("{updates} updates available (plain)"),
            k => dict(k),
        };
        let one = event_text("u.a", "title", &fields(&[("updates", "1")]), &served, &en, false);
        assert_eq!(one.as_deref(), Some("1 update available"));
        // a language with four forms, one with none
        let ru = |k: &str| -> Option<&'static str> {
            Some(match k {
                "nev.u.a.title_2.updates.one" => "{updates} обновление",
                "nev.u.a.title_2.updates.few" => "{updates} обновления",
                "nev.u.a.title_2.updates.many" => "{updates} обновлений",
                "nev.u.a.title_2.updates.other" => "{updates} обновления",
                _ => return None,
            })
        };
        let ru_title = |n: &str| event_text("u.a", "title", &fields(&[("updates", n)]), &ru, &|n| plural_category("ru", n), false);
        assert_eq!(ru_title("21").as_deref(), Some("21 обновление"));
        assert_eq!(ru_title("3").as_deref(), Some("3 обновления"));
        assert_eq!(ru_title("11").as_deref(), Some("11 обновлений"));
        let zh = |k: &str| -> Option<&'static str> { (k == "nev.u.a.title_2.updates.other").then_some("有 {updates} 项可用更新") };
        let zh_title = |n: &str| event_text("u.a", "title", &fields(&[("updates", n)]), &zh, &|n| plural_category("zh-CN", n), false);
        assert_eq!(zh_title("1").as_deref(), Some("有 1 项可用更新"));
        assert_eq!(zh_title("7").as_deref(), Some("有 7 项可用更新"));
    }

    /// The CLDR categories of whole numbers, as `Intl.PluralRules` gives them.
    #[test]
    fn plural_categories() {
        let cats = |lang: &str, ns: &[u64]| ns.iter().map(|n| plural_category(lang, *n)).collect::<Vec<_>>();
        assert_eq!(cats("en", &[0, 1, 2, 21]), ["other", "one", "other", "other"]);
        assert_eq!(cats("it-IT", &[0, 1, 2]), ["other", "one", "other"]);
        assert_eq!(cats("zh-CN", &[0, 1, 2]), ["other", "other", "other"]);
        assert_eq!(cats("fr", &[0, 1, 2]), ["one", "one", "other"]);
        assert_eq!(cats("pt-BR", &[0, 1, 2]), ["one", "one", "other"]);
        assert_eq!(cats("pt-PT", &[0, 1, 2]), ["other", "one", "other"]);
        assert_eq!(
            cats("ru", &[0, 1, 2, 4, 5, 11, 12, 14, 21, 22, 25, 101, 111]),
            ["many", "one", "few", "few", "many", "many", "many", "many", "one", "few", "many", "one", "many"]
        );
        assert_eq!(cats("pl", &[0, 1, 2, 5, 12, 21, 22]), ["many", "one", "few", "many", "many", "many", "few"]);
        assert_eq!(cats("cs", &[0, 1, 2, 4, 5]), ["other", "one", "few", "few", "other"]);
        assert_eq!(cats("hr", &[1, 2, 5, 11, 21]), ["one", "few", "other", "other", "one"]);
        assert_eq!(cats("lt", &[1, 2, 10, 11, 21]), ["one", "few", "other", "other", "one"]);
        assert_eq!(cats("lv", &[0, 1, 2, 11, 21]), ["zero", "one", "other", "zero", "one"]);
        assert_eq!(cats("ro", &[0, 1, 2, 19, 20, 100, 101, 119, 120]), ["few", "one", "few", "few", "other", "other", "few", "few", "other"]);
        assert_eq!(cats("ar", &[0, 1, 2, 3, 11, 100]), ["zero", "one", "two", "few", "many", "other"]);
        assert_eq!(cats("he", &[1, 2, 3]), ["one", "two", "other"]);
        assert_eq!(english_plural(1, "update", "updates"), "update");
        assert_eq!(english_plural(0, "update", "updates"), "updates");
    }

    #[test]
    fn variants_values_and_fallback() {
        let f = fields(&[("array", "md2"), ("event", "Fail"), ("device", "sda3")]);
        assert_eq!(
            event_text("x.y", "title", &f, &dict, &en, false).as_deref(),
            Some("RAID md2: device failed (sda3)")
        );
        // empty device: the shorter variant; unknown value: as sent
        let f = fields(&[("array", "md2"), ("event", "Rebuild20"), ("device", "")]);
        assert_eq!(
            event_text("x.y", "title", &f, &dict, &en, false).as_deref(),
            Some("RAID md2: Rebuild20")
        );
        // a field every variant needs is missing: the caller falls back
        assert_eq!(
            event_text("x.y", "title", &fields(&[("event", "Fail")]), &dict, &en, false),
            None
        );
        // no code, unknown code, no body key
        assert_eq!(event_text("", "title", &f, &dict, &en, false), None);
        assert_eq!(event_text("x.z", "title", &f, &dict, &en, false), None);
        assert_eq!(event_text("t.f", "body", &f, &dict, &en, false), None);
        // decimals with the language's separator, only for numbers
        let f = fields(&[("pct", "85.3"), ("total", "192.0.2.1")]);
        assert_eq!(
            event_text("x.y", "body", &f, &dict, &en, true).as_deref(),
            Some("85,3% of 192.0.2.1")
        );
        assert_eq!(
            event_text("x.y", "body", &f, &dict, &en, false).as_deref(),
            Some("85.3% of 192.0.2.1")
        );
        // sizes written by units::human_bytes, not other words after a number
        let f = fields(&[("pct", "1.50"), ("total", "4.66 GiB")]);
        assert_eq!(
            event_text("x.y", "body", &f, &dict, &en, true).as_deref(),
            Some("1,50% of 4,66 GiB")
        );
        let f = fields(&[("pct", "1"), ("total", "2.5 apples")]);
        assert_eq!(
            event_text("x.y", "body", &f, &dict, &en, true).as_deref(),
            Some("1% of 2.5 apples")
        );
        // task types through their names
        assert_eq!(
            event_text(
                "t.f",
                "title",
                &fields(&[("type", "smart.test")]),
                &dict,
                &en,
                false
            )
            .as_deref(),
            Some("Failed: SMART test")
        );
        assert_eq!(
            event_text("t.f", "title", &fields(&[("type", "x.y")]), &dict, &en, false).as_deref(),
            Some("Failed: x.y")
        );
    }

    /// The run result comes from the fields; a notification without a code is never read
    /// from its English text (notify.db gives the old ones their code once).
    #[test]
    fn run_results_from_fields_only() {
        let dict = |k: &str| -> Option<&'static str> {
            Some(match k {
                "nev.backup.job_failed.body" => "Result: {result}.",
                "sch.run.exit" => "exit code {code}",
                _ => return None,
            })
        };
        let mut n = Notification {
            code: "backup.job_failed".into(),
            fields: fields(&[("name", "cs"), ("result", "exit-code"), ("exit_code", "1")]),
            body: "Result: exit-code (exit code 1). See the task history for the output.".into(),
            ..Default::default()
        };
        assert_eq!(notification_text(&n, "body", &dict, &en, false).as_deref(), Some("Result: exit code 1."));
        n.code.clear();
        n.fields.clear();
        n.source = "backup".into();
        n.key = "backup:job:cs".into();
        assert_eq!(notification_text(&n, "body", &dict, &en, false), None);
    }

    /// RAID events: the state and the members from their codes, never from mdadm's words; an
    /// event without the codes (stored by an older version) has no translated body.
    #[test]
    fn raid_state_and_members_from_codes() {
        let zh = |k: &str| -> Option<&'static str> {
            Some(match k {
                "nev.r.d.body" => "{array}：状态「{state_codes}」。成员：{member_roles}。",
                "nev.r.d.body_2" => "{array}：状态「{state_codes}」。",
                "nev.md_state.clean" => "无待处理的写入",
                "nev.md_state.degraded" => "降级",
                "nev.md_role.faulty" => "故障",
                "nev.md_member" => "{device}（{role}）",
                _ => return None,
            })
        };
        let f = fields(&[
            ("array", "md2"),
            ("state", "clean, degraded"),
            ("state_codes", "clean,degraded,recovering"),
            ("members", "sdb3 (faulty), dm-2 (rebuilding)"),
            ("member_roles", "sdb3:faulty,dm-2:rebuilding"),
        ]);
        assert_eq!(
            event_text("r.d", "body", &f, &zh, &en, false).as_deref(),
            // a code without a text stays as it is, a role without one too
            Some("md2：状态「无待处理的写入, 降级, recovering」。成员：sdb3（故障）, dm-2（rebuilding）。")
        );
        let f = fields(&[("array", "md2"), ("state_codes", "degraded")]);
        assert_eq!(event_text("r.d", "body", &f, &zh, &en, false).as_deref(), Some("md2：状态「降级」。"));
        // the md level by its code in the storage events; unknown levels, other events: as sent
        let lvl = |k: &str| -> Option<&'static str> {
            Some(match k {
                "nev.storage.x.title" => "{array}（{level}）",
                "nev.other.x.title" => "{level}",
                "nev.md_level.raid1" => "RAID 1",
                "nev.md_level.linear" => "线性",
                _ => return None,
            })
        };
        let title = |code: &str, level: &str| event_text(code, "title", &fields(&[("array", "md2"), ("level", level)]), &lvl, &en, false);
        assert_eq!(title("storage.x", "raid1").as_deref(), Some("md2（RAID 1）"));
        assert_eq!(title("storage.x", "linear").as_deref(), Some("md2（线性）"));
        assert_eq!(title("storage.x", "raid9").as_deref(), Some("md2（raid9）"));
        assert_eq!(title("other.x", "raid1").as_deref(), Some("raid1"));
        // stored before the codes: no text, the caller shows the English body
        let f = fields(&[("array", "md2"), ("state", "clean, degraded"), ("members", "sdb3 (faulty)")]);
        assert_eq!(event_text("r.d", "body", &f, &zh, &en, false), None);
        assert_eq!(md_state_text(["clean", "degraded"], &zh), "无待处理的写入, 降级");
        // the language's list separator; mdadm's own word for one without a code
        let zh_join = |k: &str| -> Option<&'static str> {
            match k {
                "nev.list_join" => Some("{a}、{b}"),
                k => zh(k),
            }
        };
        assert_eq!(md_state_text(["clean", "degraded", "frozen"], &zh_join), "无待处理的写入、降级、frozen");
        let f = fields(&[("array", "md2"), ("state_codes", "degraded"), ("member_roles", "sdb3:faulty,sdc3:faulty")]);
        assert_eq!(
            event_text("r.d", "body", &f, &zh_join, &en, false).as_deref(),
            Some("md2：状态「降级」。成员：sdb3（故障）、sdc3（故障）。")
        );
        assert_eq!(join_list(&["a", "b"], &|_| None), "a, b");
        assert_eq!(join_list(&["a", "b"], &|_| Some("broken")), "a, b");
    }

    /// A target's language is any code of the table, sent as the plain string; the stored
    /// "en"/"it" stay valid, a malformed code is refused.
    #[test]
    fn language_codes() {
        assert_eq!(NotifyLanguage::default(), NotifyLanguage::EN);
        assert_eq!(serde_json::to_string(&NotifyLanguage::EN).unwrap(), "\"en\"");
        let it: NotifyLanguage = serde_json::from_str("\"it\"").unwrap();
        assert_eq!(it.as_str(), "it");
        let pt: NotifyLanguage = serde_json::from_str("\"pt-BR\"").unwrap();
        assert_eq!(pt.to_string(), "pt-BR");
        for bad in ["\"\"", "\"e n\"", "\"toolong-language-code\"", "\"it\\n\""] {
            assert!(serde_json::from_str::<NotifyLanguage>(bad).is_err(), "{bad}");
        }
    }
}
