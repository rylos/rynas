# Surveillance V5 ("Events, alerts, integrations"): work packages

Date: 2026-12-15. Milestone V5 of `02-roadmap.md`; design in `01-architecture.md` §11 (rynasd's
duties: notify relay, push routing), §12 (notifications, push, anti-flood, snooze, history), §13
(MQTT, Home Assistant, webhooks), §14 (rights); decisions D-SV-NOTIFY, D-SV-MQTT, D-SV-PUSH,
D-SV-DIR, D-SV-IDLE, D-SV-PERM. Goal set by the maintainer: the alerts he has today on his
current NAS — **motion on the phone with a snapshot and the camera's name, quickly, without
floods** — plus his Home Assistant integration; "perfect, simple and functional".

## Rules for every package

- **Own files only** (below); "may append" = new items at the end of a file or a marked block,
  never changing or reordering existing ones. The contracts are frozen: a change goes through
  the integrator and stays additive.
- Code edits with serena (`replace_symbol_body` drops `#[…]` attributes, doc comments and
  `#[component]`: re-add them). New files may be created with any tool.
- Builds, tests, clippy only through `rbuild` (foreground, long timeouts), never cargo/trunk
  locally; trunk: `rbuild --pull crates/rynas-surveillance-ui/dist bash -c 'cd
  crates/rynas-surveillance-ui && trunk build --release'`. A build failing in files you do not
  own → wait a minute and retry. "No space left" on the build box: stop building and say so.
- **Idle = no work** (D-SV-IDLE): nothing runs while no camera event happens. No timer that
  writes; the index is written only when an alert fires, when a user acts, or when a snooze or
  rule changes. Snapshots of alerts go to the state folder (system volume), never to the
  recordings volume. MQTT keepalive is network only.
- Rights (D-SV-PERM, `camera::rights`): an alert, its snapshot and its history entry reach only
  users with the `alerts` right on the camera (administrators have all). A camera without any
  right answers 404. A push must never show a camera to a user without the right.
- Never a password or token in a log, a message or an answer (webhook tokens: only once, at
  creation; only their SHA-256 is kept). No commercial product names, home addresses or camera
  nicknames in code, docs, UI or tests. Port 18620 holds the maintainer's real cameras: never
  use, stop or read it. Never send real notifications: tests use `MemoryNotifier`, a loopback
  fake push service or a local capture server.
- Never `pkill -f`/`pgrep -f` (kill by PID). Watch RAM (`free -m`), one chromium at a time.

## Frozen contracts (integrator's)

- `crates/rynas-api-types/src/surveillance.rs`, block "events, alerts, integrations (V5)":
  `AlertSchedule` (+ `contains`), `AlertAudience`, `AlertRuleInput`, `AlertRule`,
  `AlertRuleList`, `ALERT_*` limits, `SnoozePreset` (+ `seconds`), `SnoozeInput`, `Snooze`,
  `SnoozeList`, `SNOOZE_MAX_MS`, `AlertState`, `AlertRecord`, `AlertHistory`, `CountBucket`,
  `CountRow`, `EventCounts`, `MqttSettings`, `MqttState`, `MqttStatus`, `MqttSecretInput`,
  `MqttSecretState`, `Webhook`, `WebhookInput`, `WebhookCreated`, `WebhookList`,
  `WebhookCall`, `WEBHOOK_TOKEN_LEN`, `SurveillancePush`; in `internal`: `INTERNAL_FEED`,
  `INTERNAL_MQTT_SECRET`, `FeedMsg`, `AlertNotice`, `MqttSecretDelivery`.
- `rynas_api_types::notify::NotifyCategory::Surveillance` (opt-in like `files`),
  `rynas_api_types::devices::PushPayload::surveillance`.
- Index migration 8 (`db.rs`): `alert_rule(id, body JSON of AlertRuleInput, created_ms,
  is_default)`, `alert(…)` (history), `snooze(…)` (unique per user, camera, scope), `webhook(…)`
  (`token_sha256`); MQTT settings in `meta` key `mqtt` (JSON `MqttSettings`); the default rule's
  mark in `meta` key `alerts.default_made`.
- Module roots with the frozen signatures (stubs to fill): `src/alerts/mod.rs` (`Alerts`:
  `set_dir`, `attach`, `on_event`, `subscribe` → `Signal::{Motion, Alert}`, `snapshot`,
  `shutdown`; `ensure_default_rule(&Connection)`; `routes()`, `internal_routes()`),
  `src/mqtt/mod.rs` (`Mqtt`: `attach`, `shutdown`; `routes()`, `internal_routes()`),
  `src/hooks.rs` (`routes()`).
- Wiring (integrator, done): `Ctx::alerts`, `Ctx::mqtt`; `Pipeline::set_alerts` and every camera
  event (not video loss) passed to `Alerts::on_event` from `Pipeline::event` (the supervisor
  calls it for disabled cameras' walk tests too: the alerts skip disabled cameras); `main.rs`
  (`set_dir(<state>/alerts)`, `set_alerts` before `camera::init`, `attach` after it, then
  `Mqtt::attach`); `server::serve` calls `Alerts::shutdown` and `Mqtt::shutdown` on the way out;
  `api::routes` merges the routes (internal ones under `root_only`); `POST cameras` calls
  `ensure_default_rule` in the insert's transaction.

## The path of an alert

```
camera event ─▶ Pipeline::event ─▶ Alerts::on_event (sync: rules under one lock)
                                      │ fires (count in window, outside cooldown)
                                      ▼
                     history row (pending) ─▶ snapshot (camera, ≤ 1.5 s; else prebuffer key frame)
                                      ▼
                     feed (NDJSON, internal/feed) ◀── rynasd reads it while the unit is active
                                      ▼
rynasd: Engine::ingest(NewEvent{category surveillance, code surveillance.motion, key
        surveillance:alert:<id>, quiet = !notify}) → other targets through rules naming the
        category (never device targets) + Engine::push_direct_to(recipients, PushPayload with
        surveillance{camera, alert_id, snapshot path, link}) → the app fetches the snapshot with
        its bearer (`alerts/<id>/snapshot.jpg`, rights checked again)
```

- **Recipients** = the rule's audience (administrators, everyone with the right, users, groups)
  ∩ users with the `alerts` right on the camera, minus users who snoozed that camera (or all).
  When every audience member snoozed, or a snooze for everyone is in force: state `snoozed`,
  nothing leaves (no push, no other target). No recipient and `notify` off: `no_recipients`.
- **Anti-flood**: per (rule, camera) a window of qualifying event times and the last firing;
  within `cooldown_s` events only add to the last alert's `suppressed` (in RAM; written with the
  next write of that row, or when the cooldown ends at the next event). 20 events in 10 s with
  the default rule → one push.
- **Feed**: one reader; `Hello`, then pending alerts up to 10 min old (older: `expired`), then
  live ones. An alert is `sent` once written to the feed. "Send again" (`resend: true`) by an
  administrator goes to the stored recipients and targets; by anyone else with the right, to
  their own devices only, `notify` off.
- **Default rule** (with the first camera, once): "Motion on any camera", kinds any, cameras
  all, count 1, cooldown 60 s, audience administrators, push on, notify off.

## Routes

Plugin, below `/api/v1/plugins/surveillance/` (rynas-web adds `x-rynas-user`):

| Method | Path | Answer | Who | Package |
|---|---|---|---|---|
| GET/POST | `alerts/rules` | `AlertRuleList` / `AlertRuleInput` → `AlertRule` | administrators | A |
| PUT/DELETE | `alerts/rules/{id}` | `AlertRuleInput` → `AlertRule` / 204 | administrators | A |
| GET/POST | `alerts/snoozes` | `SnoozeList` / `SnoozeInput` → `Snooze` | any user with `alerts` on the camera (`everyone`: administrators) | A |
| DELETE | `alerts/snoozes/{id}` | 204 | its user; administrators for `everyone` | A |
| GET | `alerts/history?before&limit&camera` | `AlertHistory` | `alerts` right per camera | A |
| POST | `alerts/history/{id}/resend` | `AlertRecord` | administrators (audience), `alerts` right (self only) | A |
| GET | `alerts/{id}/snapshot.jpg` | JPEG, `private, max-age=86400, immutable` | `alerts`, `live` or `playback` on the camera | A |
| GET | `events/counts?from&to&bucket` + `ClipFilter` | `EventCounts` | `playback` per camera | A |
| GET (stream) | `internal/feed` | NDJSON `FeedMsg` | root | A |
| GET/PUT | `mqtt` | `MqttStatus` / `MqttSettings` → `MqttStatus` | administrators | M |
| POST | `internal/mqtt-secret` | `MqttSecretDelivery` → 204 | root | M |
| GET/POST | `webhooks` | `WebhookList` / `WebhookInput` → `WebhookCreated` | administrators | M |
| DELETE | `webhooks/{id}` | 204 | administrators | M |
| POST | `public/hooks/{token}` | optional `WebhookCall` → 202 | anyone with the token (rate limited: 10/s per hook) | M |

rynasd, below `/api/v1/surveillance/` (integrator): `GET`/`PUT`/`DELETE mqtt/secret`
(`MqttSecretInput` → `MqttSecretState`, administrators; sealed in `<state>/surveillance/mqtt.json`,
delivered on change and at every plugin start). rynas-web: those three forwarded; the public
`POST /api/v1/public/surveillance/hooks/{token}` forwarded without a session (body ≤ 4 KiB).

## Packages

### A — alerts (plugin)

Owns `crates/rynas-surveillance/src/alerts/**`. Implements the stubs: rule CRUD and checks
(limits, names 1–80 chars, cameras that exist), the evaluator (pure, unit-tested: kinds, cameras,
schedule in the NAS zone, N in T, cooldown, suppressed counts, concurrent cameras), recipients
from `ctx.access` + `camera::rights` + snoozes, snoozes with presets ("rest of the day" = next
local midnight), history (newest first, cursor, per-user filtering by right, pruned at insert:
30 days or 2000 rows, snapshot files with them), snapshot (camera snapshot through the probe
driver like `api::cameras::snapshot`, else the recorded stream's newest prebuffer key frame through
`playback::thumbs::jpeg`, single flight, 5 s cache), the feed (one reader, hello, pending, live;
ends on `shutdown`; not counted as activity beyond its head), resend, `ensure_default_rule`,
`events/counts` (from `event`/`event_review`/`alert`, NAS-zone buckets, DST-safe), `Signal`
broadcast for MQTT. Tests: flood of 20 → 1 alert, snooze 20 min silences one camera only, N in T,
schedule across midnight, rights filtering of history and snapshot, feed order and expiry,
default rule made once.

### M — MQTT, Home Assistant, webhooks (plugin)

Owns `crates/rynas-surveillance/src/mqtt/**`, `src/hooks.rs`, may append dependencies to
`crates/rynas-surveillance/Cargo.toml` (`rumqttc`, Apache-2.0, `default-features = false` +
rustls or native-tls as fits the tree). MQTT client to an existing broker (`MqttSettings` in
`meta`), password from `internal/mqtt-secret` (RAM only, zeroized), reconnect with back-off
(1 s → 60 s), LWT `<base>/status` = `offline`, `online` when connected. Home Assistant discovery
(retained, `<prefix>/<component>/rynas_<nas>_<cam>/<object>/config`, one device per camera):
`binary_sensor` motion (ON at an active event, OFF at its end or after the camera's quiet timeout
without pulses), `camera` (image bytes on `<base>/<cam>/snapshot`, retained, from
`Alerts::snapshot` at each motion start, at most every 10 s per camera, and at each alert),
`select` record mode (`events`/`continuous`/`off`, state retained; a command changes the
camera's override through the same path as `PUT cameras/{id}` and syncs the pipeline), `sensor`
last event (ISO time, kind as attribute); discovery removed (empty retained config) for a deleted
camera. `<base>/<cam>/event` JSON per motion start/end; `<base>/<cam>/trigger` (payload `ON`/`OFF`
or empty) → a manual event through the pipeline. Nothing published while no camera event
happens (keepalive only). Webhooks: CRUD, token = 32 URL-safe random chars, SHA-256 kept,
constant-time compare, 10 calls/s per hook, the event through `ctx.pipeline.event(camera,
EventDriver::HttpPush, …)`. Tests: an embedded test broker (a small MQTT 3.1.1 broker in the
tests, or rumqttd as a dev-dependency) checks discovery, state, command; webhook auth and
rate limit. Bench check against a mosquitto container on pc-work (`docker run --rm
eclipse-mosquitto` on a free port, removed after).

### U — interface (plugin UI)

Owns `crates/rynas-surveillance-ui/**`. A rail section **Alerts** (`/surveillance/alerts`): the
history (snapshot thumbnail, camera, kind, time, rule, state, "N more", "Open" → the timeline at
`start_ms`, "Send again"), the user's snoozes (cancel), rules (administrators: list, add/edit
dialog with kinds, cameras, schedule days and hours, "N events in T", cooldown, audience,
push/other targets; enable switch). A **Snooze** menu (20 min, 1/2/4/8 h, rest of the day; for
everyone: administrators) on each camera tile of Live, the camera page and the history items.
Per-day/week counts (bars, 14 days / 12 weeks) above the Events list. Settings: **MQTT /
Home Assistant** (form, status, password through rynasd's `mqtt/secret`, set/unset shown, never
read back) and **Webhooks** (list, add → token and URL shown once with copy, delete). Every text
in en/it/ru/zh-CN. No horizontal scroll at 1440 and 390 px; headless chromium with real clicks.

### I — integrator

api-types, migration 8, wiring above; rynas-notify (category `surveillance` opt-in: rules naming
it reach e-mail/ntfy/…, device targets never through rules; `push_direct_to` with the
surveillance payload), rynasd (`surveillance_plugin/feed.rs`: the feed reader while the unit is
active (bench: while the socket exists), each `AlertNotice` → notification + push; the MQTT
password vault and routes; delivery at plugin start), rynas-web (forwarded routes, public hook
route), rynas-ui (category label, `nev.surveillance.motion.*` texts, `notify.category.surveillance`
in 4 languages), `docs/phase1/plan.md` event code, roadmap status, bench.

## Deferred (decided at the start of V5)

- **Camera push (D-SV-PUSH)**: needs an inbound listener, a firewall row and a configuration
  written on the camera (D-SV-CAMWRITE); the home cameras are covered by the vendor stream and
  polling. Kept for a later milestone, off by default as decided.
- **Zones of interest**: reading ISAPI/ONVIF analytics regions and filtering by them: after the
  real ISAPI camera's region answers are captured as fixtures (none on the bench).
- Snapshot attached to e-mail/ntfy messages (they may reach people without rights: only the
  name and link go there).
