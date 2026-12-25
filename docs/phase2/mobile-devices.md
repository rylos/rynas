# Mobile devices: pairing, device tokens, push (M1)

Status: M1a (pairing, tokens, management, UI) and M1b (push) implemented 2026-11-24. The protocol comes from the Android app's project
(`rynas-apk/docs/pairing-protocol.md` v1, background in its `research-security-architecture.md`
§1-3); this document records how rynas implements it and where it differs.

## 1. What and why

A phone pairs with the NAS by scanning a QR code shown to a signed-in user, who approves the
claim after comparing a 6-digit code shown on both screens. The phone keeps a non-exportable
P-256 key; its refresh token is useless without that key. Devices are listed, renamed and
revoked in rynas; revocation is immediate. Requests from the phone carry
`Authorization: Bearer <access token>`: no cookie, no CSRF. Notifications reach the phone only
by push (Web Push to its UnifiedPush endpoint, e.g. an ntfy server), never by polling.

## 2. Differences from the app's proposal (the app adapts)

| Topic | Proposal | rynas |
|---|---|---|
| Times in responses | RFC 3339 strings | Unix milliseconds in `*_ms` fields, like every rynas API (`expires_ms`, `claimed_ms`, `created_ms`, `last_seen_ms`); `ts` in signed messages stays Unix seconds |
| Error codes | names in the text | constants in `rynas_api_types::error_codes`: `pairing_invalid`, `pairing_rejected`, `pairing_expired`, `reauth_required`, `not_for_devices`, `device_revoked`, `refresh_invalid`, `clock_skew`, `devices_system_accounts_only`, `rate_limited` (existing) |
| Who may pair | every user | the system (PAM) accounts that may sign in to the web interface today (administrators); other users when the login opens to them. A user of the web-only realm (`--users-file`) opens and approves no pairing (403 `devices_system_accounts_only`): rynasd checks the PAM account of the device's owner at every refresh |
| TLS pins (`p`, `tls_pins`) | leaf key hashes | the SPKI hash of rynas's local CA first, then the leaf's (current and staged); the app accepts a pin anywhere in the chain, so leaf renewals change nothing. Omitted for URLs with a publicly trusted certificate |
| Storage | JSON under `/var/lib/rynas/devices/` | `<state>/devices/devices.json`, 0600, written atomically: metadata, public key, SHA-256 of the refresh token (current and previous, for the grace window), push subscription. Access tokens in memory only |
| Admin routes from a device | open question | a device acts as its user, with that user's role, and **no excluded route in v1** (restart and shutdown included; system updates too) except the secrets of encryption: an encrypted folder's recovery key, an encrypted volume's one-time recovery key (`POST /storage/volumes/{name}/reveal-recovery-key`: a device taking it would also leave the web interface without it), its LUKS header backup (`GET /storage/volumes/{name}/luks-header`), a backup job's recovery kit and new repository keys (`POST /backup/restic/jobs/{name}/recovery-kit`, `…/keys`, `…/keys/rotate`), a PC group's recovery kit (`POST /pcbackup/groups/{group}/recovery-kit`) and the settings export (`POST /backup/config/export`) are shown only in the web interface (they need a recent sign-in, and a device's refresh would always count as one). The `not_for_devices` mechanism — one constant (`rynas_api_types::devices::NOT_FOR_DEVICES`), the check in `require_session`, the 403 code — also serves per-device scopes later. Risk: a stolen unlocked phone acts as its user. Mitigations: revoke from the web interface (immediate), 15-minute access tokens, refresh bound to the device key (non-exportable), reuse detection revokes the device, every write of a device in the audit log with its id and name, a security notification for restarts and shutdowns, and the app's own biometric confirmation before destructive actions |

## 3. API

Public (no session):

- `GET /api/v1/ping` → `{sid, name, version, api: 1}`. `sid`: 16 random bytes b64u, made once
  in `<state>/nas-sid`.
- `POST /api/v1/devices/pairing/claim`, `POST /api/v1/devices/pairing/poll` (long poll ≤ 25 s),
  `POST /api/v1/auth/device/refresh`: rate limited by their own limiter (not the sign-in's),
  guesses logged for their own fail2ban filter (§3 "Limiter").

Session (cookie + CSRF for writes):

- `POST /api/v1/devices/pairing` (a sign-in or TOTP check in the last 10 minutes, else 403
  `reauth_required`), `GET /api/v1/devices/pairing/{id}`, `POST …/{id}/approve` `{name?}`,
  `POST …/{id}/reject`, `DELETE …/{id}`. An approval runs to its end even when the browser goes
  away midway (registration in rynasd and tokens for the phone in a task of its own); one that
  fails leaves the pairing claimed, to be approved again. At most 3 open pairings per user; code 32 bytes, 300 s,
  single use, only its SHA-256 stored. A paired device may open pairings too (a device acts as
  its user; its refresh counts as the recent check).
- `POST /api/v1/auth/reauth` `{password, totp?}` → 204: the password (and TOTP code) of the
  session's own user again; the session counts as freshly authenticated. Same rate limit, delay
  and error codes as the login (`invalid_credentials`, `totp_required`, `invalid_totp` keep the
  session).
- `GET /api/v1/devices` (own; administrators everyone's, with `user`), `PATCH /api/v1/devices/{id}`
  `{name}` (1-64 characters, trimmed), `DELETE /api/v1/devices/{id}`.
- `GET /api/v1/devices/android-app` (any signed-in user) → `AndroidApp`:
  `{"state":"available", version, size, sha256, signer_sha256, url}` or `{"state":"unavailable"}`,
  never an error (§6 "Android app").

Bearer (device):

- `GET|PATCH|DELETE /api/v1/devices/self` (`GET` adds `tls_pins` and `endpoints`).
- `PUT /api/v1/devices/self/push` `{endpoint, p256dh, auth, lang?}` (https endpoint only, p256dh
  65-byte uncompressed point, auth 16 bytes; `lang` `en`, `it` or `ru`, anything else is `en`),
  `DELETE /api/v1/devices/self/push`. The device's notification target is made in `lang`
  (English without it); a later `PUT` with another `lang` changes the target's language, one
  without `lang` keeps it.
- Every other route a web session may call, as the device's user with that user's role (no
  excluded route in v1 but the encryption secrets of the `not_for_devices` list, §2). SSE, downloads with Range,
  thumbnails and uploads accept the bearer too. Every write of a device is written to the audit
  log (`rynas::audit`) with the device's id and name; a restart, shutdown or its cancellation
  also raises the security notification `device.power` (info).

Signed messages, QR fields, compare code, rotation with reuse detection and the 60 s grace
window: as in the proposal (§2-4 there), except that a grace refresh answers a **fresh** pair
(below), and a signed `ts` more than 120 s away from the NAS' clock is answered 400
`clock_skew` (a claim: only for a valid code with a valid signature, and the code stays
usable; a refresh: only with the device's valid signature; the device stays). Its `reason`
(`clock_skew_reason`) names the clock likely wrong: `nas_clock` when the NAS clock is not
synchronized (kernel `adjtimex`; phones take their time from the network), else
`device_clock`; the answer's `Date` header carries the NAS' time. A refresh refused with
`nas_clock` opens the `device.clock_skew` alarm (one for all the devices, with a link to
Date and time); the next accepted time closes it. A refresh also checks that the Linux account still exists
and may sign in (PAM account management through rynasd); a removed or disabled account revokes
its devices. Devices without a refresh for 180 days expire. rynasd also checks the accounts at
its start and whenever the users' configuration is applied, so a removed account loses its
devices without waiting for their next refresh, and expires devices when they are due: its
watch sleeps until the earliest expiry, at most a day (no timer at all without devices and
tombstones), wakes when a device is registered, and checks the accounts again at every wake,
so an account removed or made again outside the users' configuration (a shell, a directory)
loses devices that never refresh within a day (PAM and NSS only: no data disk). Nothing runs
every few minutes.

Details of the implementation:

- Grace window: a replaced refresh token is accepted again for 60 s after its replacement,
  only with a valid signature of the device's key, and answered with a **fresh** pair (the
  server keeps no token in clear, so it cannot repeat the lost one). Every token replaced in
  the window keeps its own 60 s, so two refreshes sent at once never revoke the device:
  whichever answer the app keeps works. Each refresh must carry a `ts` strictly newer than the
  last accepted one (equal or older: `refresh_invalid`, the device stays), so a captured
  request cannot be replayed inside the window; the app signs again for every retry. After
  the window, the token replaced **most recently** (with a valid signature) is answered
  `refresh_invalid` and the device stays: an app that lost the answer and came back late is
  not a thief; it has to pair again. Only an older token is a reuse and revokes the device.
- Account check: only definite answers revoke (a user NSS cleanly reports as unknown, a `!`/`*`
  lock in `/etc/shadow`, `PAM_ACCT_EXPIRED`). Any other NSS or PAM failure refuses the refresh
  with 503 `backend_unavailable` and keeps the devices; the watch's account check skips that user
  with a warning. The NAS id is read once at start and made only when the file does not exist; an
  unreadable or damaged file answers 503 to refreshes, trust and `/ping`, and is never
  rewritten (a new id would unpair every phone).
- rynas-web sends its administrator groups with each refresh, and rynasd rotates only for a
  user in one of them: rynas-web never drops a token rynasd already rotated.
- A refresh of an account that may not sign in to the web interface (today: not an
  administrator) is refused with `refresh_invalid`; the device stays, and works again when the
  account gets the role back. Devices belong to system (PAM) accounts.
- Approved but never picked up: the tokens wait in rynas-web's memory until the phone's poll
  takes them (once), at most 2 minutes past the pairing's expiry; then the device is revoked
  (`unclaimed`). rynasd backs this up: a device whose tokens never reached the phone 22 minutes
  after its approval (code lifetime 300 s + delivery grace 120 s + first access token 900 s:
  `UNCLAIMED_AFTER_MS`) is revoked `unclaimed` by rynasd's expiry watch when that time comes (a
  restart of rynas-web loses the waiting tokens). "Reached" is any of: the poll handed them over,
  the device made a request with them (its first since rynas-web started), or it refreshed;
  rynas-web reports the first two with `POST /v1/devices/{id}/delivered` (stored as `delivered`).
  So a phone paired, used once and then left closed for days is still paired at its next
  start (until 0.9.104 such a device was revoked 22 minutes after the pairing unless the app
  had refreshed by then, which stopped a camera backup on 2026-12-03).
- Revocation reason: whenever rynasd revokes a device it keeps a tombstone `{id, reason,
  revoked_ms}` in `devices.json` for 30 days (`REVOKED_KEPT_DAYS`; dropped by the expiry watch
  when due; no key, no token hash). A refresh of that id, or a call of the app that rynasd
  answers for it (`devices/self`, push), is 401 with
  `{"code": "device_revoked", "message": "…", "reason": "<reason>"}` (`ApiError::reason`).
  Reasons (`rynas_api_types::devices::revoke_reason`): `self`, `user`, `unclaimed`,
  `account_replaced`, `account_removed`, `account_disabled`, `refresh_reuse`, `inactive`.
  An unknown id (never paired, or tombstone expired) gets `device_revoked` without `reason`.
  rynas-web passes rynasd's reason on unchanged; for a revocation it made itself (its
  permanent list: web interface, app unpairing, unclaimed pairings) it adds the reason it
  recorded when rynasd's answer has none.
- Replaced accounts: the owner's uid is kept with the device at the pairing (records from
  before get it at their next successful refresh). A refresh, or the account check at rynasd's start
  and after the users' configuration is applied, that finds the name under another uid (the account removed and made again) revokes the device
  (`account_replaced`).
- Limiter: the public routes have their own limiter (`AuthService::device_limiter`: own tables
  per client address, the sign-in's delays): a client guessing codes cannot lock out the
  others, nor the web sign-in from its address. Only guesses count: an unknown, used or expired
  claim code, an unknown or used claim token, a signature of another key, an unknown device id
  (rynasd marks the last two with `field` `device_id` / `sig` on its internal answer; rynas-web
  drops the field). Not counted: a malformed body, a `ts` not newer (replay window), a role or
  account refusal, 503, `clock_skew`, a reuse with a valid signature. Each guess logs
  `device authentication failure from <ip>`, matched by
  `packaging/fail2ban/filter.d/rynas-devices.conf` (jail `rynas-devices`), never by the
  sign-in filter.

## 3a. Where things live (rynas-web and rynasd)

Bearer checks happen where `require_session` runs, without a round trip to rynasd per request:

- **rynas-web** (non-root, memory only, like the web sessions): the pairings (code and claim
  token hashes, the claim, the tokens waiting for the phone's poll) and the **access tokens**,
  which are device sessions in the same `SessionStore` as the web sessions (SHA-256 of the
  token, the device's id and name, 15 minutes fixed, at most two per device, never reachable
  with the cookie and never a CSRF token). So SSE streams, downloads, uploads and thumbnails
  accept a bearer unchanged, and a stream ends when its device session ends. The claim's
  signature is checked here (`rynas_auth::device`, `ring`). A restart of rynas-web ends the
  pairings and access tokens; the apps refresh.
- **rynasd** (root): the device store `<state>/devices/devices.json` (0600, atomic) and
  `<state>/nas-sid`, as the TOTP secrets live there; every refresh (signature with the stored
  key, account check through PAM account management and `/etc/shadow`, role, rotation, grace,
  reuse); the TLS pins and base URLs; the expiry and account watch (when due, at least daily while devices are paired). rynasd never sees a token: rynas-web
  generates them and sends their SHA-256.
- Revocation: a revoke through rynas-web ends the device's sessions at once and remembers the
  id: an access token issued while the revocation was on its way is dropped right after it is
  made (only revocations made through rynas-web — the web interface, the app's unpairing,
  unclaimed pairings — are remembered). Revocations rynasd makes on its own (expiry, removed
  or replaced accounts, unclaimed, reuse) and role changes reach rynas-web within a minute (its sweep, every 60 s while it holds a
  device session or a pairing, and asleep without a timer otherwise): it
  compares its device sessions with `GET /v1/devices/live` (the live devices and their users'
  groups) and ends the sessions of devices not listed and of users who lost the role (a failed
  group lookup decides nothing). Only sessions made before the list was asked for are judged
  (a device approved or refreshed meanwhile is not in it yet), and nothing is remembered.
- Password change: paired devices keep their access (they hold their own key, D-DEVICES); a
  security notification `device.password_kept` (info) lists them, so a device paired by
  someone else becomes visible.
- Web Push delivery never follows a redirect.
- Internal routes of rynasd: the table at the top of `crates/rynasd/src/devices.rs`.

## 4. Push

- rynas-notify gets the target kind `device`: one target per device with a push subscription,
  created and removed with it, named after the device, selectable in rules like the others;
  default rules: severity warning and above, and the owner's own file transfers (below).
- Delivery: RFC 8291 encryption (`aes128gcm`, one record, rs 4096, padding delimiter 0x02),
  built from the `p256`, `hkdf`, `aes-gcm` crates already in the workspace and checked against
  the RFC 8291 test vector; `POST <endpoint>` with `Content-Encoding: aes128gcm`, `TTL: 86400`,
  `Urgency: high` for error and critical, `normal` otherwise. 404 or 410 drops the subscription;
  other failures follow the engine's retry like every target.
- Payload (UTF-8 JSON, at most 3 KiB, the body shortened to fit):
  `{v: 1, id, title, body, severity, category, source, ts_ms}`, plus `job_id`, `state` and
  `user` for a file transfer's events (category `files`; left out otherwise); `surveillance`
  for a Surveillance alert (category `surveillance`, pushed by rynasd straight to the devices
  of the users the plugin named, never through rules): `{alert_id, camera_id, camera, kind,
  at_ms, start_ms, snapshot, link}`, `snapshot` = `/api/v1/plugins/surveillance/alerts/<id>/snapshot.jpg`
  fetched with the device's bearer (the plugin checks the user's right again), `link` = the
  moment in the web timeline (`docs/surveillance/v5-work-packages.md`).
- No VAPID in v1 (ntfy does not need it); added if a distributor requires it.

As implemented (`rynas_notify::engine::webpush`, `crates/rynasd/src/devices.rs`):

- The subscription lives in the device record (`push`), not in the engine: the target's
  config is only `{kind: "device", device_id}`, no secrets; the engine asks rynasd's device
  store through the `PushDirectory` trait at each delivery. `PUT …/self/push` validates the
  subscription (https endpoint without user info, at most 2048 characters; `p256dh` a point
  on the curve; `auth` 16 bytes; 400 `invalid_value` with `field`), stores it, and creates the
  target and its rule once, both named `<device name> · <last 6 characters of the id>` (names
  are unique in the engine); a rename of the device renames the target; `DELETE …/self/push`,
  a revocation or a 404/410 of the push service remove the target from every rule (a rule
  left without targets goes) and then the target. The endpoint is never logged.
- One push message per event of a delivery (the app dedupes by `id`); a test message from the
  notification settings is pushed like an event. A 404/410 counts as handled (no retry);
  other HTTP answers and network errors follow the engine's retry.
- Target language: the `lang` of `PUT …/self/push` (see §3); titles and bodies come from the
  event codes in that language (`nev.<code>.*`, like every target).
- Rules made with the target: `<device name> · <id tail>` (warning and above) and
  `<device name> · <id tail> · Files` (category `files`, field `user` = the device's owner, every
  severity). Both can be turned off or edited in the notification rules like any other. A target
  made before the `files` rule existed gets it once, when rynasd starts: unless a rule already
  sends category `files` to the target; the device record then says so (`files_rule_added`),
  as it does for a target made with both rules, and the rule is never made again (a rule the
  administrator deleted stays deleted).
- Fresh server key and salt per message (OS random source); the RFC 8291 Appendix A vector
  and a round trip are unit tests; an engine test delivers to a fake push service on
  loopback (`EngineOptions::push_loopback_http`, tests only) and decrypts what it received.

## 4a. File transfer notifications

A transfer of Files (copy, move, delete, compress, extract, sync; never the clean-up after a
restart) that ran longer than 30 s and ended as done, failed, or canceled after errors raises a
oneshot event (source `files`, key `files:job:<id>`, category `files`):

- `files.job_done` (info) or `files.job_failed` (error; a cancel after errors counts as failed
  with `state` `canceled`; a clean cancel raises nothing).
- Fields: `job_id`, `state` (`done`, `failed`, `canceled`), `user` (the job's owner), `kind`
  (`copy`, `move`, `delete`, `compress`, `extract`, `sync`), `op` (= `kind`: the joining word of
  the body, "→" or "from" for a deletion), `name` (one item) or `count` (several), `dest` (the
  destination; for a deletion the folder of the first item), `size` (`human_bytes`), `minutes`
  (rounded up), `error` (failures: the first error, else the job's message, in English),
  `error_code` (failures whose code the dictionaries word: `permission_denied`, `not_found`,
  `already_exists`, `conflict`, `busy`, `insufficient_storage`, `read_only`, `outside_share`,
  `password_required`, `tool_missing`, `remote_unreachable`, `remote_auth_failed`,
  `host_key_changed`, `device_locked`) and `error_path` (the item of that first error, when it
  has one).
- English text: title "Copy finished" / "Copy failed" (per kind), body "Film.mkv → /Video ·
  45.8 GiB in 7 min" or "3 items → /Video · …", the error for failures. Each target renders
  `nev.files.job_*.title`/`body` in its own language (`{kind}`, `{op}` and `{error_code}` read
  as closed sets): a failure's body is "`{error_path}` · `{error_code}`", or the code alone, and
  the English `error` only for a code the dictionaries have no words for (`internal`: the tool's
  own message).
- Routing: category `files` is opt-in. A rule selects these events only when it names the
  category (catch-all and severity rules never do, whatever `invert` says), so email, Telegram,
  webhook, ntfy… targets get them only from a rule an administrator adds. A `device` target gets
  them only when its device belongs to the event's `user` (`PushDirectory::owner`), whatever the
  rules say: another user's phone never receives them.
- Built in `rynas_files::jobs::notice`, emitted through `Hooks::job_finished` of the job manager
  (rynasd hands it to the engine without waiting).

## 5. Events

Notifications (category security) and SSE (`notification` events): `device.paired` (notice),
`device.renamed` (info), `device.revoked` (notice, `reason`: the `revoke_reason` values
except `refresh_reuse`, which raises `device.refresh_reuse`; older events may say
`account`), `device.refresh_reuse` (warning: the device was revoked),
`device.power` (info: a restart, shutdown or cancellation asked from a device),
`device.password_kept` (info: the user's password changed; lists the devices that keep access),
`device.clock_skew` (warning, category system: a device refused while the NAS clock is not
synchronized; resolved by `device.clock_ok`).

## 6. Web interface

Security › Mobile devices (`/security/devices`, also in the user menu and the command palette):
table (name editable inline, model, last seen, address, created),
Revoke with a confirmation, "Pair a device": QR with a countdown, then the claiming device's
name, model, address and compare code with Approve / Reject and an editable name. Administrators
see every user's devices. When the last sign-in is older than 10 minutes the pairing dialog
asks for the password (and TOTP code) first.

**Android app.** The app is published on GitHub at a fixed release, tag `android` (never
"Latest"): the APK at `https://github.com/rylos/rynas/releases/download/android/rynas-android.apk`
and its metadata `android.json` next to it (`version`, `version_code`, `size`, `sha256`,
`signer_sha256`, `url`, `published_ms`). A box "Android app" sits above the device list, at the
top of the pairing dialog ("No app yet? Get it first", folded) and in a dialog from the user
menu, one component everywhere (`crates/rynas-ui/src/android_app.rs`): a QR code of the APK's
fixed address, a plain "Download APK" link to it (it works even when the metadata cannot be
read), and, when it can, the version, the size and the signing certificate's SHA-256 (folded,
wrapped). The browser cannot read `android.json` (GitHub's downloads send no CORS headers), so
rynasd reads it (`rynasd::android_app`, internal route `GET /v1/devices/android-app`, forwarded
by rynas-web): HTTPS only, 8 s timeout, at most 16 KiB, checked (version of letters, digits and
`.-+_`, size 64 KiB-512 MiB, hex SHA-256 hashes, `url` under
`https://github.com/rylos/rynas/releases/download/` without empty, `.` or `..` segments), kept
in memory 6 hours, a failure 10 minutes, one fetch at a time. A failure, or rynasd not
answering, is `{"state":"unavailable"}`.

**RyNAS Photos app.** The photo app has its own fixed release, tag `android-photos`
(`rynas-photos-android.apk` and `android-photos.json`, same shape and checks, read with
`GET /v1/devices/android-app?app=photos`). For a user with Photos its box is a second card
"RyNAS Photos for Android" on the Devices page and the second box of the user menu's dialog
(each box then under its app's name). Photos' own rail ends with "Android app": the element
sends the window event `rynas-photos:android-app` and the shell opens the same dialog with
only the RyNAS Photos box. The pairing dialog keeps only the management app.

**RyNAS Surveillance app.** The same for the surveillance app: fixed release
`android-surveillance` (`rynas-surveillance-android.apk` and `android-surveillance.json`), read
with `GET /v1/devices/android-app?app=surveillance` (its own cache). The Surveillance plugin's
"Android app" dialog links the fixed APK address and, when the metadata was read, shows the
version and the size. Both phone apps check the same answer for their own updates and install
only from their own release.

## 7. Phases

| Phase | Content |
|---|---|
| M1a | `ping`, sid, device store, pairing (web + phone), tokens, refresh with rotation, bearer in `require_session`, `not_for_devices`, device management API, UI page |
| M1b | push subscription, `device` target in rynas-notify, RFC 8291 delivery |
| later | share links from the app, per-device scopes |
