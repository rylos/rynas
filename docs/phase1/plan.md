# rynas — Phase 1: plan

Started on 2026-11-04. The decisions still marked "proposal" in `../phase0/05-decisions.md` are adopted
as recommended (maintainer: "go ahead"); they are revisited only if a step proves them wrong.

Primary language: English (code, docs, default UI language). Italian is secondary; more languages
will follow later.

## UI requirement (maintainer, 2026-11-04)
The interface must be **modern, appealing and very fast**. Translated into measurable constraints:

| Budget | Target |
|---|---|
| UI wasm (brotli) | ≤ 2 000 KiB for the whole built-in UI; first paint still < 300 ms on LAN. Raised from 350 KiB, then 900 KiB, on 2026-11-05, to 1 500 KiB on 2026-11-07 and to 2 000 KiB on 2026-11-11 (Marco): one bundle is simpler and still small next to other NAS web UIs; lazy pages (plugin loader) only if it grows past this |
| CSS + critical fonts (brotli) | ≤ 60 KB |
| First paint on LAN | < 300 ms; no white flash (theme applied inline in `<head>`) |
| Fully interactive on LAN | < 800 ms |
| Page change | < 50 ms perceived (no spinner for already cached data) |
| Live metrics update | 1 s via SSE, 60 fps, no full-page reflow |
| Idle backend | < 20 MB RSS, < 1% CPU on J4125 |

Style: clean surfaces, Inter typography, short micro-animations (120–200 ms, honoring
`prefers-reduced-motion`), smooth live charts, glass/blur only where it is cheap (appbar), Fusion palette with
saturated accents on a calm background, states always shown with icon + text.

## Priorities
Goal of phase 1: **replace the vendor's OS on the reference DS920+** (Celeron J4125, system on two NVMe in RAID1, data on
HDDs) for everyday use. Order of work, each item ending with tests, a real run and a commit:

| P | Area | Why first | Decisions |
|---|---|---|---|
| P0 | Foundation: login, sessions, `.deb`, HTTPS on `:8443` with a local CA (W0, done), config store with pending/apply/revisions, task engine (UPID, logs, cancel) | everything else builds on it | D-PRIV, D-CFG, D-CFGBAK |
| P1 | Storage: disks + SMART, mdadm and btrfs status and creation wizard, scrub, per-disk-type defaults | the NAS exists to store data | D-STO, D-SYSTUNE |
| P2 | Users & groups (local) + SMB/NFS shares with POSIX ACL matrix, `#recycle`, previous versions | the main daily use | D-IDENTITY, D-FILESVC |
| P3 | Snapshots (btrbk engine, GFS, browse/restore) + task scheduler + notifications (SMTP/ntfy/Telegram) | protect the data, know when something breaks | D-SNAP, D-TASKS, D-NOTIFY |
| P4 | Safe networking (networkd, timed confirmation, boot guard, rescue paths) + synology plugin (hardware, reset gesture) | headless NAS must never be locked out | D-NET, D-HW |
| P5 | File manager (SynoFile port) | replaces the vendor OS's file manager | D-FM |
| P6 | Updates page, UPS widget over synodeb-ups, maintenance/tweaks page, config export | operations | D-UPDATES, D-UPS, D-SYSTUNE |
| Phase 2 | Docker plugin, backup plugin (restic-format repos), apps & plugins store, web access (Caddy), Tailscale, file-services plugin, dedup, firewall, encryption key options | | see decision log |

## Steps
| # | Step | Area | Status |
|---|---|---|---|
| 1 | Workspace skeleton, `rynas-api-types`, API v1 contracts (system, metrics, storage, hardware) | coordinator | done |
| 2 | `rynas-web`: axum, /proc /sys metrics collector, ring buffer, SSE, storage, hardware (synohwd) | backend | done |
| 3 | `rynas-ui`: Leptos CSR shell, Fusion design system, layout A, live dashboard, command palette, task panel, customizable dashboard, notifications | frontend/UI | done |
| 4 | PAM + TOTP login, sessions, CSRF; root `rynasd` via Unix socket | backend/security | done (backend; UI: login screen with password then TOTP, Security page with TOTP enrollment and recovery codes) |
| 5 | `.deb` package, systemd units, postinst, test in Debian trixie container | packaging | done |
| 6 | `rynas-config` (pending/apply/rollback, revisions, anti-drift) + `rynas-tasks` (UPID tasks) | backend | done (backend, `system.hostname` demo domain; UI: global pending bar with review/apply/discard, task panel with live log and cancel, System → Configuration with revisions and drift) |
| 7 | storage (disks, SMART, mdadm, btrfs, snapshots, scrub) | storage | read side, planner and write side done (plans executed as tasks, LUKS unlock/lock, subvolumes, disk settings; loop-device container test); UI: Storage pages (overview, disks, volume detail, creation wizard, plans) done |
| 8 | users, shares-smb, shares-nfs | services | done (backend: `rynas-services`, `users` and `shares` domains, API, container test; UI: Users & Groups, Shared Folders with permissions matrix and effective permissions, File Services pages) |
| 9 | Plugin protocol v1, `SchemaRenderer`, synology plugin | plugins | synology backend done as a built-in provider (`rynas-hw`, `rynas-hw-synology`) + power schedule (`rynas-power`), API below, container test; UI: Hardware › Synology and Hardware › Power schedule; the module boundary is `rynas-module` (D-MODULE, built-in modules only); `SchemaForm` renders the app catalogue forms; plugin protocol v1 (out-of-tree plugins) not started as of 2026-11-18 |
| 10 | files (SynoFile port) | file manager | backend done (`rynas-files` core, `rynas-files-worker` as the user, transfers as rynas tasks, `/api/v1/files/*` streamed through rynas-web, container test `packaging/test-files.sh`); spec and route table: `../plugins/files.md`; UI: Web Component port done (File Manager page, `files-app/`) |
| 12 | Task Scheduler (systemd units) + snapshots (btrbk engine, browse/restore/rollback, system restore points), P3 | data protection | done (backend: `rynas-scheduler`, `rynas-btrfs`, `rynasctl`, API, container test; UI: Task Scheduler and Snapshots pages done; run notifications through `rynas-notify`) |
| 11 | networking, notifications, apt updates; aptly repo | network / ops | notifications: done (`rynas-notify`, API below; UI: notification center and System › Notifications); apt updates: done (`rynas-updates`, System › Updates); aptly repo: not started as of 2026-11-18 (the `.deb` ships as GitHub release assets); networking (P4, phase 1 scope of D-NET): backend done (`rynas-net`, API below, boot guard, watchdog, reset button, ifupdown adoption, container test; UI: Network page `crates/rynas-ui/src/pages/network/` with the timed-confirmation banner, revisions, rescue, diagnostics) |

## Error codes (every endpoint)
Every non-2xx answer under `/api` is `application/json` with an `ApiError {code, message, field?}`
body, also for unknown paths, 405, 413, 415 and query-string rejections (framework rejections are
wrapped by a middleware in both daemons). The codes are the constants of
`rynas_api_types::error_codes` (a test fails on code literals elsewhere); `message` is English
and never parsed by the UI. `field` (omitted when unknown) names the request field a
`400 invalid_value` is about, as in the JSON body (`name`, `email`, `expires`, `password`,
`workgroup`, `permissions`, `smb.veto_files`, `nfs.rules`, `addresses`, `gateway`, `label`,
`passphrase`…): the UI shows the translated code under that form field instead of in the form
banner. Domain validators return `rynas_config::Invalid {field, message}` (`Invalid::at`),
rynasd handlers `Error::invalid(field, msg)`; rynas-web passes the body through unchanged.
JSON bodies and framework rejections are mapped in one place for both daemons (`rynas-http`):
the field comes from the deserializer's path (`smb.veto_files`, `members[2]`) and the message is
a short English sentence; serde's own text ("invalid type: …, expected … at line 1 column 9")
only goes to the debug log (A13).

```json
{"code": "invalid_value", "message": "user bob: \"x\" is not an email address", "field": "email"}
```

| Status | Code | Meaning |
|---|---|---|
| 400 | `bad_request` | malformed request: query string (`field` = the parameter), path |
| 400 | `invalid_json` | the body is not JSON (syntax error, cut short) |
| 400 | `missing_field` | a required field of the body is missing (`field`) |
| 400 | `unknown_field` | a field the endpoint does not accept (`field`) |
| 400 | `invalid_type` | a field of the wrong JSON type, e.g. a string for a number (`field`) |
| 400 | `invalid_value` | a value outside the accepted set or range, or refused by a domain rule (`field` when known) |
| 400 | `confirmation_required` | destructive request without its confirmation |
| 400/401 | `invalid_totp` | wrong TOTP or recovery code (401 at login) |
| 401 | `unauthenticated` | no valid session (also unknown `/api/**` paths without one) |
| 401 | `invalid_credentials`, `totp_required` | login |
| 403 | `csrf`, `forbidden` | missing CSRF header; no role |
| 404 | `not_found` | no such object or endpoint |
| 404 | `plugin_not_installed` | a route of an optional plugin (`/api/v1/plugins/<id>/…`) while that plugin is not installed |
| 400 | `config_archive_invalid` | B2: an uploaded or backed-up file is not a `.rynasbak`, is damaged, or comes from a newer rynas |
| 400 | `config_passphrase_wrong` | B2: the passphrase does not open a `.rynasbak`'s secrets (`field` `passphrase`) |
| 404 | `config_upload_expired` | B2: an uploaded `.rynasbak` no longer kept (one hour, or already imported / removed) |
| 405 | `method_not_allowed` | known path, wrong method (`Allow` header kept) |
| 409 | `conflict`, `busy`, `nothing_pending`, `apply_group_split`, `task_finished`, `already_exists`, `not_applied`, `totp_already_enabled`, `totp_not_enrolled` | state conflicts |
| 409 | `plugin_not_installed` | a change to an optional plugin's settings in rynasd (`PUT /api/v1/photos/libraries/shared`, `POST /api/v1/photos/sync`) while that plugin is not installed |
| 409 | `backup_restore_only` | B1: a run of a backup job whose last check found errors, until acknowledged |
| 409 | `backup_app_exists` | B2: an app restore to a stack name that exists, without `replace` |
| 409 | `backup_app_incomplete` | B2: an app version without a readable manifest, from a newer rynas, or without dumps for `database: dumps` |
| 413 | `payload_too_large` | body over the limit (1 MiB unless documented) |
| 415 | `unsupported_media_type` | JSON endpoint without a JSON body |
| 429 | `rate_limited` | with `Retry-After` |
| 500 | `internal` | unexpected failure, details in the log |
| 502 | `bad_gateway` | rynasd answered something rynas-web cannot read |
| 503 | `backend_unavailable` | rynasd or a provider (hardware) unreachable; the message names it |
| 503 | `auth_unavailable` | no authentication backend reachable (login, TOTP) |
| 504 | `timeout` | rynasd did not answer within the route's deadline (auth 15 s, storage 90 s, file manager 130 s / uploads 610 s to the answer head, others 30 s) |
| 403 | `permission_denied` | file manager: the filesystem refused (the user's permissions, ACLs) |
| 507 | `insufficient_storage` | file manager: volume full or quota used up |
| 409 | `read_only` | file manager: inside an archive, a read-only snapshot or filesystem |
| 400 | `share_root` | file manager: a shared folder itself renamed, copied, moved or deleted |
| 403 | `outside_share` | file manager: a symbolic link leads out of its shared folder (listed, never followed) |
| 400 | `password_required` | file manager: the archive needs its password |
| 503 | `tool_missing` | file manager: an optional program (7z, unrar, tar) is not installed |
| 502 | `remote_unreachable` | file manager: an SMB/SFTP server cannot be reached |
| 403 | `device_locked` | file manager: a phone on USB shows no storage (locked, or not set to file transfer) |
| — | `verify_failed` | file manager: a transfer's verification read the copy back and it differs from the original (an item of the job's error list) |
| — | `into_itself` | file manager: a folder copied or moved into itself (the job's `code`; its `path` names the folder) |
| 400 | `remote_auth_failed` | file manager: a remote server refused the login (never 401) |
| 409 | `host_key_changed` | file manager: an SFTP server key differs from the pinned one |
| 501 | `not_available` | the feature is not available on this system (eject without the removable-drives module) |
| 409 | `docker_not_installed` | Docker: the engine is not installed (`../phase2/docker-apps.md` §5.1) |
| 503 | `docker_unavailable` | Docker: installed, but the daemon does not answer on its socket |
| 409 | `containers_running` | Docker: refused while containers run (moving the engine) |
| 409 | `tailscale_not_installed` | Tailscale: not installed (`../phase2/remote-access.md`) |
| 409 | `stack_not_managed` | Docker: a stack outside the rynas stacks folder (Portainer's, untracked): no file edits, no compose actions |
| 409 | `ssh_lockout` | SSH: the change would leave no administrator able to log in (`../phase2/ssh.md`) |
| 409 | `self_lockout` | users: the change to your own account would lock you out of rynas (disabled, expired, no longer an administrator); `field` names it |
| 403 | `process_protected` | Processes: the system or rynas needs this process or service (PID 1, kernel threads, rynasd, rynas-web, the main sshd, journald…): no signal, priority or restart |
| 400 | `pairing_invalid` | mobile devices: unknown, used, expired or badly signed pairing code or claim token (no more detail) |
| 403 | `pairing_rejected` | mobile devices: the user rejected the claim (the phone's poll) |
| 410 | `pairing_expired` | mobile devices: the pairing expired before its approval (the phone's poll) |
| 403 | `reauth_required` | the action needs a password (and TOTP) check in the last 10 minutes: `POST /auth/reauth` |
| 403 | `not_for_devices` | a route refused to paired devices (in v1 only the encryption secrets: an encrypted folder's recovery key, an encrypted volume's one-time recovery key and its LUKS header backup) |
| 401 | `device_revoked` | mobile devices: the device is unknown or revoked; the app forgets the pairing. `reason` in the body (`ApiError::reason`, one of `devices::revoke_reason`) for 30 days after the revocation |
| 401 | `refresh_invalid` | mobile devices: a refresh with a bad signature, a `ts` not newer than the last accepted one, an account that may not sign in, or the token replaced most recently after its grace window (the device stays) |
| 400 | `clock_skew` | mobile devices: the signed `ts` of a claim (valid code and signature) or refresh (valid device signature) is more than 120 s from the NAS' clock |
| 403 | `devices_system_accounts_only` | mobile devices: a user of the web-only realm opens or approves a pairing; only system (PAM) accounts own paired devices |

## API v1 (steps 2–3)
| Method | Path | Response |
|---|---|---|
| GET | `/api/v1/system` | `SystemInfo` |
| GET | `/api/v1/metrics/history?minutes=N` | `Vec<MetricsSample>` (max 60 min, 1 sample/s, downsampled if needed); only the newest point has `cpu_per_thread` and `temps` (what the live numbers read: the charts plot CPU, memory, network and disk rates) ; `MetricsSample.zram` (initialized `/sys/block/zram*`: name, algorithm, disksize, data, compressed, mem_used, huge_pages from `mm_stat`/`comp_algorithm`, D-ZRAM) is sent only when there is zram and, in the history, only on the newest point |
| GET | `/api/v1/metrics/stream` | SSE, `sample` event with a `MetricsSample` every second |
| GET | `/api/v1/events` | SSE, one stream per tab: `metrics.sample` (`MetricsSample`), `task.started` / `task.updated` / `task.finished` (`TaskEvent`), `notification` (`NotificationEvent`, since P3), `hardware.status` (`HardwareStatus`: the latest on connect, then on change — `age_s` ignored — and at least every 60 s; replaces polling `/hardware`), `config.pending` (`PendingEvent` {generation}: some changeset may have changed — stage, discard, apply — re-read `/config/pending` with `If-None-Match`; replaces polling it), `storage.changed` (`{}`: disks, partitions, arrays or block-device mounts changed, from rynasd's system watcher; re-read `/storage`; 0.9.13), `resync` {"stream": "metrics"\|"tasks"\|"config"\|"notifications"\|"hardware"\|"storage"\|…} after missed events (re-read that collection). A new connection carries no `resync` of its own: the UI re-reads every collection when its stream opens again after a gap (the browser's reconnect, or a stream opened anew after an error). Capped at 6 streams per session over a direct connection, 32 through the reverse proxy (HTTP/2 and HTTP/3 to the browser: no limit of 6 connections, so every open tab keeps its stream) (`/events`, `/metrics/stream`, `/tasks/stream` together; a new one closes the session's oldest) and 128 in total (then `429 rate_limited` + `Retry-After`) |
| GET | `/api/v1/storage` | `StorageOverview` (each array: `state` as a detail, `status` = `ArrayStatus` healthy/degraded/failed/syncing/unknown, read by the interface; each filesystem: `unresponsive` when its `statvfs` did not answer in time, its sizes then the last known ones) |
| GET | `/api/v1/hardware` | `HardwareStatus` (empty if there is no provider) |

Types in `crates/rynas-api-types`. Development: `cargo run -p rynas-web -- --listen 0.0.0.0:8080`
(UI served from `crates/rynas-ui/dist`, embedded in the binary in release builds).

Since step 4 every endpoint above requires a session (401 `unauthenticated` without one).

## API v1: authentication (step 4)
| Method | Path | Body | Response |
|---|---|---|---|
| POST | `/api/v1/auth/login` | `LoginRequest` {username, password, totp?, remember?} | `Session` + `rynas_session` cookie (+ `rynas_trust` with `remember`); 401 `totp_required` is a `TotpRequiredError` {code, message, remember_days} |
| GET | `/api/v1/auth/session` | — | `Session` (401 `unauthenticated` when there is none) |
| POST | `/api/v1/auth/logout` | — | 204, cookie cleared |
| POST | `/api/v1/auth/totp/enroll` | — | `TotpEnrollment` {secret, otpauth_uri, …}; the UI draws the QR code |
| POST | `/api/v1/auth/totp/confirm` | `TotpCode` {code} | `TotpConfirmed` {recovery_codes}, shown once |
| POST | `/api/v1/auth/totp/disable` | `TotpCode` {code} (TOTP or recovery code) | 204 |
| GET | `/api/v1/auth/trusted-browsers` | — | `TrustedBrowsers` {remember_days, browsers[]} (the user's own; `current` marks the browser of the request) |
| DELETE | `/api/v1/auth/trusted-browsers/{id}` | — | `TrustRevoked` {revoked}; 404 when it is not one |
| POST | `/api/v1/auth/trusted-browsers/revoke-all` | — | `TrustRevoked` |
| GET | `/api/v1/users/{name}/trusted-browsers` | — | `TrustedBrowsers` of that user, every realm (administrators) |
| DELETE | `/api/v1/users/{name}/trusted-browsers/{id}` | — | `TrustRevoked` (administrators) |
| POST | `/api/v1/users/{name}/trusted-browsers/revoke-all` | — | `TrustRevoked` (administrators) |
| GET / PUT | `/api/v1/auth/trust-settings` | `TrustSettings` {remember_days} | `TrustSettings`; config key `auth.trust`, applied at once; PUT administrators (forwarded to rynasd) |

Rules:
- **Session**: cookie `rynas_session`, `HttpOnly; SameSite=Strict; Path=/` (+ `Secure` over HTTPS:
  the HTTPS port (W0), `X-Forwarded-Proto: https` or `--secure-cookies`); 256-bit random token, only its SHA-256 is kept in
  memory. Idle timeout 30 min (`--session-idle-timeout`), absolute 12 h (`--session-max-age`).
  A restart of `rynas-web` (an update) keeps them: a clean stop writes them, token hashes only,
  to `/run/rynas-web/sessions.json` (0600, `--session-state`), read back once at the next start
  of the same boot; a reboot ends them all. Sessions of a system account also end within a minute
  of the account being removed, disabled or losing the administrator role, inside or outside rynas
  (rynas-web asks rynasd's internal `GET /v1/accounts/{user}/state` every 60 s while such a session
  exists; a check that fails ends nothing), and, except the one asking, when the account's password
  is changed through rynas.
- **Idle timeout = user inactivity**: only user-initiated requests renew it. Event
  streams (`/events`, `*/stream`) and requests with `X-Rynas-Background: 1`
  (`rynas_api_types::BACKGROUND_HEADER`) are checked but do not renew it; the UI sets the header
  on every request made more than 60 s after the last key, click or wheel event (pollers,
  timers, reconnects), so an unattended open tab is signed out after 30 min.
- **CSRF**: every method other than GET/HEAD/OPTIONS needs the `X-CSRF-Token` header equal to
  `Session.csrf_token` (403 `csrf`). Login accepts JSON only.
- **Optional sections** (`Session.sections`, names in `rynas_api_types::sections`): the login and
  session answers say which optional navigation entries exist now (`docker` and `syncthing` while
  Docker is installed or being installed; the UI shows Syncthing to administrators only), so the
  shell draws the right sidebar on its first frame. rynas-web asks rynasd's internal
  `GET /v1/ui/sections` (`UiSections`; Docker's cached install facts, else the engine's `version`,
  in a task of its own so a caller that stops waiting still leaves the cache warm) within 300 ms
  (`SECTIONS_DEADLINE`); without an answer in time it sends rynasd's last answer if younger than
  60 s, else leaves the field out (unknown). The UI uses the session's sections, else the last ones
  it remembers (localStorage `rynas.sections`), else Docker's status read; every status read
  updates the remembered sections, so an install or uninstall still adds or removes the entry live.
  A later optional section adds its name to `rynas_api_types::sections` and its presence to
  `/v1/ui/sections`.
- **SSE**: `/metrics/stream` requires the session (the cookie travels with `EventSource`), does not
  renew the idle timeout and closes when the session ends (the UI reconnects and gets 401).
- **Errors** (`ApiError.code`, constants in `rynas_api_types::error_codes`): `invalid_credentials` 401
  (same answer for unknown users and non-administrators), `totp_required` 401 (password right, code
  missing: the UI asks for the code and repeats the login), `invalid_totp` 401/400, `rate_limited` 429
  with `Retry-After`, `auth_unavailable` 503 (rynasd unreachable and no `--users-file`),
  `totp_already_enabled` / `totp_not_enrolled` 409, unknown `/api/v1` paths 401 without a session.
- **Roles**: only `admin` for now: members of `rynas-admin` or `sudo` (`--admin-group`, repeatable).
  Guards are explicit anyway, so that other roles can be added safely: in rynas-web
  `require_admin` (route layer after the session middleware on every route except logout and
  the user's own TOTP) refuses any method other than GET/HEAD/OPTIONS, and the LUKS header
  download, unless the session's role is admin (`is_admin` is an exhaustive match on `Role`);
  rynasd checks the forwarded user again from the system groups (`--admin-group`, same
  defaults; `root` always) before root-only operations: user tasks running as `root`, and
  any whole `scheduler` value that adds, changes or removes one — `POST
  /config/revisions/{n}/restore` (checked before staging), `rynasd import --owner` (the owner,
  checked before anything is staged or written) and `POST /config/apply` (the changeset,
  however it was staged: restore, archive, drift import). 403 `forbidden`.
- **Rate limiting**: per IP (IPv6 per /64) and per user name, 5 free failures per user and 20 per IP,
  then exponential backoff from 2 s to 15 min. The IP is the TCP peer, or the right-most
  untrusted `X-Forwarded-For` entry from the reverse proxy on loopback ("Behind the built-in
  reverse proxy (W1b)"); failures logged as
  `authentication failure for USER from IP` for fail2ban (`packaging/fail2ban/`).
- **TOTP**: RFC 6238 (SHA1, 6 digits, 30 s, ±1 step), each code accepted once, 10 recovery codes
  (80 bits, stored as SHA-256). Enabling it ends the user's other sessions.
- **Trusted browsers** ("Remember this browser for N days", issue #103; `rynas_auth::trusted`):
  a sign-in with a TOTP or recovery code and `remember: true` gets a second cookie `rynas_trust`
  = `<id>.<secret>` (96 + 256 random bits), `HttpOnly; SameSite=Strict; Path=/api/v1/auth`
  (+ `Secure` as the session cookie), `Max-Age` = its lifetime. Only the SHA-256 of the secret is
  stored, per user, with the user agent (browser and OS shown from it), first and last client
  address, first and last use: `/var/lib/rynas/auth/trusted/<user>.json` for system accounts
  (rynasd; apart from the TOTP secrets, so configuration backups never carry them), `<auth-state-dir>/trusted/`
  for the internal realm; 30 per user, the one used longest ago goes. A later sign-in of **the
  same user** from that browser with the right password and no code skips the TOTP step (logged
  `login of USER (realm) from IP with trusted browser ID`); it never skips the password, another
  user's sign-in ignores it, and re-authentication (`/auth/reauth`) and the restore TUI's
  administrator login always want the code. The rate limit and the lockout run first, as for
  every sign-in. Lifetime: `auth.trust` `remember_days` (default 30, 0 = off, at most 365; read
  from rynasd at each sign-in that needs it, 0 when rynasd does not answer), counted from the
  sign-in that remembered it, not extended by use; the earlier of its own end and the current
  setting counts, so lowering the setting shortens what was remembered before, and turning it off
  refuses every remembered browser and forgets those of the system accounts. Forgotten too: all of
  a user's when TOTP is turned off or set up again, when the password is changed through rynas
  (`POST /users/{name}/password`), when the account is removed or locked (the users' apply; an account rynas deletes loses its
  TOTP record too, so a new one with the same name starts clean);
  one or all from the user's Security page or by an administrator in the user editor. A password
  changed outside rynas (`passwd`) does not forget them: revoke them by hand. Audit log
  (`rynas::audit`): remembered, revoked (by whom), forgotten (why), the setting changed. Logout
  keeps them, as other web apps do.

Processes: `rynasd` (root) listens on `/run/rynas/rynasd.sock` (0660, group `rynas`, `SO_PEERCRED`
allow-list): PAM (service `rynas`, `packaging/pam.d/rynas`, fallback `login`), groups, TOTP secrets in
`/var/lib/rynas/auth/totp/` (0600), trusted browsers in `/var/lib/rynas/auth/trusted/` (0600). Internal protocol in `crates/rynas-auth/src/ipc.rs`; systemd units
in `packaging/systemd/`.

Development without root:
```
cargo run -p rynasd -- --socket /tmp/x/rynasd.sock --state-dir /tmp/x/state --dry-system
printf 'pw\n' | cargo run -q -p rynas-web -- hash-password      # hash for the users file
cargo run -p rynas-web -- --listen 127.0.0.1:8080 --rynasd-socket /tmp/x/rynasd.sock \
    --users-file users.toml [--auth-state-dir /tmp/x/web]
```
`users.toml`: `[[user]]` tables with `name`, `hash`, `groups = ["rynas-admin"]` (internal realm
"rynas", tried before PAM). A non-root `rynasd` can only verify the password of the user it runs as
(`pam_unix` goes through `unix_chkpwd`); every other PAM login is refused.

## API v1: web TLS (W0)
Wave W0 of `../research/web-access.md` (phase 1 debt before the web-access module): `rynas-web`
serves HTTPS with rustls on its **own port `:8443`**, the emergency door that never goes through
the reverse proxy (D-PROXY revised 2026-11-07: "rynas-web keeps `:8443` with rustls as emergency
access … it reuses the active certificate"). Like Proxmox's 8006 and Cockpit's 9090.

**Listeners** (`rynas-web`, `/etc/default/rynas-web`, unit `rynas-web.service`):

| Setting | Default | Meaning |
|---|---|---|
| `--tls-listen` / `RYNAS_WEB_TLS_LISTEN` | `[::]:8443` | HTTPS; `[::]` is bound dual-stack (`IPV6_V6ONLY` off), `0.0.0.0` when the kernel has no IPv6; `off` disables it |
| `--tls-cert`, `--tls-key` | `/etc/rynas/tls/ui.crt`, `ui.key` | the pair rynasd publishes |
| `--listen` / `RYNAS_WEB_LISTEN` | `auto` (unit, since W1b; was `0.0.0.0:8080`) | plain HTTP: the network until rynas-caddy fronts the interface, then loopback only (next section) |
| `--proxy-state` | `/run/rynas/web-access.ui` | where rynasd says the proxy fronts the interface (W1b) |
| `--no-https-redirect` | off | serve plain HTTP to other hosts instead of redirecting |

- HTTPS and plain HTTP serve the same router. TLS 1.2/1.3 (ring provider, no aws-lc C build),
  ALPN `http/1.1`, handshake limit 10 s, one task per connection. IPv4-mapped peers
  (`::ffff:a.b.c.d`) are handed on as IPv4, so the login rate limit (IPv6 grouped per /64) and
  the network endpoints see real IPv4 addresses.
- **Redirect**: once a certificate is loaded, plain-HTTP requests from other hosts get `307` to
  `https://<same Host>:<https port><path and query>` with `Cache-Control: no-store` (never a
  cached `301/308` that would outlive a later opt-out). Never redirected: loopback peers (a proxy
  on this host — the future Caddy upstream —, SSH tunnels), `X-Forwarded-Proto: https`, a
  missing or malformed `Host`, `--no-https-redirect`. Before a certificate exists nothing is
  redirected and HTTPS handshakes fail.
- **Cookies**: `Secure` on every answer over the HTTPS port (request extension
  `rynas_web::tls::Https`), plus the step-4 rules (`X-Forwarded-Proto: https`,
  `--secure-cookies`). Sessions, CSRF and idle rules are unchanged.
- **No HSTS** on `:8443`: with a certificate the browser does not trust yet, HSTS removes the
  "continue" button (RFC 6797 §12.1), which would turn the emergency door into a lockout. HSTS
  belongs to public routes of the reverse proxy (W2), `max-age` only.
- **Hot reload** without a restart: the pair sits behind a rustls `ResolvesServerCert` swapped
  in place; rynas-web re-reads the files when size, mtime or inode change (every 10 s), on
  `SIGHUP` (`systemctl reload rynas-web`) and right after `import` / `local` succeed. A pair whose
  key does not match its chain (caught between the two renames of an update) is skipped until
  the next check; the previous pair keeps serving. Open connections keep their certificate.

**Certificates** (`rynasd`, crate `rynas-tls`, module `rynasd::tls`): rynasd (root) is the only
writer; rynas-web (user `rynas`) only reads.

| File | Mode | Content |
|---|---|---|
| `/var/lib/rynas/tls/ca.crt`, `ca.key` | 0600 root (dir 0700) | local CA: ECDSA P-256, 10 years, `CN=rynas local CA (<host>)`, path length 0 |
| `/var/lib/rynas/tls/local.crt`, `local.key` | 0600 root | leaf from the local CA + the CA certificate |
| `/var/lib/rynas/tls/imported.crt`, `imported.key` | 0600 root | the administrator's chain and key |
| `/var/lib/rynas/tls/active` | 0600 root | `local` or `imported` |
| `/etc/rynas/tls/ui.crt` | 0644 (dir 0750 root:rynas) | **active** chain, read by rynas-web |
| `/etc/rynas/tls/ui.key` | 0640 root:rynas | active key (written before `ui.crt`; each file through a temporary file and a rename) |
| `/var/lib/rynas/tls/nas-id` | 0600 root | this NAS' identity for the PC agents (32 hex digits, made once) |
| `/var/lib/rynas/tls/agent.crt`, `agent.key`, `ca-next.crt`, `ca-next.key` | 0600 root | the PC agents' leaf (only SAN `<nas-id>.rynas.invalid`, from the local CA) and the next CA announced ahead of a rotation (`docs/research/pc-backup.md` §4.2.1) |
| `/etc/rynas/tls/agent.crt`, `agent.key` | 0644 / 0640 root:rynas | the agents' leaf, served by rynas-web only to clients asking for that name (SNI) |
| `/etc/rynas/tls/ca.crt` | 0644 | local CA certificate ("Trust this NAS") |

- **Local leaf**: ECDSA P-256 (every browser and TLS stack; Ed25519 certificates are still not
  accepted by browsers for TLS), 397 days (inside the 398 days browsers allow public CAs and
  Apple's 825-day rule that applies to every TLS server certificate), `serverAuth`,
  `digitalSignature`, not a CA, authority key identifier; `notBefore` one day back for client
  clock skew. SANs: host name, `<first label>.local`, the full name when the host name has dots,
  `localhost`, `127.0.0.1`, `::1`, and the addresses of the interfaces (`ip -j addr`), except
  container/VM bridges (`docker*`, `br-*`, `veth*`, `virbr*`…), IPv6 link-local (browsers do not
  take zone ids in URLs, so such a SAN can never match), temporary and deprecated IPv6 (they
  rotate daily). IPv4 link-local stays (a NAS without DHCP).
- **Why a local CA and not a bare self-signed leaf** (Proxmox model: cluster CA + node
  certificate): trusting the CA once survives every re-issue for a new name or address, and the
  web-access module (W1) hands the same root and key to Caddy's `pki` app as its local CA, so
  the user trusts one root for `:8443` and for `<app>-<host>.local` names.
- **Re-issue**: at start and every 120 s rynasd compares the names with the local leaf and
  issues a new one when a name or address is **missing** (extra stale names do not count: a
  flapping address does not re-issue back and forth) or 30 days before it expires (Cockpit's
  `cockpit-certificate-ensure` does the same). A CA within a year of its end is replaced (the
  leaf follows). An imported pair is never touched; when it becomes unreadable the local leaf
  takes over.
- **Why `/etc/rynas/tls`** and not `/var/lib/rynas/certs` as `../research/web-access.md` §3.2
  first said: systemd resets `StateDirectory=` to `StateDirectoryMode=0700 root` at every start
  of rynasd, so rynas-web could never enter `/var/lib/rynas`. `/etc` is where Cockpit
  (`/etc/cockpit/ws-certs.d`) and Proxmox (`/etc/pve/local/pveproxy-ssl.*`) keep their UI
  certificates; `apt purge` removes `/etc/rynas`.
- **Active certificate for W1/W2**: the certificate store of the web-access module (ACME
  wildcard, Tailscale) adds sources next to `local` / `imported` in the same store and publishes
  the chosen one through the same `ui.*` files, so `:8443` reuses the wildcard automatically
  (D-PROXY).
- **Recovery**: `rynasd tls-reset` (root, also with the daemon running) makes the local
  certificate active with a new leaf; rynas-web picks it up by itself. `http://127.0.0.1:8080`
  is never redirected.

**Endpoints** (admin; forwarded by rynas-web to rynasd `/v1/system/tls…`). rynasd checks the
administrator role again on every one, reads included (a route layer, 403 `forbidden`), and
writes an audit line for a change (`rynas::audit`: `tls import|local <subject> (<sha-256>) by
<user>`). The local CA has no name constraints: the web-access leaves it issues carry the
administrator's own domain names and global IPv6 addresses, so permitted subtrees could not be
bounded; `ca.key` stays in rynasd's 0700 store.

| Method | Path | Body | Response |
|---|---|---|---|
| GET | `/api/v1/system/tls` | — | `TlsStatus` {source: `local`\|`imported`, certificate, chain, local_ca?, warnings, missing_names} |
| GET | `/api/v1/system/tls/ca` | — | the local CA certificate, `application/x-pem-file`, `Content-Disposition: attachment; filename="rynas-local-ca.crt"` |
| POST | `/api/v1/system/tls/import` | `TlsImportRequest` {certificate, private_key} (PEM) | `TlsStatus`; served at once |
| POST | `/api/v1/system/tls/local` | — | `TlsStatus`; back to the local certificate (re-issued when names are missing) |

`TlsCertificate` (each entry): `subject`, `issuer` (RFC 4514), `dns_names`, `ip_addresses`,
`not_before_ms`, `not_after_ms`, `serial`, `fingerprint_sha256` (uppercase hex with colons, as
browsers show it), `key_type` ("ECDSA P-256", "RSA 2048", "Ed25519"), `self_signed`, `is_ca`.
`warnings` (`TlsWarning`): `expires_soon` (< 30 days), `expired`, `names_not_covered` (see
`missing_names`), `chain_incomplete` (an imported leaf from a CA without its intermediates).

Import checks (`400 invalid_value`, `field` = `certificate` or `private_key`): PEM only, at most
64 KiB each and 8 certificates; the first certificate is not a CA; an Extended Key Usage, when
present, allows `serverAuth`; each certificate is issued **and signed** by the next one (order
of a full chain); valid now (not expired, not starting more than a day ahead); an unencrypted
key the ring provider supports (RSA ≥ 2048, ECDSA P-256/P-384, Ed25519) whose public key is the
leaf's. The chain is stored re-encoded (comments and `Bag Attributes` dropped). Names not
covered and near expiry are warnings, not errors (a certificate for another name is still a
valid choice). Errors without a field: `503 backend_unavailable` (rynasd without the
certificate service), `404 not_found` (no certificate yet).

**UI (rynas-ui, a later wave)**: a "Certificate" card under System. i18n keys it needs:
`tls.title`, `tls.source.local`, `tls.source.imported`, `tls.subject`, `tls.issuer`, `tls.names`,
`tls.addresses`, `tls.valid_from`, `tls.valid_until`, `tls.days_left`, `tls.fingerprint`,
`tls.key_type`, `tls.serial`, `tls.chain`, `tls.local_ca`, `tls.download_ca`, `tls.trust_help`
(per-OS steps), `tls.import`, `tls.import.certificate`, `tls.import.private_key`,
`tls.import.hint` (full chain, server certificate first, unencrypted key), `tls.use_local`,
`tls.use_local.confirm`, `tls.warn.expires_soon`, `tls.warn.expired`,
`tls.warn.names_not_covered`, `tls.warn.chain_incomplete`, `tls.missing_names`,
`tls.reload_note` (the page reconnects on the new certificate: a browser that trusted the old
one asks again), `tls.https_port`.

Development without root:
```
cargo run -p rynasd -- --socket /tmp/x/rynasd.sock --state-dir /tmp/x/state --dry-system
#   publishes /tmp/x/state/dry-root/etc/rynas/tls/ui.{crt,key}
cargo run -p rynas-web -- --listen 127.0.0.1:8080 --rynasd-socket /tmp/x/rynasd.sock \
    --tls-listen 127.0.0.1:8443 --tls-cert /tmp/x/state/dry-root/etc/rynas/tls/ui.crt \
    --tls-key /tmp/x/state/dry-root/etc/rynas/tls/ui.key --users-file users.toml
curl --cacert /tmp/x/state/dry-root/etc/rynas/tls/ca.crt https://localhost:8443/api/v1/auth/session
```
Tests: `rynas-tls` unit tests (SANs, CA chain, re-issue rule, key/cert match, import checks),
`rynasd::tls` (store, publish modes, re-issue on a new address, import/back to local, `ip -j`
parsing), `rynas-web` `tests/https.rs` (real rustls client trusting only the generated CA on an
ephemeral port: names, Secure cookie, no HSTS, hot reload, mismatched pair ignored, redirect
rules).

Sources (2026-11-07): rustls `ResolvesServerCert` and `CertifiedKey::keys_match`
(https://docs.rs/rustls/0.23.46/rustls/server/trait.ResolvesServerCert.html), hot-reload pattern
with an in-place resolver (https://docs.rs/crate/tls-hot-reload/latest), rcgen issuer API
(https://docs.rs/rcgen/0.14.10/rcgen/), Apple TLS requirements: SAN, `serverAuth`, ≤ 825 days for
every TLS server certificate (https://support.apple.com/en-us/103769), Chrome's 398-day limit
only for publicly trusted CAs (https://chromium.googlesource.com/chromium/src/+/HEAD/net/docs/certificate_lifetimes.md),
Cockpit's self-signed fallback and renewal (https://man.archlinux.org/man/extra/cockpit/cockpit-tls.8.en),
Proxmox `pveproxy-ssl.pem` over the node certificate from the cluster CA
(https://forum.proxmox.com/threads/custom-certificates-upload.157568/), systemd chmod of existing
`StateDirectory=` (https://bugzilla.redhat.com/show_bug.cgi?id=1778384), HSTS and untrusted
certificates (https://www.rfc-editor.org/rfc/rfc6797#section-12.1).

## Behind the built-in reverse proxy (W1b)
Wave W1 put the interface behind rynas-caddy on 80/443 (`../phase2/docker-apps.md` §5.3,
D-PROXY revised 2026-11-07); W1b pays the two debts it left in rynas-web.

**Trusted proxy** (`rynas_web::conn`, request extension `conn::Client`):
- `X-Forwarded-For` is honoured **only** when the connection is plain HTTP (never `:8443`,
  which no proxy fronts), the TCP peer is loopback **and** the local address is loopback (the
  plain listener as Caddy dials it, `127.0.0.1:<port>`). From a LAN peer or over HTTPS the
  header is ignored and the client is the peer.
- The client is the **right-most untrusted** entry of every `X-Forwarded-For` field taken
  together: walked from the right, loopback entries (the proxy) skipped, the first other
  address wins; an entry that is not an address stops the walk and the peer is used (nothing
  is guessed from the client-controlled left part). Entries may carry a port or brackets;
  IPv4-mapped addresses become IPv4.
- That address feeds the login rate limit (per IP, IPv6 per /64), the failure log line
  `authentication failure for USER from IP` (fail2ban: format unchanged, the jail now covers
  80, 443, 8080 and 8443) and the lockout notification. Other per-connection logic (the
  network endpoints' local address, the web access confirmation) keeps using the socket.
- Caddy side: nothing to render. Caddy's `reverse_proxy` sets `X-Forwarded-For`,
  `X-Forwarded-Proto` and `X-Forwarded-Host` and passes `Host` through; from clients outside
  `trusted_proxies` (rynas-caddy has none: it is the edge) it replaces the incoming
  `X-Forwarded-*` values instead of appending, so the right-most entry is the address Caddy
  saw. The golden render is unchanged.
- Residual risk: another local process (a shell user, a host-network container) can reach
  `127.0.0.1:8080` too and claim any address — to dodge the per-IP limit (the per-user limit
  still applies) or to get an address banned by fail2ban. Closing it needs an upstream only
  the proxy can reach (a Unix socket checked with `SO_PEERCRED`), noted for W3 with SSO.
- **Cookie and CSRF through the proxy**: `Secure` because Caddy sends
  `X-Forwarded-Proto: https` (honoured from anyone: it can only make the cookie stricter).
  CSRF is the per-session token plus `SameSite=Strict` and JSON-only login; nothing depends
  on `Host` or `Origin`, so the interface works on any name the proxy serves, and a forged
  `Origin` changes nothing. No `Origin` allow-list is added: it would need every name of the
  NAS and gives nothing the token does not.

**Plain port on loopback** (`rynas_web::listen`, `--listen auto[:PORT]`, package default):
- `0.0.0.0:PORT` (8080) while the proxy does not front the interface; `127.0.0.1:PORT` only
  once it does **and** `:8443` listens with a certificate. With HTTPS off, not bound or without
  a certificate the plain port stays on the network: nobody is locked out.
- "Fronts": rynasd writes the names the proxy serves the interface on to
  `/run/rynas/web-access.ui` (0644) after each successful load and periodic check
  (`rynasd::web_access::UI_STATE`), and removes it in external mode, when rynas-caddy is not
  installed or the interface has no names. rynas-web reads it every 5 s.
- A move stops accepting on the old socket (open connections and event streams carry on) and
  binds the new one, sessions intact (no restart); if the new address cannot be bound the old
  one comes back and the move is retried. Caddy dials `127.0.0.1:PORT` in both states.
- An explicit address is used as it is (`127.0.0.1:8080`: closed for good; `0.0.0.0:8080`: a
  proxy on another host, which then needs `--secure-cookies` or `X-Forwarded-Proto` and gets
  no per-client rate limit).
- Upgrade: `/etc/default/rynas-web` is a conffile. Unchanged, it becomes `auto`; edited, dpkg
  asks and the kept explicit address keeps the old behaviour. An upgraded NAS without
  rynas-caddy keeps `:8080` on the network.

Tests: `rynas-web` unit tests in `conn.rs` (right-most parsing, trust conditions) and
`listen.rs`; `tests/forwarded.rs` (rate limit per real client behind the proxy, spoofed
headers from the LAN and over HTTPS ignored, Secure cookie and CSRF via the proxy with
`Host` = the interface's name, real-socket end-to-end trust, `auto` moving to loopback and
back, staying on the network without HTTPS); `rynasd` `tests/web_access.rs` (the state file
written on apply, removed in external mode and without the engine).

Sources (2026-11-07): MDN, `X-Forwarded-For`, "Selecting an IP address" (right-most, trusted
proxy list; https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Headers/X-Forwarded-For);
Caddy `reverse_proxy` "Defaults" and `trusted_proxies`
(https://caddyserver.com/docs/caddyfile/directives/reverse_proxy#defaults); Adam Pritchard,
"The perils of the 'real' client IP" (https://adam-p.ca/blog/2022/03/x-forwarded-for/).

## API v1: configuration and tasks (step 6)
Configuration lives in `rynasd` (`/var/lib/rynas/config.db`, crate `rynas-config`), its only writer;
`rynas-web` forwards these endpoints over the Unix socket with the session user in the internal
`x-rynas-user` header. Session and CSRF rules are those of step 4 (every non-GET needs `X-CSRF-Token`).

| Method | Path | Body | Response |
|---|---|---|---|
| GET | `/api/v1/config/pending` | `?detail=1` | `PendingChanges` {owner, changes: [`PendingChange` {key, staged_ms, conflict, diff_count}]}: compact by default (what the pending-changes bar reads); with `detail=1` each change also has `base`, `value` (whole documents) and `diff` (the review dialog). `no_admins: true` when the changes would leave no administrator besides `root` (a restored revision, an imported archive): the bar and the review dialog warn. Strong `ETag` (hash of the body); `If-None-Match` with the same tag → `304` without a body. API answers stay `no-store`, so the client keeps the tag and the last body itself |
| POST | `/api/v1/config/apply` | `ApplyRequest` {comment, keys?} | 202 `TaskStarted` {task_id}; 409 `nothing_pending` / `conflict` / `apply_group_split`. `keys` applies only those staged keys (the Save of a dialog, guidelines A19b), the rest stays pending; keys staged together by one operation (a snapshot job and its scheduler task, a backup job and its schedule) are applied together: selecting one of them applies the others too; a destructive staging (delete a share with its folder) is applied only without `keys` (the pending bar's full apply, after review): a `keys` apply that selects any key of it is 409 `apply_group_split`, so a dialog's Save never commits it on the side |
| POST | `/api/v1/config/discard` | — | 204 |
| GET | `/api/v1/config/revisions?limit=N` (default 50, max 500) | — | `Vec<RevisionSummary>` {id, author, ts_ms, comment, keys, restored_from?}, newest first |
| GET | `/api/v1/config/revisions/{n}` | — | `RevisionDetail` {revision, diff, files} |
| POST | `/api/v1/config/revisions/{n}/restore` | — | `StagedChanges` {staged}: a new pending changeset |
| GET | `/api/v1/config/drift` | — | `DriftReport` {checked, entries: [`DriftEntry` {path, key, status, expected_sha256, actual_sha256?}]} |
| POST | `/api/v1/config/drift/{key}/import` | — | `StagedChanges`: the system's current state staged as pending |
| POST | `/api/v1/config/drift/{key}/overwrite` | — | 202 `TaskStarted`: the applied configuration written again |
| GET | `/api/v1/system/hostname` | — | `HostnameState` {applied, pending?, running} |
| PUT | `/api/v1/system/hostname` | `HostnameConfig` {hostname} | `HostnameState` (stages a pending change; 400 `invalid_value`) |
| GET | `/api/v1/tasks?limit=N` (default 50, max 500) | — | `Vec<TaskInfo>` {id, type, user, start_ms, end_ms?, status, progress?, error?, subject? (what the task is about: a stack, a PC, a volume; 0.9.13), partial? (why an `ok` task did only part of its work: a warning, never a success; 0.9.13)}, newest first. See [tasks.md](tasks.md) |
| GET | `/api/v1/tasks/{id}` | — | `TaskInfo` |
| GET | `/api/v1/tasks/{id}/log?offset=N&limit=B` | — | `text/plain` from byte `offset`; headers `X-Rynas-Next-Offset`, `X-Rynas-Log-Complete: true\|false` |
| POST | `/api/v1/tasks/{id}/cancel` | — | 204; 409 `task_finished` |
| GET | `/api/v1/tasks/stream` | — | SSE, events `started` / `updated` / `finished`, data `TaskEvent` {kind, task}, serialized once; `resync` (data `{}`) when the client fell behind |

Model and rules:
- **Domains**: one key per domain holding a JSON document (`system.hostname`; `users` and `shares`
  since step 8), each with an `Applier` (validate/normalize, render with minijinja templates,
  check rendered files, reload, health check, import from the system). A key never applied shows
  what the system has (import).
- **Changesets are per user** (owner = user name, they survive logout and restarts). Each staged
  key remembers its base value; if the applied value changes in the meantime (another user applied),
  the change shows `conflict: true` and apply answers 409 `conflict` until it is discarded and staged
  again. Staging the current value drops the change.
- **Apply** runs as task `config.apply`, one at a time: render → `<file>.rynas-new` candidates →
  validation hooks (e.g. `testparm -s`) → copy of the replaced files to `backup/<rev>/files/` +
  atomic rename (fsync) → reload (systemd `ReloadOrRestartUnit` over D-Bus, `hostnamectl`) →
  health check → commit of the revision. Any failure restores the previous files and reloads the
  previous values; cancellation is honoured until the files are replaced. Files whose content does
  not change are not rewritten.
- **Revisions**: author, time, comment, semantic diff per key (`key.field`, `key.list[name].field`),
  full snapshot; ids never reused; retention 200 revisions or 365 days, the latest always kept.
  Restore stages a new changeset: history is never rewritten.
- **Anti-drift**: whole files carry `# Managed by rynas — do not edit (sha256:…)` as first line
  (files rewritten by other tools, like `/etc/hostname`, go without it); shared files get a
  `# BEGIN rynas <id> … # END rynas <id>` block (e.g. the `127.0.1.1` line of `/etc/hosts`; edits
  outside the block are not drift). The hash of the generated content is stored per file.
- **After an update of rynas** (`Config::refresh_rendered`, once per version at rynasd's start, the version that last checked kept in `meta.rendered_by`): each applied key is rendered again; when the new build renders its files differently (a new template line, a fixed default) the applied value is written again through the drift-overwrite pipeline (checks, reload, health, rollback; no revision), like a package postinst redeploying its configuration (openmediavault's `omv-salt deploy`, TrueNAS regenerating `/etc` from its database). A key with a file changed or removed by hand is never rewritten: the drift report shows it. A failed rewrite keeps the old files and raises `system.config_refresh_failed`.
- **Tasks** (crate `rynas-tasks`): id `UPID:<node>:<pid>:<seq>:<start>:<type>:<user>:` (hex),
  status `queued|running|ok|error|cancelled`, log `/var/lib/rynas/tasks/<id>.log` capped at 1 MiB
  (ends with `TASK OK`, `TASK ERROR: …` or `TASK CANCELLED`), 4 concurrent (`--max-tasks`), 32
  queued (then 409 `busy`), history of 500 tasks / 30 days, tasks interrupted by a restart are
  marked failed. External commands: argv only (no shell), own process group, timeout, SIGTERM then
  SIGKILL to the group on timeout or cancel, output copied to the task log.
- **Errors**: `invalid_value` 400, `not_found` 404, `nothing_pending` / `conflict` / `busy` /
  `task_finished` 409, `backend_unavailable` 503 (rynasd down).

Backup of the configuration (CLI of rynasd, `.rynasbak` = tar + zstd with `manifest.json`,
`config.db` copied with the SQLite backup API, optional `secrets.age` encrypted with an age
passphrase; without a passphrase the archive has no secrets):
```
rynasd export --out nas.rynasbak [--passphrase-file pass.txt]
rynasd import nas.rynasbak [--passphrase-file pass.txt] --owner alice [--restore-secrets] [--restore-notifications]
```
Import never applies: it stages the archive's values as `alice`'s pending changeset; when
the archive adds, changes or removes root user tasks, `alice` must be an administrator
(`--admin-group`), otherwise nothing is staged.
Contents (`crates/rynasd/src/backup.rs`): `config.db` (every domain, including the scheduler's
task definitions with their scripts and the snapshot jobs), `notify.db` (targets, rules,
silences, event history; SQLite backup API, `manifest.databases`) and, with a passphrase, the
secrets: TOTP files and the notification key `notify/secret.key` (it seals the targets'
passwords inside `notify.db`). Left out on purpose: `scheduler.db` (run history with up to
256 KiB of output per run: bulky, machine-specific, rebuilt by the next runs), task logs,
generated files, snapshots. `--restore-secrets` writes TOTP files that do not exist yet;
`--restore-notifications` (rynasd stopped: the engine keeps its key in memory) replaces
`notify.db` through the SQLite backup API and the key when the archive has it, keeping the
replaced files as `*.before-import-<ms>`; without the key (no passphrase) the targets come
back but their secrets must be entered again.

Development: `rynasd --dry-system` never touches the host: managed files go below
`<state-dir>/dry-root` (seeded with copies of `/etc/hostname` and `/etc/hosts`, or `--config-root`),
the hostname and unit reloads are only logged. SQLite is the system `libsqlite3` (Debian security
updates; build dependency `libsqlite3-dev`), zstd likewise (`libzstd-dev`).
## API v1: storage (step 7, read side and planning)
Served by `rynasd` (root: smartctl, mdadm and btrfs need it) through the internal socket
(`/v1/storage/...`, see `crates/rynas-auth/src/ipc.rs`) and exposed by `rynas-web` with a session.
Types in `rynas_api_types::storage`. Nothing here changes the system: plans only list commands.

| Method | Path | Body | Response |
|---|---|---|---|
| GET | `/api/v1/storage/disks` | — | `Vec<DiskSummary>`: model, serial, WWN, size, kind (hdd/ssd/nvme), transport, bay, power state, temperature, health verdict with reasons, `used_by` (English) and `usage` (`DiskUse`, tagged by `kind`: boot_flash, swap, md_array {array, level}, md_member {array?}, luks_locked, luks_unlocked {name}, lvm {name}, filesystem {fs, label?, path?}, mounted {path}, partitions {count}, foreign_btrfs {label?, uuid, device}, other {text}; an unknown kind reads as `unknown`, named by the `used_by` entry at its position: what clients translate), `in_use`, `system`, `contents` (`DiskContent` {device, fstype, label?}: the signatures on the disk and its partitions from lsblk, nothing mounted), SMR |
| GET | `/api/v1/storage/disks/{name}` | — | `DiskDetail`: summary + `SmartInfo` (ATA attributes, NVMe health log, self-test log with `kind_code`/`status_code` next to smartctl's words, life left, bytes written) + `SettingCheck` list (recommended vs current) + partitions |
| GET | `/api/v1/storage/arrays` | — | `Vec<MdArray>`: level, members with role (active/spare/faulty/rebuilding), state with `state_flags` (`MdStateFlag` codes, a parenthesized qualifier such as `DELAYED` is a flag of its own, `other` for a word without one) and `state_words` (mdadm's word for each), health, sync progress, bitmap, chunk, events, mismatch count |
| GET | `/api/v1/storage/filesystems` | — | `Vec<BtrfsFilesystem>`: devices with error counters, usage and profiles, compression, mount options, quota mode, scrub status, subvolumes |
| GET | `/api/v1/storage/tree` | — | `StorageTree`: per volume the layers filesystem → (LUKS) → md → partitions → disks, subvolumes, locked LUKS containers, unused disks. A filesystem nothing mounts that sits right on a disk or partition (no md, LVM or LUKS under it) and is not recorded in `storage.volumes` is not a volume: its usage is unknown, and its drive stays free with what it holds ("Holds btrfs “data”"), offered by Create volume and counted in "Drives available". The Storage overview shows a volume that is not mounted (an md volume left unmounted, a btrfs missing devices) as "Not mounted", without usage figures |
| POST | `/api/v1/storage/plan/volume` | `VolumePlanRequest` {disks, level, encrypt, compress, label} | `StoragePlan` |
| POST | `/api/v1/storage/plan/grow` | `GrowPlanRequest` {array, disks, level?} | `StoragePlan` |
| POST | `/api/v1/storage/plan/replace` | `ReplacePlanRequest` {array, old, new_disk} | `StoragePlan` |
| POST | `/api/v1/storage/plan/complete` | `CompletePlanRequest` {volume} | `StoragePlan`: what an interrupted growth left (`VolumeTree.pending`) |
| POST | `/api/v1/storage/plan/scrub` | `ScrubPlanRequest` {filesystem, md_check} | `StoragePlan` |

Drives a new volume, a grow or a replace may take: not `in_use` (mounted, an assembled array, an
open LUKS mapping, swap), not `system`, not removable. `system` is the disk of the root, `/usr`,
`/boot` or `/boot/efi`, and the machine's own boot flash: a disk whose USB device has the ids of
`rynas_api_types::storage::BOOT_FLASH_USB_IDS` (`f400:f400`, the same on every unit of that
vendor, so it applies without a hardware module) or of a detected module
(`Module::system_disk_usb_ids`, e.g. a QNAP model's flash), read from sysfs above
`/sys/block/<disk>/device`; `used_by` then starts with "boot flash". The planners refuse a
`system` disk (`system_disk`) whatever the page sends, also when lsblk shows nothing mounted on
it. Leftovers on a free drive (a file system, LUKS, an md or LVM member, bare partitions) stay
allowed, because old disks are reused: `contents` names them, the drive list shows them ("Holds
btrfs “data”") and each such chosen drive needs its own tick ("I know sdd holds … and everything
on it will be erased") before the plan is asked for, in Create volume, Grow and Replace. The same
boot flash ids keep the drive out of the removable drives (never listed, mounted or powered off).

`StoragePlan`: `valid`, `errors`, `warnings`, `raw_bytes`, `usable_bytes`, `fault_tolerance`,
`wasted_bytes`, `summary`, ordered `steps` (`command` with argv and an optional named stdin secret,
`write_sysfs`, `config` entries owned by rynas-config, `wait`), each step listing the devices it
destroys (`best_effort: true`: a failure is a warning in the task log and the plan goes on, e.g.
clearing a replaced disk; a disk erased that is not one of the request's new disks is checked by
serial, WWN and size before each step). A `wait` condition `<sysfs attr> == <value>` may end with
`, degraded <= N`: the md tier may keep N empty slots (another disk still missing). `errors` and `warnings` are English (logs, CLI); the UI translates their coded twins,
same order: `issues` (`PlanIssue {code, field?, subject?}`) and `warning_items`
(`PlanWarning {code, args}`). Each step carries `kind` (`PlanStepKind`) and `args` next to its
English `description`. `PlanArgs` = `subject?`, `other?`, `items[]`, `size_bytes?`, `count?`,
`level?`; unknown codes parse as `other` (the UI then shows the English text). Errors: 401 without session, 403 `csrf` on POST without the header, 400 `bad_request`,
404 `not_found` (unknown disk), 503 `backend_unavailable` when rynasd is down, 504 `timeout`
when it does not answer in time, 502 `bad_gateway` for an answer rynas-web cannot read. `GET /api/v1/storage`
(unprivileged overview) is unchanged.

Rules:
- **Never wake a disk**: power state from ATA CHECK POWER MODE (`hdparm -C` semantics); smartctl
  always with `-n standby`; SMART read at most every 10 minutes per disk, on demand only;
  `mdadm --detail` and the btrfs usage/subvolume walk (60 s cache) are skipped while a disk below is
  in standby and the last answer is returned with `stale: true`; `btrfs filesystem show --mounted`
  (no device scan). Reading SMART resets the idle timer of some drives: it never runs in the
  background.
- **Verdict** (rynas, not just the drive's PASSED): critical = SMART failed, attribute failing now,
  ≥100 reallocated or ≥10 pending sectors, failed last self-test, NVMe spare at threshold, reliability
  or read-only bits, endurance used up; warning = reallocated/pending/uncorrectable/command timeouts,
  NVMe media errors, ≤20% life left, temperature above the per-type limit; info = CRC errors (cable),
  load cycles, age.
- **Volume layout** (planner): GPT partition per disk (128 MiB left free) → md 1.2 with internal
  bitmap ("single" = one-disk RAID1, so a mirror can be added) → optional LUKS2 (`--sector-size 4096
  --pbkdf argon2id --pbkdf-memory 262144`, recovery key, header backup, `noauto` in crypttab) →
  btrfs `-d single -m dup` mounted at `/<label>` with `noatime,compress=zstd:1`, subvolumes
  `.snapshots` and `@rynas-cache` (`chattr +C`). Secrets travel on stdin, never in argv.
- The list views (disks, arrays, filesystems), the tree and the planners share one inventory
  snapshot for 5 s; a refresh runs at most once at a time (waiters queue on an async lock, not
  on threads). A disk detail (SMART) runs outside that lock.
- External commands go through `rynas_storage::host::Host`, i.e. the one runner
  `rynas_tasks::cmd::Cmd`: argv only, timeout with the process group killed, `LC_ALL=C`, clean
  environment, output capped at 1 MiB. Parsers are pure and tested on fixtures (`crates/rynas-storage/tests/fixtures`).

## API v1: storage, write side (step 7)
Served by `rynasd` (`crates/rynasd/src/storage_ops.rs`, execution in `rynas_storage::exec`),
forwarded unchanged by `rynas-web` with the session user; session and CSRF rules of step 4.
Every system change is a task (202 `TaskStarted`, log, progress, cancel); settings are staged
like every configuration key (A19). Types in `rynas_api_types::storage`.

| Method | Path | Body | Response |
|---|---|---|---|
| POST | `/api/v1/storage/volumes` | `VolumeCreateRequest` {disks, level, encrypt, compress, label, confirm, serials, passphrase?, dry_run} | 202 (task `storage.volume-create`); 200 `StoragePlan` with `dry_run` |
| POST | `/api/v1/storage/volumes/{name}/grow` | `VolumeGrowRequest` {disks, level?, confirm, serials, passphrase?, dry_run} | 202 (`storage.volume-grow`) / 200 |
| POST | `/api/v1/storage/volumes/{name}/replace` | `VolumeReplaceRequest` {old, new_disk, confirm, serials, dry_run} | 202 (`storage.volume-replace`) / 200 |
| POST | `/api/v1/storage/volumes/{name}/complete` | `VolumeCompleteRequest` {passphrase?, dry_run} | 202 (`storage.volume-complete`) / 200 |
| POST | `/api/v1/storage/volumes/{name}/scrub` | `VolumeScrubRequest` {action: start\|stop, md_check, dry_run} | 202 (`storage.scrub`, `storage.scrub-stop`) / 200 |
| POST | `/api/v1/storage/volumes/{name}/unlock` | `UnlockRequest` {passphrase} (passphrase or recovery key) | 202 (`storage.unlock`) |
| POST | `/api/v1/storage/volumes/{name}/lock` | — | 202 (`storage.lock`) |
| POST | `/api/v1/storage/volumes/{name}/reveal-recovery-key` | — | `RecoveryKey` {key}, once; then 404 |
| POST | `/api/v1/storage/volumes/{name}/new-recovery-key` | `UnlockRequest` {passphrase} (passphrase or present recovery key) | 202 (`storage.recovery-key`); the old key stops working, the new one waits in `reveal-recovery-key`, a new header backup in `luks-header` |
| GET | `/api/v1/storage/unfinished` | — | `UnfinishedVolume[]` {label, disks, missing, started_ms}: creations that stopped half way and left something on their disks |
| POST | `/api/v1/storage/unfinished/{name}/clean` | `UnfinishedCleanRequest` {confirm, serials, dry_run} | 202 (`storage.volume-clean`) / 200 `StoragePlan` (dry run) |
| GET / DELETE | `/api/v1/storage/volumes/{name}/luks-header` | — | `application/octet-stream` (attachment) / 204 |
| GET / PUT | `/api/v1/storage/volumes/{name}/settings` | `VolumeSettings` {stripe_cache_size?} | `VolumeSettingsState` {applied, pending?, proposed_stripe_cache_size?, proposed_memory_bytes?, current_stripe_cache_size?} (PUT stages `storage.disks`) |
| GET / POST | `/api/v1/storage/volumes/{name}/subvolumes` | `SubvolumeCreateRequest` {name, compression, readonly} | `Vec<SubvolumeInfo>` / 202 (`storage.subvolume-create`) |
| PUT / DELETE | `/api/v1/storage/volumes/{name}/subvolumes/{sub}?confirm={sub}` | `SubvolumeSettings` {compression, readonly} | 202 (`storage.subvolume-settings`, `storage.subvolume-delete`) |
| GET / PUT | `/api/v1/storage/disks/{name}/settings` | `DiskSettings` {scheduler?, read_ahead_kb?, apm?, standby_s?} | `DiskSettingsState` {defaults, applied?, pending?, effective, current_*} (PUT stages `storage.disks`) |
| POST | `/api/v1/storage/btrfs/{uuid}/mount-degraded` | `BtrfsRepairRequest` {confirm, dry_run} | 202 (`storage.btrfs-mount-degraded`) / 200; 409 for a split brain (`../phase2/btrfs-degraded.md`) |
| POST | `/api/v1/storage/btrfs/{uuid}/replace` | `BtrfsReplaceRequest` {devid, new_disk, confirm, serials, dry_run} | 202 (`storage.btrfs-replace`) / 200 |
| POST | `/api/v1/storage/btrfs/{uuid}/remove-missing` | `BtrfsRepairRequest` {confirm, dry_run} | 202 (`storage.btrfs-remove-missing`) / 200 |
| POST | `/api/v1/storage/btrfs/{uuid}/convert` | `BtrfsRepairRequest` {dry_run} | 202 (`storage.btrfs-convert`) / 200 |
| POST | `/api/v1/storage/btrfs/{uuid}/reset-errors` | — | 202 (`storage.btrfs-reset-errors`): `btrfs device stats -z` on every device of the mounted filesystem (the old values stay in the task log), after checking with `findmnt` that the mount point still holds that filesystem; reserves the volume; 409 while a device is missing; administrators only, rynasd checks too |
| GET / PUT | `/api/v1/storage/btrfs/{uuid}/settings` | `BtrfsSettings` {auto_degraded} | `BtrfsSettingsState` {applied, pending?} (PUT stages `storage.disks`: `btrfs_manual`) |
| POST | `/api/v1/shares` | `Share` with `subvolume` {volume, compression} and an empty `path` | as before: the share is staged with path `/<volume>/<name>`, its subvolume is created by the apply |

Grow and replace: `serials` lists every disk the plan erases (step `destroys` naming a whole
disk), not only the new ones: the old disk a replace clears at the end, a leftover disk of a
flexible volume a growth reuses. A disk without a serial is named by its kernel name.

Rules:
- **Checked at once, then again by the task** (fresh inventory, the plan must still be the
  same): a valid plan (400 `invalid_value` with the planner's errors: disk in use, system
  disk, too small, unknown...); the **typed confirmation** for destructive requests: `confirm`
  = the volume label and `serials` = the serial numbers of exactly the disks to erase (a disk
  without serial, e.g. a virtual disk, is named by its kernel name), else 400
  `confirmation_required`; the kernel's own word that every disk and partition is free
  (`open(O_EXCL)` fails while mounted in any namespace, in an assembled array, an open dm
  mapping or swap: 409 `conflict`); no other running operation on the same disks or volume
  (409 `busy`). `dry_run` answers the validated plan without a task.
- **Secrets**: the passphrase (8-512 characters) travels on standard input only, never in
  argv or a log (task log lines show argv; outputs carrying a secret are not logged). The
  recovery key (`systemd-cryptenroll --recovery-key`) is kept in rynasd's memory for one hour
  and handed out once; the LUKS header backup waits in `/run/rynas/luks-header-<label>.img`
  (tmpfs, 0400) for its download and DELETE.
- **Create**: the planner's steps in order, with rollback while it is safe: a failing step
  (or a cancel) undoes everything done so far in reverse — unmount, configuration entries
  removed (a new revision), LUKS closed, header backup removed, array stopped and member
  superblocks zeroed, partitions removed — and the task error is the report ("step 7/13
  (Create the btrfs filesystem) failed: …; rolled back: stopped /dev/md/x and cleared its
  member superblocks, removed the partitions of /dev/sdb"; steps that could not be undone are
  listed as "NOT rolled back, check by hand"). The volume is mounted by systemd from fstab
  (`systemctl start <unit>.mount`, plain `mount` when systemd is not PID 1), never in
  rynasd's private mount namespace.
- **Grow / replace**: before the first step that touches the array a failure removes the
  partitions written on the new disks; after it nothing is undone (the kernel owns the
  reshape/rebuild) and the report says so. Waits follow `sync_action`/`degraded`/
  `sync_completed` in sysfs with progress; cancelling stops the wait, not the md operation.
  A growth cut short (power, a restart of rynasd, a cancel) goes on in the kernel, but nothing
  grows LUKS and btrfs or turns the bitmap back on after it: `VolumeTree.pending` says what is
  left, read from the sizes (`plan::classic_pending`; `FlexLayout.pending` for a flexible RAID),
  and the volume page offers to complete it. Empty while an operation works on the volume.
- **Scrub**: `btrfs scrub start -B -d` then the md `check` with its `mismatch_cnt` in the
  log; cancel or stop runs `btrfs scrub cancel` and writes `idle` to `sync_action`. While the
  scrub command runs, `btrfs scrub status --raw` is read every 4 s (not logged) and the bytes
  scrubbed become the task's progress inside the scrub's step. `ScrubStatus` carries the start
  as `started_ms` (btrfs prints it in the system zone), the errors by kind (`error_kinds`:
  `read`, `csum`, `verify`, `super`) and the corrected/uncorrectable counts; the UI shows
  errors that were all corrected as a warning, uncorrectable ones as an error.
- **Device error counters** (`btrfs device stats`): kept on disk by btrfs until reset. Any
  counter above zero makes the volume a warning (`inventory::device_verdict`), also after a
  clean scrub: the scrub proves the data good again, not the device. The reset
  (`reset-errors`, confirmed in the UI) is the acknowledgement, as "Mark as seen" is for SMART
  counters that cannot be reset.
- **Unlock/lock**: `cryptsetup open --key-file -` (exit 2 → "wrong passphrase or recovery
  key"), the mount unit (units that need the mount follow), `systemctl
  try-reload-or-restart smbd nfs-server`; lock stops the mount unit, unmounts the folders of
  the volume bound elsewhere (the users' `Photos` of the Photos plugin and of the photo apps)
  and closes LUKS. Refused before anything is touched while a container or a unit holds a copy
  of the mount of its own (named in the error); when something else keeps it in use the volume
  is mounted again. Only volumes with a `storage.volumes` record (an fstab entry) can be
  unlocked.
- **Configuration** (rynas-config, revisions, drift, rollback like every key):
  `storage.volumes` (`StorageVolumes` {volumes: [`VolumeRecord`]}, written only by
  operations through `Config::apply_value`) → `# BEGIN rynas storage` blocks in `/etc/fstab`
  (`UUID=… /<label> btrfs noatime,compress=zstd:1,nofail[,noauto] 0 0`), `/etc/crypttab`
  (`rynas-<label> UUID=… none luks,noauto`) and `/etc/mdadm/mdadm.conf`
  (`ARRAY /dev/md/<label> metadata=1.2 UUID=…`), then `systemctl daemon-reload`;
  `storage.disks` (`StorageTuning` {disks: [{serial, …DiskSettings}], arrays: [{md_uuid,
  stripe_cache_size}]}) → `/etc/udev/rules.d/69-rynas-storage.rules`: per type HDD
  `mq-deadline`/2048 KiB, SSD `mq-deadline`/256, NVMe `none`/128, per-disk overrides matched by
  `ID_SERIAL_SHORT` (APM and spin-down through `RUN+="/usr/sbin/hdparm -q -B … -S …"`, HDDs
  only), md `stripe_cache_size` per array only when chosen (proposal: largest power of two
  ≤ 8192 within 2% of RAM); checked with `udevadm verify`, then `udevadm control --reload` and
  a `change` trigger of the disks.
- **Host-driven spin-down** (`rynasd::disk_standby`, not under `--dry-system`): drives with
  Extended Power Conditions ignore the `hdparm -S` timer, and periodic temperature reads reset
  it on many models, so rynasd also spins disks down itself. Every 30 s it reads
  `/proc/diskstats` (below `--hw-root`, like sysfs and `/run/udev/data`); a whole `sd*` disk
  that is rotational and sits behind an ATA port (USB flash drives and boot DOMs that report
  rotational are left alone) and has had no completed read or write for its delay gets ATA
  CHECK POWER MODE, then STANDBY IMMEDIATE (`hdparm -y`) only when it is awake. The delay is
  the disk's `standby_s` resolved as for the udev rules (type default, then the override by
  `ID_SERIAL_SHORT`; 0 = never), else the hardware module's default (`Module::disk_standby_s`,
  the Synology module's `disk_standby_minutes`); only applied values are read. A disk running
  a SMART self-test is skipped (STANDBY IMMEDIATE would abort it and a long test makes no block
  I/O): a long test the scheduler started and still follows (its disk claim), else the drive's
  "Self-test execution status" from `smartctl -n standby -c`. After each attempt the idle timer
  starts again. A spin-down is logged at info, failures at debug.
- **Subvolumes**: names `[A-Za-z0-9][A-Za-z0-9._-]{0,63}` (`.snapshots`, `@rynas-cache` are
  never touched); compression off = property `compression none`; read-only = `ro true`;
  DELETE refuses a subvolume a share uses (409) and a non-empty one without
  `confirm=<sub>` (400 `confirmation_required`).
- `rynasd.service` gains `CAP_SYS_ADMIN CAP_SYS_RAWIO CAP_MKNOD CAP_IPC_LOCK`; the package
  recommends mdadm, btrfs-progs, cryptsetup-bin, systemd-cryptsetup, gdisk, hdparm,
  smartmontools.

Real check: `packaging/test-storage.sh` (privileged Debian 13 container with the host's
`/dev`, rynasd with the test-only `--storage-loop-disks`, loop files only): through the
public API a RAID1 volume, subvolumes, scrub with md check, hot replace of a member, an
encrypted RAID1 (recovery key once, header backup checked with `cryptsetup isLuks`), lock,
wrong passphrase, unlock with the recovery key, refusals and a failing mkfs rolled back;
verified with mdadm, btrfs, cryptsetup, lsblk, findmnt and `/etc`. It runs without systemd
(mounts through the `mount` fallback): the systemd mount-unit path is covered by the unit
tests only.

## API v1: users, groups, shares, SMB and NFS (step 8)
Crate `rynas-services`, three configuration domains of `rynas-config` applied by `rynasd`:
`homes` (order 5: the folder of per-user home links and the default volume's homes folder), `users` (order 10) and `shares`
(order 20: its ACLs name the users, so a changeset that touches both creates the users first
and rolls back in reverse). Writes **stage** a pending change of the
session user (`POST /api/v1/config/apply` applies it, as for every key); reads show the staged value
if the user has one, else the applied value (or, for `users`, what the system has when rynas never
applied it), next to the system state. Session, CSRF and error rules are those of steps 4 and 6.

| Method | Path | Body | Response |
|---|---|---|---|
| GET | `/api/v1/users` | — | `Vec<UserView>` {user: `LocalUser`, status: `UserStatus` {managed, on_system, in_samba?, needs_password, pending?, badges}}; users created outside rynas included (`managed: false`, badge `unmanaged`) |
| POST | `/api/v1/users` | `LocalUser` (uid 0: one past the highest id in use in 1000–59999 (as useradd), the lowest free one only when the top is taken; retired ids (`retired_ids`: an account's id before an id change, a deleted account's id) count as in use; `home_volume`: empty = the default volume while user homes are on, else `/home`; `system` = `/home/<name>`; a mount point = that volume, service on) | 201 `UserView`; 409 `already_exists`; 400 `invalid_value` on `home_volume` (service off, not a volume that can hold homes) |
| GET/PUT | `/api/v1/users/{name}` | `LocalUser` (name, uid, home and home_volume cannot change: 400 `invalid_value` on `home`/`home_volume`; your own account: 409 `self_lockout` with `field` `disabled`, `expires` (today or earlier) or `admin` (off while no other admin group makes you an administrator)) | `UserView` |
| DELETE | `/api/v1/users/{name}?remove_home=true&confirm={name}` | — | `StagedChanges` (the user leaves the share matrices in the same changeset; its uid is retired, `new_id` 0, so no new account gets it while its files still carry it; the same for a deleted group's gid); 400 `confirmation_required` without `confirm`; 409 `conflict` while a home move of the user waits for confirmation |
| POST | `/api/v1/users/{name}/password` | `PasswordRequest` {password} | 202 `TaskStarted` (task `user.password`; once done the user's trusted browsers are forgotten); 409 `not_applied` while the user is only staged |
| POST | `/api/v1/users/adopt`, `/api/v1/groups/adopt` | `AdoptRequest` {names; empty = all} | 200 `StagedChanges`: accounts of the system (1000–59999) not in the configuration staged as they are; 400 for a name that is not one. `PUT` of such an account adopts it too |
| POST | `/api/v1/ids/plan` | `IdRemapRequest` {kind, name, new_id \| from_id, paths, acls} | 200 `IdRemapPlan` {from, to, change, roots, paths, allowed, blockers, scan: `RemapCounts`}: guards and a dry run of at most 5 s (`scan.partial`) |
| POST | `/api/v1/ids/remap` | `IdRemapRequest` (+ `expected` for progress) | 202 `TaskStarted` (task `ids.remap`: `new_id` changes the account first, then the files follow; `from_id` only files); 409 when blocked |
| GET/POST | `/api/v1/groups` | `GroupRequest` {name, gid?, description, members?} | `Vec<GroupView>` / 201 `GroupView` |
| GET/PUT/DELETE | `/api/v1/groups/{name}` | `GroupRequest` (`members` rewrites the users' `groups`) | `GroupView` / `StagedChanges` |
| GET/PUT | `/api/v1/services/smb` | `SmbSettings` | `SmbState` {settings, pending, running} |
| POST | `/api/v1/services/smb/recycle-cleanup?share=&days=` | — | 202 `TaskStarted` (task `smb.recycle-cleanup`) |
| GET/PUT | `/api/v1/services/nfs` | `NfsSettings` | `NfsState` {settings, pending, running} |
| GET/PUT | `/api/v1/services/homes` | `HomesSettings` {enabled, volume, smb: `SmbHomes` {enabled, recycle}} (stages the `homes` key and `shares.smb.homes` together; the `[homes]` share goes off with the service) | `HomesState` {settings, pending, active, link, folder, subvolume, volumes [`HomesVolume` {path, label?, fs_type, size_bytes, avail_bytes}], homes [`UserHome` {user, uid, home, location volume/system/other/missing, folder, volume?, subvolume, moved?}]}; 400 `invalid_value` (`volume`: not mounted, system path, filesystem without POSIX ACLs). `volume` is the default for new users: changing it moves no home |
| POST | `/api/v1/services/homes/move/plan` | `HomeMoveRequest` {users, to} (`to`: a volume's mount point, `system` for `/home/<user>`, empty for the default volume; `users` empty: every local user whose home exists, is not there yet and has no move waiting) | `Vec<HomeMovePlan>` {user, from, source, to, location, target, subvolume, size_bytes, size_partial, avail_bytes, ssh_keys, allowed, blockers [{code, detail}]} (no side effect); codes `service_off` (volume destinations only), `not_local`, `already_moved` (already there), `source_missing`, `source_not_plain`, `target_exists`, `target_invalid`, `processes`, `smb_sessions`, `share_inside`, `no_space`, `no_rsync`, `move_waiting` |
| POST | `/api/v1/services/homes/move` | `HomeMoveRequest` | 202 `TaskStarted` (task `homes.move`: the homes that can move, one after the other; the others are logged as skipped and fail the task); 409 `conflict` when none can. One home task (move, finish, undo) works at a time: another one waits for its turn in its own task (its log says so) and plans again then; a finish or undo whose move was ended meanwhile does nothing and fails |
| POST | `/api/v1/services/homes/move/{user}/finish` | — | 202 `TaskStarted` (task `homes.move-finish`: the kept old folder is deleted); 404 without a move waiting |
| POST | `/api/v1/services/homes/move/{user}/undo` | — | 202 `TaskStarted` (task `homes.move-undo`: old folder back, its link and passwd home back, the copy kept aside next to it as `.<user>.undone-<ms>`); 404, 409 `conflict` while the user has processes or SMB sessions |
| GET/POST | `/api/v1/shares` | `Share` | `Vec<ShareView>` {share, status: {pending?, path_ok, fs_type, subvolume, warnings, warning_items [{code, args}]}} / 201 `ShareView` |
| GET/PUT/DELETE | `/api/v1/shares/{name}` | `Share` (name cannot change; a new path gets a new fsid). DELETE `?remove_folder=true&confirm={name}` also stages the deletion of the folder (with its snapshots and recycle bin, at the end of the apply) and of its snapshot jobs and their scheduler tasks | `ShareView` / `StagedChanges`; 400 `confirmation_required`, 409 `conflict` when the plan forbids it |
| POST | `/api/v1/shares/plan/delete` | `ShareDeletePlanRequest` {share} | `FolderDeletePlan` {path, share?, subvolume, size_bytes, size_partial, snapshots, recycle_bin, usages [{kind, name}], allowed, blockers} (no side effect) |
| GET | `/api/v1/folders?sizes=` | — | `Vec<UnsharedFolder>` {volume, name, path, subvolume, size_bytes?, size_partial, size_at_ms?, size_standby, snapshots, removed_at_ms?, previous?}: top-level folders of the rynas volumes no share uses. Without `sizes` only the sizes already known (quick, nothing read); `sizes=true` measures the unknown ones and those older than 1 h (btrfs quota group of a subvolume when quotas are on, else a walk of 0.5 s per folder, 3 s in all), never on a volume with a disk in standby (`size_standby`, last known size kept); sizes are cleared by every apply of `shares` and every folder deletion. A volume with a disk in standby is not read, for either list: its folders and snapshot counts come from its last listing (forgotten by every apply of `shares` and every folder deletion; read once when none is known) |
| GET | `/api/v1/share-sizes` | — | `ShareSizes` {shares: [{name, path, volume?, bytes?, partial, exact, at_ms?, standby, measuring}], measuring}: each share's folder size, answered at once from the cache; unknown or old sizes (walk 1 h, btrfs quota group 1 min) are queued and measured by one background thread at idle IO priority (quota group of a subvolume when quotas are on and consistent, else a walk in slices of 60 s that resumes where it stopped, the folder going to the back of the queue after each slice so no share starves the others; `partial` ("at least") only while a walk without an earlier complete size is still going, or when the walk had to leave folders out over its bound of 100 000 pending folders; a file with several hard links is counted once, up to 200 000 such files), never on a filesystem with a disk in standby (`standby`, last size kept); an encrypted folder is measured on its ciphertext; folders not created yet are left out; the client asks again while `measuring`. Sizes survive applies |
| POST | `/api/v1/folders/plan/delete` | `FolderRef` {volume, name} | `FolderDeletePlan` |
| DELETE | `/api/v1/folders/{volume}/{name}?confirm={name}` | — | 202 `TaskStarted` (task `shares.folder-delete`: snapshots, folder, recycle bin); 400 `confirmation_required`, 409 `conflict` |
| POST | `/api/v1/shares/{name}/nocow` | `ShareNocowRequest` {enabled} | 202 `TaskStarted` (task `shares.nocow`: `chattr +C`/`-C` on the folder of the **applied** share); 404 before the apply, 409 `folder_not_empty` (on, folder holds files), 409 `conflict` (not btrfs, symbolic link, missing). See "No copy-on-write folders" below |
| GET | `/api/v1/shares/{name}/effective?principal=alice` (or `@group`) | — | `EffectivePermission` {access none/ro/rw/deny, sources [{kind, name, access, decisive}], explanation} |
| GET | `/api/v1/config/drift` | — | `DriftReport` gains `state: Vec<StateDrift>` {key, object, kind, detail}: `unmanaged`, `missing`, `mismatch`, `missing_in_samba`, `missing_in_passwd` |

Users and groups (`users` key, `UsersConfig` {users, groups, remove_homes}):
- Real Linux accounts, uid/gid 1000–59999, primary group `users`; names of system accounts
  (`root`, `sudo`, `staff`, `rynas-*`...) are refused. Home: `/srv/rynas/homes/<name>` for a home
  on a volume (`home_volume`, the default volume while the user homes service is on; created by
  rynas with its link before `useradd -M`: a btrfs subvolume, mode 0700, `/etc/skel` only for
  shell users), else `/home/<name>` (`useradd -m`, mode 0700), also while the service is on. See
  "User homes" below.
  Reconcile compares the wanted accounts with `/etc/passwd`/`/etc/group` and runs `groupadd`,
  `useradd`, `usermod` (full name, shell, expiry), `gpasswd -a/-d`, `pdbedit -x`/`-c [D]`, `userdel
  [-r]`, `groupdel` (argv only, behind the `Accounts` trait; `MemoryAccounts` for tests and
  `--dry-system`). Only accounts of the configuration are touched, deletions only for those of the
  previous value; memberships only among the groups rynas manages (`sudo`, `docker`... stay).
  A deleted user's Samba account goes after `userdel` (a failed userdel, e.g. a user with an
  open SMB session, keeps it; a failed `pdbedit -x` is only logged, the drift check reports it).
- `admin` = member of `rynas-admin` (role mapping unchanged: `rynas-admin`/`sudo`); `shell`:
  `none` (`/usr/sbin/nologin`, default), `sftp` (group `rynas-sftp`), `shell` (`/bin/bash`, group
  `rynas-ssh`; an existing login shell such as zsh is kept). The sshd side (`AllowGroups`,
  SFTP only for `rynas-sftp`) is the SSH service, `../phase2/ssh.md` (D-SSH); chroot is open.
- `disabled`: shadow expiry day 1 plus Samba flag `D` (smbd answers `NT_STATUS_ACCOUNT_DISABLED`);
  `expires` = shadow expiry date; `obey pam restrictions = yes` applies both to SMB.
- **Password** (never stored, never in a log or in `config.db`): one transaction in task
  `user.password`: `chpasswd -c YESCRYPT` (stdin), then `pdbedit -a -t` (new Samba account) or
  `smbpasswd -s` (existing one), password on stdin; if the Samba step fails the previous shadow
  hash is restored with `chpasswd -e`. Rules for now: 8–256 characters, no control characters, not
  the user name. Users with SMB access and no Samba account (created before, or outside rynas) show
  `needs_password` and drift `missing_in_samba`.
- Rollback of a failed apply reconciles back to the previous value; a home removed by `userdel -r`
  (or a home subvolume deleted with the user) cannot come back.

User homes (`homes` key, `HomesConfig` {enabled, volume}; D-HOMES, `docs/research/user-homes.md`):
- Each home is either on the system disk (`/home/<user>`) or in the homes folder of a volume,
  `<volume>/homes/<user>`, on any mounted local filesystem that is not a system path (btrfs, ext4,
  xfs, f2fs, zfs; rynas volumes listed first); a homes folder is a btrfs subvolume on btrfs,
  `root:root 0711`. Users can be on different volumes; `volume` of the setting is the default
  for new users only. passwd names homes on a volume through the stable path
  **`/srv/rynas/homes/<user>`**, a symbolic link per user inside `/srv/rynas/homes` (a real
  folder on the system disk, `root:root 0711`). The first layout (`/srv/rynas/homes` one link to
  `<volume>/homes`) is turned into per-user links at rynasd start and at every apply of `homes`:
  the folder is built as `/srv/rynas/homes.rynas-new` and swapped in with
  `renameat2(RENAME_EXCHANGE)`, so homes never stop resolving. A missing volume leaves a link
  dangling: logins and SMB fail instead of writing on the system disk. Turning the service off
  changes nothing on disk (homes on volumes keep working, moves to the system disk stay possible).
- Homes in the folder: `<volume>/homes/<user>`, one btrfs subvolume per user (squota per home in
  phase 2), `<user>:users 0700`; an existing folder of that name is refused at creation. Deleting a
  user with `remove_home` runs `userdel` and then deletes the subvolume. Administrators get no
  file access to other homes by default.
- **Home move** (never automatic), from any place to any other (volume to volume, volume to
  system disk, system disk to volume): the plan lists the blockers (above); the task creates the
  homes folder if needed and the target (subvolume when the destination is btrfs), copies with `rsync -aHAXx --numeric-ids`, checks processes and SMB
  sessions again, second pass with `--delete`, verifies (an itemized dry run must find nothing,
  same counts of files, folders, links and bytes), sets 0700, switches the account: to a volume the user's link first,
  then the passwd home if it changes (between two volumes it does not); to the system disk the
  passwd home first, then the link goes. passwd and `home_volume` change through a `users`
  revision (`Config::apply_value`) when rynas manages the user, else `usermod -d`. Then it renames
  the old folder to `<folder>.rynas-old` and records the move (with both real folders) in
  `/var/lib/rynas/homes-moves.json`. Any failure before the switch removes the copy. The `users`
  reconcile runs `usermod -d` (never `-m`) only for an explicit change of `home` between two values
  whose new folder exists, never to fix a mismatch with the system.
- SMB `[homes]` (`shares.smb.homes`, off by default): `path = %H` (wherever the passwd home is),
  `browseable = no`, `valid users = %S`, `create mask 0600`, `directory mask 0700`, own `#recycle`;
  a share named `homes` is refused while it is on. The file manager's `home` share is the real
  folder behind the passwd home (its jail never follows links), with that recycle bin.
- The homes folder never appears among the unshared folders and cannot be deleted there.
- Real check: `packaging/test-homes.sh` (Debian 13 container with systemd, loop-mounted btrfs, the
  real units): service on with `[homes]`, a new user's subvolume home and SMB home (recycle bin,
  another user refused), the plan and its `processes` blocker, the move of the uid 1000 account's
  home (tree, modes, hard link, symbolic link, ACL, xattr, content and login checked), undo, move
  and confirm, homes created on another volume and on the system disk, moves volume1 → volume2
  (undo, again), volume2 → system disk → volume1, the default volume changed with homes on the
  old one, deletion with the home and its link, service off, and the first layout migrated to
  per-user links at start.

Shares (`shares` key, `SharesConfig` {smb, nfs, shares, remove_folders}):
- **Snapshot folder** (`show_snapshots`, off by default): a read-only bind mount of the share's
  snapshot directory (the job's `snapshot_dir`, wired into `smb.shadow_copy`) at
  `<share>/#snapshot`, as a managed systemd mount unit pulled in by
  `rynas-snapshot-folders.target` (survives reboots; rynasd's own mount namespace is private).
  Not vetoed over SMB while shown, `recycle:exclude_dir`; NFS clients see it with `crossmnt`.
  A rollback of the share unmounts and mounts it again. Design: `rynas_services::snapview` and
  `docs/research/snapshots-replication.md` ("Snapshots inside the share").
- **Deleting a share with its folder** (`remove_folders` [{share, path, snapshots [{dir,
  prefix}]}]): runs at the end of the reconcile, after smbd and the exports stopped using the
  folder: snapshot folder unmounted, `btrfs subvolume delete` of every snapshot, then
  `btrfs subvolume delete --recursive` (subvolume) or `rm -rf --one-file-system` (directory).
  Only folders directly on a rynas volume (`/<volume>/<name>`); a deleted folder cannot come back
  on rollback. A share deleted without its folder is recorded with its settings in
  `<state>/shares-removed.json` (200 entries) for "Unshared folders" → "Share again".
- A share points at an **existing directory** on a local filesystem (network/FUSE refused, system
  paths refused, `..`/`//` refused), or asks for its subvolume (`subvolume` {volume,
  compression}: path `/<volume>/<name>`, created by the apply through the `SubvolumeCreator`
  hook of `rynas_services::host`, implemented by rynasd; see the storage write side).
- `/etc/samba/smb.conf` (managed header): `[global]` without SMB1 (`server min protocol =
  SMB2_10`), NetBIOS off unless asked (`disable netbios`, `smb ports = 445`), `catia fruit
  streams_xattr` everywhere, `access based share enum`, `multicast dns register = no`, `obey pam
  restrictions`, `inherit acls`/`map acl inherit`, `logging = systemd`, `log level = 1
  auth_audit:3`, optional interfaces, encryption `default`/`required`, extra options. Per share:
  presets Standard / Multi-protocol (`oplocks = no`, `level2 oplocks = no`, `kernel oplocks = yes`)
  / Time Machine (`fruit:time machine`, max size) / Huge folders (`case sensitive = yes`),
  `#recycle` (vfs_recycle: keeptree, versions, touch, excludes), `shadow_copy2` on btrbk names
  (`<prefix>.YYYYMMDDTHHMM`, only with a snapshot directory), `btrfs` VFS on btrfs, veto files,
  hide dot files, per-share encryption, extra options. The candidate is checked with `testparm -s`
  (non-zero exit, unknown parameters and global parameters in share sections abort the apply and
  restore the files).
- The share × principal matrix (`permissions`: user/group × rw/ro/deny) becomes POSIX ACLs on the
  share root, access and default, written in process as the `system.posix_acl_access`/`_default`
  xattrs through the folder's descriptor, opened from `/` without following any symbolic link
  (what `setfacl --set` / `-d --set` would set; owner `rwx`, owning group and
  others nothing, users with an explicit entry get their effective permission, members of a denied
  group get `u:<member>:---`), `create mask = 0666`/`directory mask = 0777` so the default ACL
  decides, and `valid users`/`write list`/`read list`/`invalid users`. Effective permission: deny >
  RW > RO, with the deciding entries. An empty matrix leaves the directory's permissions alone.
  A new folder (`subvolume`) is created by rynasd owned by root, mode 0700: with an empty matrix
  only root can use it, so the server reports `no_permissions_root_only` (also for an existing
  folder owned by root with no group/other bits) and does not fill anything in (existing shares
  keep their meaning). The UI starts a new folder with the signed-in user (when a local user) and
  the group `rynas-admin` at read and write, and asks before saving an empty matrix there;
  for an existing folder it offers "Keep the folder's own permissions" (empty matrix).
  The drift report compares the ACL read back the same way (the lines of `getfacl -c -p -E`).
  `shares` follows `users`: an apply of the users that changes the members of a denied group
  rewrites the ACLs of the shares that deny it (only those that differ). Principals the system
  does not know are left out of the ACL (logged). A share whose folder is missing (volume failed
  or unplugged) never blocks the document: the apply skips its ACL, its subvolume creation and
  its snapshot folder, and an `exportfs -ra` that exits 1 for it is logged; only new or moved
  shares must find their folder. A folder that is a symbolic link or inside one gets no ACL and
  no NFS export (logged) and is refused for new or moved shares.
- Avahi `/etc/avahi/services/rynas-smb.service` (`_smb._tcp`, `_device-info._tcp` model RackMac,
  `_adisk._tcp` for Time Machine shares; removed when SMB or mDNS is off), wsdd2 and nmbd enabled or
  disabled, smbd reloaded (restarted when interfaces, NetBIOS or the minimum protocol change).
- NFS: `/etc/exports.d/rynas.exports` (per client: rw/ro, sync/async, root/all/no squash with
  anonuid/anongid, `no_subtree_check`, `sec=sys`, explicit `fsid=<uuid>`: the btrfs subvolume UUID
  read with the unprivileged `BTRFS_IOC_GET_SUBVOL_INFO`, else a generated UUID kept in the
  configuration), `/etc/nfs.conf.d/rynas.conf` (v4.1/4.2, v3 on demand, threads, fixed mountd/
  statd/lockd ports), `exportfs -ra`. `exportfs` has no dry run: every field is validated by rynas
  before rendering.
- Services whose unit is not installed are skipped with a log line.
- `#recycle` cleanup (task `smb.recycle-cleanup`): removes what was moved to the bin more than N
  days ago (ctime), walking with `openat(O_NOFOLLOW)`/`unlinkat` so that symlinks planted in a bin
  are removed, never followed; the scheduler (P3) will call it daily.

Additions to `rynas-config` for these domains: `Applier::order` (apply order across keys),
`Applier::reconcile(from, to)` (default: `reload(to)`; called with `(old, new)` by an apply and
`(new, old)` by its rollback), `Applier::state_drift` (non-file drift), `FileKind::Absent` (a file
that must not exist, removed with a backup), `ApplyCtx::log` (task log lines from appliers),
`System::restart_unit` / `System::set_unit_enabled`.

### No copy-on-write folders (NOCOW, 2026-11-07, D-NOCOW)

Video recordings, databases, VM images and torrents rewrite or append to big files all the
time; on btrfs every rewrite goes to a new place (copy-on-write) and such files fragment. The
usual answer is the per-inode `C` attribute (`FS_NOCOW_FL`, `chattr +C`) on an **empty**
folder: files created in it afterwards inherit it and are rewritten in place. rynas already
uses it for `@rynas-cache` (storage plan). What the files give up, said in the UI every time the
option is offered:

- **no data checksums** (NOCOW implies nodatasum): a scrub cannot detect damage in them, and on
  RAID1/RAID10 btrfs cannot repair them from the good copy; an interrupted write can leave a
  partial block;
- **no compression** (the kernel refuses compression on a NOCOW inode; rynas does not set the
  `compression` property on such a subvolume);
- **snapshots and reflinks still work**: the first write to a block shared with a snapshot is
  copied once, so data rewritten after a snapshot takes new space while the snapshot is kept
  (snapshot jobs on these folders should keep few snapshots, or none);
- it applies to files **created afterwards** only: the kernel sets the flag only on empty files,
  and `chattr +C` on a folder does not touch the files already in it.

The `nodatacow` mount option is not used: it is per filesystem (for btrfs, per mount of the
filesystem, so every subvolume), which is far too wide for a NAS volume.

Sources: btrfs docs, file attributes (`C`: "can be set/unset only on empty files", inherited
from the folder) https://btrfs.readthedocs.io/en/latest/ch-file-attributes.html; btrfs docs,
mount options (`nodatacow` implies `nodatasum`, "if nodatacow or nodatasum are enabled,
compression is disabled", in-place updates risk partial writes)
https://btrfs.readthedocs.io/en/latest/Administration.html; kernel patch refusing `+c +C`
together https://lore.kernel.org/r/20200710100553.13567-1-dsterba@suse.com; libvirt/QEMU set
NOCOW on VM image folders by default
https://lists.libvirt.org/archives/list/devel@lists.libvirt.org/thread/5NUPHFAH2BFLAVGZUKYAZTMHHTDDBOQC/;
the per-share "Enable Copy-on-write: Auto/No" of another NAS system, chosen when the share is
created, with the same caveats and the same "re-create the share and copy the data back with
`cp --reflink=never`" answer for existing data
https://forums.unraid.net/topic/131477-btrfs-copy-on-write-cow-new-share-question/ and
https://forums.unraid.net/topic/123037-reconsider-btrfs-nocow-default-option-on-domains-share-due-to-irrecoverable-corruption-risks/;
a shared-folder "data checksum" option that can only be chosen at creation ("create a new shared
folder with the option enabled and copy the existing data")
https://mariushosting.com/synology-how-to-create-a-shared-folder-on-dsm-7/. On ZFS the analogue
is per-dataset tuning (`recordsize`, `sync`, `logbias`) rather than turning off CoW, which ZFS
does not allow. The best ideas taken: a per-folder choice made at creation (not a volume-wide
mount option), the trade-offs spelled out next to the switch, and the honest "make a new folder
and copy" for existing data.

What rynas does:

| Where | What |
|---|---|
| New shared folder on a volume (`Share.subvolume.nocow`) | "No copy-on-write" switch under the volume picker (btrfs volumes only, so never on ext4/XFS paths); while it is on the compression switch is hidden. The apply creates the subvolume, then `chattr +C` on it while empty (`subvol::create_commands`; the `SubvolumeCreator::create` hook got a `nocow` flag). Remark `subvolume_on_apply_nocow` until the apply |
| New subvolume in Storage (`SubvolumeCreateRequest.nocow`) | the same checkbox in the create dialog (not in edit) |
| Existing share folder | `ShareStatus.nocow` (`Option<bool>`, read with one unprivileged `FS_IOC_GETFLAGS` ioctl on the open folder, only for btrfs folders: no fork per share, no disk write). The editor shows the state with an action: **on** only when the folder is empty (its `#recycle` and `#snapshot` do not count; refused with 409 `folder_not_empty`), **off** always (only new files change; the confirmation says files already there keep NOCOW). Task `shares.nocow`, `chattr` through `System` so `--dry-system` only logs it. Location column: "· No copy-on-write" |
| Snapshots | remark `nocow_snapshots` (computed by rynasd, which knows the snapshot jobs) on a NOCOW folder that has a snapshot job, plus a hint in the editor: snapshots work, rewritten data costs space; keep few, short retention, or none |
| Docker apps | `[[folders]] nocow = true` in `app.toml` (6.2): the install sets the flag on the folder it has just made (empty), through the descriptor it walked with `O_NOFOLLOW` (`FS_IOC_SETFLAGS`), only when that folder is on btrfs; an existing folder is left alone; a failure is a log warning, not an error. The wizard and the catalogue drawer show a "No copy-on-write" chip and a hint. Frigate's recordings folder is marked (entry 1.0.1); its SQLite config folder is not (small, and the stack snapshot should stay cheap) |

Not done, on purpose: moving the files of a non-empty folder into a new NOCOW folder as a task.
It needs the apps and clients that write there stopped, twice the space until the old folder
goes, a real copy (`rsync -aHAX` or `cp -a --reflink=never`: btrfs refuses to clone extents between
files with and without checksums, so a copy must not depend on reflinks), and a swap of every place that
names the folder (shares, app stacks, snapshot jobs). That is a rename across features that
rynas cannot do safely on its own; the editor explains the manual steps (new folder with the
option on, stop writers, copy, point the apps at it, delete the old one).

`rynasd.service`: `ProtectHome=no` (homes are created and removed below `/home`; shares may live
there too); `ProtectSystem=yes` keeps `/srv` (the folder of home links) and the volumes writable.
Real check: `packaging/test-services.sh` (Debian 13 container with systemd, loop-mounted btrfs,
the real units): users, groups and shares through the API, apply, passwords, then `testparm`,
`getfacl`, `pdbedit`, `smbclient` as allowed / read-only / denied / disabled users, NFSv4.2 mount,
drift, a `testparm` failure rolled back, disable and delete.

## API v1: notifications (P3)
Crate `rynas-notify` (D-NOTIFY). **rynasd is the single owner** of the engine
(`/var/lib/rynas/notify/notify.db`, its own SQLite file next to `config.db`); rynas-web forwards
the public endpoints (session + CSRF, `x-rynas-user`) and multiplexes the changes into
`/api/v1/events`. Targets and rules are rynas' own state, not system configuration: they take
effect at once, without the pending/apply cycle of A19 (like users' sessions or TOTP).

| Method | Path | Body | Response |
|---|---|---|---|
| GET | `/api/v1/notifications?limit=&before=&severity=&category=&state=&acked=&key=&source=` | — | `Vec<Notification>`, newest first (A17: limit 50/500, `before` = id cursor); `severity` = at least |
| POST | `/api/v1/notifications/{id}/ack` | — | `Notification` (acknowledged by the session user; stops its reminders) |
| POST | `/api/v1/notifications/ack-all` | — | `AckAllResult` {acked} |
| POST | `/api/v1/notifications/silence` | `SilenceRequest` {key, duration_s?} | 201 `Silence` + `Location`; `key` exact or a prefix ending with `*`; `duration_s: null` = until removed. What it matches is acknowledged by the engine (`acked_by: "@silenced"`), now and as it arrives; a condition still open when the silence ends is unread again and sent |
| GET | `/api/v1/notifications/silences` | — | `Vec<Silence>` (active ones) |
| DELETE | `/api/v1/notifications/silences/{id}` | — | 204 |
| GET/POST | `/api/v1/notifications/targets` | `TargetRequest` {name, enabled, language en/it, config, secrets} | `Vec<NotifyTarget>` / 201 `NotifyTarget` + `Location`; 409 `already_exists` |
| GET/PUT/DELETE | `/api/v1/notifications/targets/{id}` | `TargetRequest` | `NotifyTarget` / 204; DELETE 409 `conflict` while a rule names it |
| POST | `/api/v1/notifications/targets/{id}/test` | — | `TargetTestResult` {ok, error?, duration_ms}: a test message sent at once (deadline 60 s) |
| GET/POST | `/api/v1/notifications/rules` | `NotifyRule` | `Vec<NotifyRule>` / 201 `NotifyRule` + `Location` |
| GET/PUT/DELETE | `/api/v1/notifications/rules/{id}` | `NotifyRule` | `NotifyRule` / 204 |

Internal only (rynasd socket, never exposed): `POST /v1/notifications/events` (`NewEvent` →
202 `NotifyAccepted` {id}: rynas-web's login and hardware events) and `GET
/v1/notifications/stream` (SSE `notification` / `resync`, followed by rynas-web for `/events`).
rynas-web follows `/v1/tasks/stream?config=1&removable=1&docker=1&storage=1`, which adds
`config_pending` (`PendingEvent`), the removable and Docker events and `storage_changed` to the
task events, so `/events` keeps two upstream connections.
Errors: `invalid_value` 400 (validation), `bad_request` 400 (JSON, query, non-numeric id),
`not_found` 404, `already_exists` / `conflict` 409, `backend_unavailable` 503. No new codes.

Model (types in `rynas_api_types::notify`):
- **Event** {source, category storage|hardware|ups|system|security|update|backup|app|task,
  severity info<notice<warning<error<critical, key, state firing|resolved|oneshot, title (200
  chars), body (4000), fields (32), actions (4, URLs `/…` or http(s) only), code (stable event
  code, `[a-z0-9_]` words joined by dots, ≤ 64; a malformed one is dropped), body_format
  text|log}. Stored as a
  `Notification` with `count`/`last_ms` (repeats), `silenced`, `acked_*`, `resolved_ms`.
- **State per key**: `firing` opens the condition and is delivered; repeats while open only
  count (a higher severity is an escalation and is delivered, a lower one is silent); `resolved`
  closes it (delivered with the condition's severity, so the same rules match; ignored when
  nothing was firing); `oneshot` repeats of a key within 10 min are counted, not delivered.
  State lives in the database: a restart neither repeats nor loses open conditions.
- **Target** {smtp (lettre; STARTTLS, TLS or none; auth), ntfy (title/priority as URL
  parameters, Bearer token or basic auth), telegram (bot API), gotify (`X-Gotify-Key`),
  webhook (GET/POST/PUT, header and body templates, default JSON body), ui (the notification
  center: no external delivery), device (Web Push to a paired phone, RFC 8291 `aes128gcm`; made and removed with the phone's push subscription, `../phase2/mobile-devices.md` §4)}. A default `Web interface` target exists. Secrets are
  write-only (`secrets: {name: value|null}`; the answer lists the names that are set), sealed in
  the database with an age X25519 key (`notify/secret.key`, root 0600), redacted from error
  messages, never logged; HTTP errors are reported without their URL (Telegram tokens live in it).
- **Rule** (matcher) {min_severity, categories, source regex, field matches (exact or regex),
  mode all|any over the conditions that are set, invert, quiet_hours (weekly local windows,
  crossing midnight allowed; non-critical events are **held** and sent as one message when the
  window ends, `critical` never waits), targets, group_window_s (events for the same target
  within the window go out as one message), repeat_interval_s (reminders while a condition is
  firing, unacknowledged, not silenced and not quiet; 0 or 5 min–30 days)}. A quiet event (`NewEvent::quiet`, kept as the `quiet` column of `notify.db`, added without a schema step so the previous release still opens the database) goes to no rule's target: not when stored, not as a reminder, not when it escalates quietly, oneshot or not. Each target receives an event
  once even when several rules match. Category `files` (a user's own file transfers) is
  opt-in: only rules that name it select its events, and a `device` target receives them only
  when its device belongs to the event's `user` (`../phase2/mobile-devices.md` §4a).
- **Outbox** (SQLite, survives restarts): one row per (event, target), `next_ms` = now, end of
  the grouping window or end of quiet hours; the delivery loop groups due rows per target and
  group key (at most 50 events per message), rate limits per target (token bucket, 10 per
  minute; over the limit the row waits 30 s, not counted as an attempt), retries failures with
  backoff 30 s × 2ⁿ up to 1 h and drops them after 8 attempts (logged, `last_error` on the
  target).
- **Templates**: minijinja subject and body, one dictionary per language (English, Italian):
  severity and category labels, "Resolved:"/"Reminder:" prefixes, local time. Webhook URL,
  headers and body are user templates with `subject`, `message`, `severity`, `events`,
  `hostname`, `secrets` (`{{ subject|tojson }}`).
- **Caps** (M1): 5000 events / 90 days (open conditions kept), 10 000 keys, 2000 outbox rows,
  500 silences, 100 targets, 200 rules, 120 events per minute per source, ingest queue 256
  (rynasd) / 64 (rynas-web); broadcast(16) with `resync` for slow SSE clients.

Sources wired in phase 1:
| Source | Where | Keys / behaviour |
|---|---|---|
| Task failures | rynasd, task events | `task:<type>` firing on error (`task:<type>:<subject>` for a task about one thing, so another subject's success never closes it), resolved by the next success of the same type and subject; `config.apply` → `config:apply`, category system; never for `docker.auto-update` and `apps.auto-update`, which notify each stack themselves (`docker.auto_*`) |
| TOTP enabled/disabled | rynasd | oneshot `auth:totp:<user>:<on>` (security; disabling is a warning) |
| Login lockouts | rynas-web login (rate limit hit) | oneshot `auth:lockout:<user>`, at most once per 10 min per account |
| Hardware (synohwd provider + live temperatures) | rynas-web, every 30 s | `hardware:fan:<n>` (error), `hardware:fan_fail` (critical), `hardware:temp:<sensor>` (CPU 85/95 °C, NVMe 70/80, bays 50/58, 3 °C hysteresis), `hardware:provider:stale` (> 300 s) |
| Storage | rynasd, every 5 min (`--storage-check-interval`), shared inventory snapshot | `storage:disk:<serial>:health` (warning/critical from the verdict; never reads SMART itself), `storage:md:<md>:health` (degraded/failed critical), `storage:btrfs:<uuid>:<devid>:errors` (error, repeats when counters grow), `…:missing` (critical), `storage:volume:<uuid>:usage` (80/90/95 % → warning/error/critical, 2-point hysteresis) |
| synodeb `notify` | `/run/rynas/notify.sock` | oneshot `synodeb:<source>:<hash>`; see `../synodeb-integration.md` S1 |

### Event codes
Every event rynas produces carries a stable `code` and the `fields` needed to rebuild its title
and body; `title`/`body` stay the English text (rules, English channels, fallback). The web
interface translates through `nev.<code>.title` / `nev.<code>.body` in
`crates/rynas-ui/src/i18n.rs` with `{field}` placeholders (variants `…_2`, `…_3` for optional
fields, most specific first; `nev.<code>.<field>.<value>` for values of closed sets; `{type}`
shows the task name `task.<type>`; decimals get the language's separator; a text with a count
has plural forms `nev.<code>.<part>[_2|_3].<field>.<category>` instead of the plain key, the
field naming the count and the category the language's CLDR one for its value, so "1 update
available" reads right in every language, docs/i18n.md "Plural forms"); a missing code, key or
field (empty counts as missing) shows the server's text. `body_format: log` (command output) is
never translated and is shown in monospace with its line breaks. Channel templates use the same
rules (`rynas_api_types::notify::notification_text`, which formats run results from the
fields and then applies `event_text`) for every target language that has the texts, reading the
`nev.*`/`task.*`/`sch.run.*` lines of every language's dictionary at build time
(`crates/rynas-notify/build.rs`). Notification db schema 2 added the `code` and `body_format`
columns. Rows stored before events had codes (snapshot jobs, backup jobs, scheduled tasks) get
their `code` and fields (`name`, `result`, `exit_code`, `signal`) once, at the first open by
0.9.21 or later, in one transaction marked by the `meta` flag `legacy_run_codes`; the schema stays
at 2, so an older rynasd still opens the db. No text is ever parsed afterwards.

| Code | Fields (besides the source's own) | English title |
|---|---|---|
| `hw.fan_stopped` / `hw.fan_running` | `fan` | Fan {fan} stopped / is running again |
| `hw.fan_failure` / `hw.fans_ok` | — | Fan failure / Fans back to normal |
| `hw.monitor_stale` / `hw.monitor_ok` | `provider`, `age_s` | Hardware monitor not updating / updating again |
| `hw.temp_high` / `hw.temp_ok` | `sensor`, `label`, `celsius`, `warn_c`, `crit_c` | {label} temperature {celsius} °C / back to normal |
| `hw.thermal_shutdown` / `hw.thermal_ok` | `sensor`, `label`, `celsius`, `shutdown_c` | Thermal shutdown imminent: {label} {celsius} °C / {label} cooled down |
| `storage.disk_warning` / `storage.disk_failing` / `storage.disk_ok` | `disk`, `disk_label`, `serial`, `bay` | Disk {disk_label} needs attention / failing / healthy again (body: the health reasons, not translated) |
| `storage.raid_degraded` / `storage.raid_failed` / `storage.raid_inactive` / `storage.raid_ok` | `array`, `level`, `state`, `state_codes` (`MdStateFlag` codes, comma separated; mdadm's own word for one without a code), `degraded`, `raid_disks`, `members`, `member_roles` (`device:role`, comma separated) (both optional): the translated texts use the codes, and the md `level` through `nev.md_level.<level>` | RAID {array} degraded / failed / inactive / healthy again |
| `storage.btrfs_errors` / `storage.btrfs_errors_cleared` | `volume`, `device`, `write_io`, `read_io`, `flush_io`, `corruption`, `generation` | Volume {volume}: device errors on {device} / counters cleared |
| `storage.btrfs_missing` / `storage.btrfs_back` | `volume`, `devid` | Volume {volume}: device {devid} missing / back |
| `storage.btrfs_unmounted` / `storage.btrfs_unmounted_ok` | `volume`, `missing`, `total` | Volume {volume} cannot be mounted: devices missing / is mounted |
| `storage.btrfs_weak_chunks` / `storage.btrfs_weak_chunks_ok` | `volume`, `chunks` | Volume {volume}: chunks with less redundancy / redundancy restored |
| `storage.btrfs_mounted_degraded` / `storage.btrfs_mount_failed` | `volume`, `present`, `total`, `error` (failed) | Volume {volume} mounted degraded / could not be mounted degraded (oneshot, after boot) |
| `storage.btrfs_split_brain` | `volume` | Volume {volume} not mounted: its devices may hold older data (oneshot) |
| `storage.btrfs_scrub_needed` / `storage.btrfs_scrub_needed_ok` | `volume` | Volume {volume}: run a data scrub / copies up to date |
| `storage.btrfs_guard_unreadable` | `error` | Degraded btrfs mounts stopped: their record is unreadable (oneshot) |
| `storage.volume_full` / `storage.volume_ok` | `volume`, `used_pct`, `used_gib`, `free_gib` / `limit_pct` | Volume {volume} {used_pct}% full / back under {limit_pct}% |
| `storage.disk_gone` / `storage.raid_gone` / `storage.volume_gone` / `storage.btrfs_device_gone` | the fields of the condition's own resolution (`disk_label`…, `array`, `volume`, `volume` + `devid`) | Disk {disk_label} / RAID {array} / Volume {volume} / Volume {volume}: device {devid} no longer present (resolves a firing condition whose item left the inventory two passes in a row) |
| `task.failed` / `task.succeeded` | `type`, `task_id`, `user`, `subject` (a task about one thing: its key is then `task:<type>:<subject>`) | Task failed / succeeded: {type} (body: the task error, not translated) |
| `config.apply_failed` / `config.apply_ok` | `type`, `task_id`, `user` | Configuration apply failed / succeeded |
| `sched.task_failed` / `sched.task_ok` / `sched.task_finished` | `task`, `name`, `result`, `exit_code`, `signal` | Task {name} failed / succeeded / finished (body: output as `log`, or "Result: …") |
| `snapshot.job_failed` / `snapshot.job_ok` / `snapshot.job_finished` | same, `name` = job | Snapshot job {name} failed / succeeded / finished |
| `backup.usb_started` | `name` (job), `drive` | Backing up {drive} (issue #114: a run that reads a USB drive started) |
| `backup.usb_done` / `backup.usb_done_mounted` | `drive`, `jobs`, `error` (empty) | {drive} backed up: it can be unplugged (removed safely) / backed up, left mounted (eject off) |
| `backup.usb_not_ejected` / `backup.usb_failed` | `drive`, `jobs`, `error` | {drive} backed up but not removed safely / backup of {drive} failed: the drive stays mounted |
| `backup.usb_interrupted` | `drive`, `jobs` | {drive} was unplugged during its backup |
| `backup.usb_ignored` / `backup.usb_skipped` | `name` (job), `drive`, `reason` (English) | {drive} not backed up by {name}: plugged in while the job ran / not run (clone, folder missing, not mounted…) |
| `replication.failed` / `replication.ok` | `job`, `target`, `name`, `hint` (failed) | Replication {name} failed / works again (body: btrbk's or ssh's error, not translated) |
| `replication.removed` | `job`, `target`, `name` | Replication {name} removed (resolves an open `replication.failed` after an apply that removed the target or its job; its status file goes too) |
| `dedup.ok` / `dedup.partial` / `dedup.failed` | `volume`, `reclaimed`, `shares` | Deduplication of {volume} done: {reclaimed} freed (info, oneshot) / covered only part of its folders (warning; body: the roots not covered) / failed (error; body: the error, not translated) |
| `auth.lockout` | `user`, `ip`, `retry_after_s` | Login locked for {user} after failed attempts |
| `auth.totp_enabled` / `auth.totp_disabled` | `user` | Two-factor authentication enabled / disabled for {user} |
| `device.paired` | `user`, `device`, `ip` | Device {device} paired for {user} |
| `device.renamed` | `user`, `old`, `new` | Device {old} of {user} renamed to {new} |
| `device.revoked` | `user`, `device`, `reason` (`user`, `self`, `account`, `inactive`, `unclaimed`) | Device {device} of {user} revoked |
| `device.refresh_reuse` | `user`, `device`, `ip` | Device {device} of {user} revoked: a token was used twice |
| `device.power` | `user`, `device`, `action` (`restart`, `shutdown`, `cancel`) | System power by device {device}: {action} |
| `device.password_kept` | `user`, `n`, `devices` | Password of {user} changed: {n} paired devices keep access |
| `device.clock_skew` / `device.clock_ok` | `user`, `device` | Device {device} refused: the NAS clock is not synchronized / Mobile devices accepted again: the clocks agree |
| `files.job_done` / `files.job_failed` | `job_id`, `state` (`done`, `failed`, `canceled`), `user`, `kind`, `op`, `name` or `count`, `dest`, `size`, `minutes`, `error` (failed), `error_code` and `error_path` (failed with a worded code) | Copy finished / Copy failed (per kind; category `files`; only transfers longer than 30 s; body "Film.mkv → /Video · 45.8 GiB in 7 min", or the first error: translated from `error_code`, the English `error` for other codes) |
| `surveillance.motion` | `camera`, `camera_id`, `kind` (`motion`, `pir`, `line`, `field`, `tamper`, `io`, `other`), `alert_id`, `at_ms`, `start_ms`, `rule`, `link` (the moment in the timeline), `suppressed` (events folded in, when any) | {kind}: {camera} (category `surveillance`, opt-in: rules naming it reach e-mail, ntfy and the other targets when the plugin's rule sends there; devices get it only from rynasd's direct push to the users the plugin named, with `PushPayload.surveillance`; `docs/surveillance/v5-work-packages.md`) |
| `surveillance.offline`, `surveillance.online`, `surveillance.disk_full` | the same fields with `kind` `other` and `problem` (`offline`, `online`, `disk_full`); `start_ms` is when the camera became unreachable or the volume full | Camera offline: {camera} / Camera back online: {camera} / Recording stopped, the volume is full: {camera} (category `surveillance`, same routing as `surveillance.motion`; one per episode and rule: `offline` after the rule's `offline_min` minutes without stream or event source, `online` when it is back after an `offline` alert, `disk_full` when the disk-full guard could free nothing more) |
| `power.shutdown` / `power.shutdown_skipped` | `rule`, `reasons` (skipped: the English list), `reasons_json` (skipped: the same as `PowerWarning`s with codes, from which the web interface writes `{reasons}` in its language; fields named `*_json` stay out of the text of e-mails) | Scheduled shutdown {rule} (skipped) |
| `net.confirmed` | `revision`, `interfaces` | Network change confirmed (revision {revision}) |
| `net.rolled_back` / `net.rollback_unverified` | `reason`, `revision`, `problems` | Network change rolled back / rollback could not be verified |
| `net.adopted` | — | Network migrated to rynas (systemd-networkd) |
| `net.boot_undone` | `revision`, `tested` | Unconfirmed network change undone at boot |
| `net.boot_dns_failed` | `revision` (ifupdown's, restored) | Network migration at boot undone: names did not resolve (`../research/network.md` §4.1) |
| `net.dns_repaired` | `detail` (English, not translated) | Name resolution repaired: `/etc/resolv.conf` had no server while networkd ran the network |
| `net.watchdog_restored` / `net.rescue` / `net.reset` | `revision` | Network restored to the last known good revision / rescue configuration / factory network |
| `net.unreachable` / `net.reachable` | `minutes`, `boot`, `boots` / — | Network unreachable after boot; settings unchanged (warning, firing on key `network:unreachable`, settings that worked before are kept; says in how many minutes DHCP is added next to them and which boot in a row this is) / reachable again (resolves it, once: the watchdog or rynasd, whoever removes `net/net-unreachable`) |
| `net.rescue_kept` | `revision` | DHCP added next to settings that stopped working (critical, key `network:watchdog`): 2 hours with a cable and no network, or the 3rd boot in a row; static addresses and gateways kept; previous settings = {revision} |
| `net.bond_member_down` | `bond`, `member`, `failures` | {member} of {bond} lost its link (warning; also a flap between two looks: the failure counter grew) |
| `net.bond_active_changed` | `bond`, `from`, `to` | {to} carries the traffic of {bond} now (info) |
| `net.bond_lacp_lost` | `bond` | The LACP group of {bond} with the switch is broken: no partner, or members in different aggregators (warning) |
| `removable.unplugged` | `drive`, `device`, `mount_points` | {drive} was unplugged while mounted (warning; not after a safe removal) |
| `removable.safe_to_remove` | `drive`, `device`, `method` (`power_off`/`eject`/`release`) | {drive} can be removed safely (info; setting `notify_safe_removal`) |
| `removable.ntfs_read_only` | `volume`, `drive`, `mount_point` | {volume} mounted read-only (warning: Windows left the NTFS volume dirty or hibernated) |
| `system.clock_unsynced` / `system.clock_synced` | `minutes` | The clock is not synchronized: automatic sync is on and no server answered for an hour (warning) / synchronized again (resolved; D-TIME) |
| `system.clock_drift` / `system.clock_in_step` | `offset` | The clock is more than 1 s from the time server in two looks in a row, each on a new answer (warning) / back below 0.5 s (resolved; D-TIME) |
| `system.clock_sync_off` | — | Automatic time sync was turned off while one of the two above was open: resolved quietly (`NewEvent::quiet`, kept in the list, sent to no target; D-TIME) |
| `system.config_refresh_failed` | `version`, `keys` | After an update, rynas {version} renders the managed files of {keys} differently but writing them failed: rolled back, the previous files stay (warning; `Config::refresh_rendered`, once per version at rynasd's start, keys changed by hand are never rewritten) |
| `updates.available` / `updates.up_to_date` | `updates`, `security` (only when some are), `packages` | {updates} update(s) available[, {security} for security] (plural forms on `updates`; notice, warning with security updates) / the system is up to date (resolved) |
| `repositories.unsupported` / `repositories.supported` | `sources` | Unsupported software sources: packages from {sources} are not tested with rynas (warning; enabled third-party, testing/unstable, other distributions or insecure apt sources, D-REPOS) / the software sources are supported (resolved) |
| `updates.kernel_available` | `kernel`, `behind`, `cves` (when every newer kernel's CVEs are known) | Kernel {kernel} available: kernels newer than the installed one, CVEs fixed (notice; kernel policy `notify`, at most every `interval_days`, once per version) |
| `updates.kernel_installed` / `updates.kernel_failed` | `kernel`, `at` (restart time, when one was scheduled) / `kernel`, `error` | Kernel {kernel} installed[, restart at {at}] (notice) / not installed (warning): the automatic kernel installation (kernel policy `auto`) |
| `ups.on_battery` / `ups.power_back` | `minutes` (when a time on battery is set) | UPS on battery (warning) / back on mains power (info) |
| `ups.shutdown` | `reason` (`lowbatt`/`waittimeup`/`nocomm`/`fsd`/`shutdowncmd`) | UPS shutdown: {reason} (critical; rynas's own NUT stop, a module layer words its own notice) |
| `ups.upsmon_failed` | `error` | upsmon did not take the shutdown request: rynas powers off itself (error) |
| `crypt.auto_unlock_failed` | `share`, `path`, `error` | Encrypted folder {share} was not unlocked automatically (error; D-CRYPT) |
| `syncthing.conflict` | `stack`, `folder` (label), `count`, `files` (up to 5 names) | Conflict copies in {folder} (warning, oneshot: new copies of a folder grouped for 10 minutes; setting `conflicts_alert`; `../phase2/syncthing.md` §5) |
| `syncthing.folder_error` / `syncthing.folder_recovered` | `stack`, `folder`, `error` (error) | Syncthing folder {folder} is in error (error, after 5 minutes in state `error`, not while paused) / works again (resolved) |
| `syncthing.device_unseen` / `syncthing.device_seen` | `stack`, `device`, `days` (unseen) | Device {device} has not connected for {days} days (warning, a device seen before; setting `device_unseen_days`, 0 = off; once per absence) / connected again, paused or removed from the configuration (resolved quietly) |
| `syncthing.devices_unseen` | `stack`, `count`, `devices` (names), `days` (the setting) | {count} devices have not connected for {days} days or more (warning, oneshot: the first look ever found several devices already away; each is then counted as notified) |
| `syncthing.down` / `syncthing.up` | `stack`, `minutes` (down) | Syncthing does not answer (error: the app runs and its REST interface has been silent for 10 minutes) / answers again (resolved; quietly when the app was stopped) |
| `syncthing.duplicate_stopped` | `stack`, `what`, `home` | A second Syncthing with the device id of {stack} was stopped (error: a container or process used the adopted source's home or certificate; stopped and its restart turned off; once per container or unit while it keeps coming back, again when its stop's result changes) |
| `syncthing.compose_leftover` | `stack`, `project`, `dir` | Remove the compose project {project} (warning: the adopted container came from a compose project of another tool; rynas removed the container) |
| `syncthing.folder_kept_paused` | `stack`, `folder`, `share` | Syncthing folder {folder} stays paused (warning: after the unlock of its encrypted share its `.stfolder` marker is missing; once per folder until it is resumed) |
| `pcbackup.revoked` / `pcbackup.removed` | `device` | {device} revoked / removed: its open alerts resolve (resolved) |
| `docker.unhealthy` / `docker.recovered` | `container`, `stack` | Container {container} is unhealthy / healthy again (`../phase2/docker-apps.md` §5.1) |
| `docker.oom` | `container`, `stack` | Container {container} ran out of memory |
| `docker.crash_loop` / `docker.crash_loop_over` | `container`, `stack`, `restarts`, `minutes` | Container {container} keeps restarting / stopped restarting |
| `docker.disk_full` / `docker.disk_ok` | `path`, `used_pct`, `limit_pct` | Docker storage {used_pct}% full / back under {limit_pct}% |
| `docker.update_available` | `image`, `stacks` | Image update available: {image} |
| `docker.update_done` | `image` | Image {image} is up to date |
| `docker.auto_updated` | `stack`, `change` | Stack {stack} updated automatically |
| `docker.auto_rolled_back` | `stack`, `reason` | Automatic update of {stack} rolled back |
| `docker.auto_held` | `stack`, `reason` | Update of {stack} needs you |
| `docker.auto_failed` | `stack`, `reason` | Automatic update of {stack} failed |
| `apps.catalog_updates` | `apps`, `serial` | App updates available: {apps} (a new online catalogue, `../phase2/docker-apps.md` §6.12) |
| `apps.catalog_refused` / `apps.catalog_ok` | `reason`, `code` (refused) | Online app catalogue refused / verified again |
| `apps.repo_refused` / `apps.repo_ok` / `apps.repo_removed` | `repo`, `name`, `reason`, `code` (refused) | Catalogue of an added app repository refused / verified again / repository removed |
| `apps.repo_updates` | `repo`, `name`, `apps`, `serial` | Newer versions of apps installed from an added repository |
| `web_access.cert_expires_soon` / `web_access.cert_renewal_overdue` / `web_access.cert_failed` / `web_access.cert_expired` / `web_access.cert_ok` | `name`, `cert` | The certificate for {name} expires soon / is not being renewed / could not be obtained / has expired / is fine again (`../phase2/docker-apps.md` §5.4) |
| `wol.wake_failed` / `wol.wake_resumed` | `device` (name), `id` | {device} did not wake up (a wake nobody watched: wake for backups; category backup, warning) / {device} wakes up again (`../research/wake-on-lan.md`) |
| `pcbackup.restore_request` / `pcbackup.restore_request_http` | `request`, `pc` (claimed), `from_ip` | Restore of {pc} waits for approval (backup, info, firing, **quiet**: stored and shown, no channel copy; resolved quietly when decided, expired or withdrawn; pushed to the administrators' phones with `action`, `../phase2/pc-restore-approval.md`; the `_http` variant over plain HTTP) |
| `pcbackup.restore_approved` | `device`, `user`, `from_ip`, `pc` | Restore of {device} approved by {user} (security, warning) |
| `pcbackup.quiet` | `device`, `hours`, `alert_hours` | Nothing received from {device} for {hours} hours (btrbk folders, info: the NAS cannot tell a PC that is off) |
| `pcbackup.late` / `pcbackup.resumed` | `device`, `days` (empty under 48 h), `hours`, `alert_hours`, `alert_days` (late) | No backup from {device} for {days} days (or {hours} hours) / Backups from {device} arrive again (`../research/pc-backup.md` §10, §11.8) |
| `pcbackup.agent_failed` / `pcbackup.agent_resumed` | `device`, `cause` (`snapshot_backdated`, `no_room`; absent for any other), `holder`, `held`, `first` (`no_room` with a retention on hold) | The backup of {device} failed / {device} backs up again |
| `pcbackup.late_closed` | `device` | No longer waiting for backups from {device} (resolved): the late notification of either method closed by a pause, or by its alert turned off, with nothing new received |
| `pcbackup.subvolume_late` / `pcbackup.subvolume_resumed` | `device`, `subject` (btrbk name) | {subject} of {device} is not backed up any more / is backed up again (§11.8) |
| `pcbackup.receive_failed` / `pcbackup.receive_stuck` / `pcbackup.receive_ok` | `device`, `subject` (snapshot) | A backup from {device} was interrupted / has been running for over a day / is received normally again (§11.8) |
| `pcbackup.low_space` / `pcbackup.space_ok` | `device`, `free_gib`, `needed_gib` | Little space left for the backups of {device}: less than the recent backups plus the receive reserve, the next one would be refused (error) / enough again (§11.8) |
| `pcbackup.space_tight` / `pcbackup.space_ok` | `device`, `free_gib`, `needed_gib` | Not enough space for a new full copy of {device}: incremental backups go on (warning) / enough again |
| `space.low_free` / `space.free_ok` | `volume`, `free_pct`, `free` | Little free space on {volume} (below the low limit, 10 %; resolved at the recovery limit, 15 %), with a link to Storage › Space |
| `space.snapshots_growth` | `volume`, `grown`, `top` | Snapshots on {volume} grew by {grown} in a week (weekly, above 50 GiB or 25 %), the largest sources |
| `space.auto_freed` | `volume`, `count`, `snapshots` | Old snapshots removed on {volume} by the opt-in automatic cleanup |
| `space.auto_free_stuck` / `space.free_ok` | `volume`, `stopped` | The automatic cleanup cannot free more space on {volume} (nothing more may go, or a deletion failed): one open problem per volume, at most one per hour, resolved quietly with `space.free_ok` |
| `space.thin_suspended` / `space.thin_resumed` | `volume`, `grown` | Automatic cleanup suspended on {volume}: the weekly snapshot growth is more than 3 times the median of the 4 weeks before / resumed by the next normal weekly check |
| `synodeb.<event>` | the forward's parameters | the forward's title; events and parameters in `../synodeb-integration.md` S1 |

Not coded: the target test message (built in the target's language already) and events from
plugins (they may send their own code; without a dictionary entry the text is shown as sent).

### Emitters and options

The watchers emit only on transitions (first observation after a start included); the engine
ignores repeats and resolutions of keys that were not firing. A resolution never doubles the unread list: when the problem is still unacknowledged the resolution is stored acknowledged (`acked_by` `@resolved`, still delivered to the targets) and the problem shows "Resolved <time>" in the bell; a problem of severity info or notice (updates available) is acknowledged with it. A resolution of a problem already read stays unread (it is news). Other crates emit through the
`rynas_notify::Notifier` trait (`emit(NewEvent)`, never blocks): rynasd hands out the engine
(`DaemonState::notifier`), rynas-web its `WebNotifier`; plugins will use JSON-RPC with source
`plugin:<id>` set by the core. `.rynasbak` archives carry `notify.db` and, encrypted, its key
(step 6, backup of the configuration). Not yet: web push, Apprise, event × channel table, UPS events (with the nut plugin).

rynasd options: `--notify-socket` (default `/run/rynas/notify.sock`, empty = off; opened
only when a hardware module provides a forward, D-MODULE), `--storage-check-interval` (s,
default 300, 0 = off). A module's notification settings (synodeb's `/etc/synodeb/notify.conf`
below the configuration root, Synology module) are imported once into targets and an
"Imported from synodeb" rule. The unit
adds `StateDirectory=rynas/notify`; outgoing SMTP/HTTP uses the AF_INET families already allowed.

## API v1: task scheduler and snapshots (P3)
Crates `rynas-scheduler` (D-TASKS) and `rynas-btrfs` (D-SNAP, parts ported from btrbk-nas, MIT,
same author), two configuration domains of `rynas-config` applied by `rynasd` — `snapshots`
(order 30) and `scheduler` (order 40, after the jobs it runs) — and the root helper `rynasctl`
(`/usr/libexec/rynas/rynasctl`). Types in `rynas_api_types::scheduler` and
`rynas_api_types::snapshots`. Writes **stage** pending changes of the session user like every
domain (apply with `POST /api/v1/config/apply`); actions on the system are tasks (202
`TaskStarted`). Session, CSRF and error rules are those of steps 4 and 6; no new error code.

| Method | Path | Body | Response |
|---|---|---|---|
| GET | `/api/v1/scheduler/tasks` | — | `Vec<TaskView>` {task: `ScheduledTask`, status: {pending?, applied, unit, running, next_run_ms?, last_run?}} (staged view of the session user; staged deletions listed with `pending: delete`) |
| POST | `/api/v1/scheduler/tasks` | `ScheduledTask` | 201 `TaskView`; 409 `already_exists`; 400 `invalid_value` (calendar refused by `systemd-analyze`, unknown user, system account, root task running a file others can change, snapshot action: use the jobs endpoint) |
| GET/PUT/DELETE | `/api/v1/scheduler/tasks/{id}` | `ScheduledTask` (id cannot change; an internal task keeps its action; `owner` is ignored and recomputed from the action; a feature's task keeps what its owner decides: action, schedule, and the catch-up for power and deduplication tasks; `trigger.persistent`/`randomized_delay_s` and `policy.missed`/`jitter_s` given together must agree, the policy being the reference) | `TaskView` / `StagedChanges`; 400 `invalid_value` for a locked field changed or trigger and policy disagreeing; a power or deduplication task never catches up a missed run; DELETE of a job's task: 409 `conflict` (delete the job) |
| POST | `/api/v1/scheduler/tasks/{id}/enable`, `/disable` | — | `TaskView` (stages `enabled`) |
| POST | `/api/v1/scheduler/tasks/{id}/run` | — | 204: `systemctl start --no-block rynas-task-<id>.service` (same environment as a scheduled run); 409 `not_applied` while only staged |
| GET | `/api/v1/scheduler/tasks/{id}/history?limit=N&before=<run id>` | — | `Vec<TaskRun>` {id, invocation_id, start_ms?, end_ms, result, exit_code?, signal?, ok, output_bytes, output_truncated}, newest first |
| GET | `/api/v1/scheduler/tasks/{id}/history/{n}` | — | `TaskRun` with `output` (last 256 KiB) |
| GET | `/api/v1/scheduler/tasks/{id}/live` | — | SSE, live output of the invocation running now (see "Live output" below); same read rights as the history; 429 `rate_limited` over the stream caps |
| POST | `/api/v1/scheduler/tasks/preview-calendar` | `CalendarPreviewRequest` {expression, syntax: calendar\|cron, count?} | `CalendarPreview` {valid, on_calendar, normalized, next_ms (5 by default, ≤ 20), error?}; always 200, no side effect |
| POST | `/api/v1/scheduler/preview` | `SchedulePreviewRequest` {expression? (+ syntax), trigger?, tz? (default the NAS's), count?} | `SchedulePreview` {valid, tz, on_calendar, normalized, preset? (structured description), runs [{ms, local, abbreviation, offset_s}], no_next_run, stops, stops_on?, dst [{ms, date, forward, from, to}], error?}: computed by `rynas-schedule` with systemd 257's DST rules; `no_next_run`/`stops`: systemd would leave the timer without a next run (date in the past, or a loop at a DST change at midnight); always 200, no side effect. The schedule editor uses it; `preview-calendar` stays for older clients |
| GET | `/api/v1/scheduler/system-timers` | — | `Vec<SystemTimer>` {unit, activates, next_ms?, last_ms?, on_calendar}: timers not generated by rynas (read-only) |
| GET | `/api/v1/scheduler/cron-entries` | — | `Vec<CronEntry>` {source, line, schedule, user, command, trigger?}: `/etc/crontab`, `/etc/cron.d/*`, `/var/spool/cron/crontabs/*` (read-only; `trigger` is the converted systemd trigger when one exists) |
| GET | `/api/v1/scheduler/overview?from&to` | — | `SchedulerOverview` {jobs (tasks, gated system timers, PC agents' plans; owner, estimate = median of the last 10 runs, resources, follows the maintenance window), runs (starts in the range with systemd's calendar rules, deferred/skipped by the window), windows (maintenance, start, work), conflicts (volume, disk, maintenance; outcome and an English sentence)}; default from now, 7 days; at most 35 days |
| GET | `/api/v1/scheduler/runs?task&outcome&from&before&limit` | — | `RunsPage` {runs (every task, newest first, no output), names, more}; `outcome` = ok, failed, skipped, yielded |
| GET/PUT | `/api/v1/scheduler/maintenance-window` | `MaintenanceWindow` {window: 168 cells `0`/`1` Sunday first, or null} | the global maintenance window; a PUT applies at once (no pending change) |
| GET | `/api/v1/snapshots/jobs` | — | `Vec<SnapshotJobView>` {job: `SnapshotJob`, schedule?, task_id, enabled, pending?, config_path, snapshots, latest_ms?, next_run_ms?, last_run?} |
| POST | `/api/v1/snapshots/jobs` | `SnapshotJobRequest` {name, share?, subvolume?, snapshot_dir?, retention, schedule?, enabled?} | 201 `SnapshotJobView`: stages the job (`snapshots`), its task `snapshot-<name>` (`scheduler`, default `hourly`) and, for a share with SMB, its previous versions (`shares`: `shadow_copy` → the job's directory and prefix) in one changeset; 409 `already_exists`; 400 `snapshot_share_missing` (`field` `share`), `snapshot_source_invalid` (`subvolume`), `snapshot_directory_invalid` (`snapshot_dir`), else `invalid_value` |
| GET/PUT/DELETE | `/api/v1/snapshots/jobs/{name}` | `SnapshotJobRequest` (name cannot change) | `SnapshotJobView` / `StagedChanges` (the task and the previous versions go with the job; snapshots on disk stay) |
| POST | `/api/v1/snapshots/jobs/preview-retention` | `RetentionPreviewRequest` {job} | `RetentionPreview` {keep, delete}: `btrbk prune -n` with that retention on the job's snapshots now (job saved or not) |
| GET/PUT | `/api/v1/snapshots/system` | `SystemSnapshots` {enabled, subvolume, snapshot_dir, prefix, keep} | `SystemSnapshots` (stages; the apt hook appears or goes on apply) |
| GET | `/api/v1/snapshots?share=&job=` | — | `Vec<SnapshotInfo>` {id, job, share?, path, created_ms, readonly, uuid?, parent_uuid?, received_uuid?, deletion: allowed\|latest\|writable\|not_subvolume\|replica_base (a replica target still needs it: its latest replica and every newer snapshot, all of them while an enabled target has none), reason?}, newest first, of the applied jobs and system restore points |
| GET | `/api/v1/snapshots/{id}/browse?path=` | — | `SnapshotListing` {id, path, entries: [{name, kind, size_bytes, mtime_ms, mode, uid, gid, link?}], truncated} (10 000 entries max) |
| POST | `/api/v1/snapshots/{id}/restore` | `RestoreRequest` {path, mode: copy\|replace} | 202 (task `snapshot.restore`) |
| POST | `/api/v1/snapshots/{id}/rollback` | `RollbackRequest` {confirm: id} | 202 (task `snapshot.rollback`). A share rollback pauses the Syncthing folders inside the share (not remembered as paused by rynas: never resumed automatically, a resume sends the rolled-back state to every device), stops the running containers with a bind of the share or inside it (all or none; Docker not answering refuses the rollback), swaps the subvolume and starts them again in every case. An in-place restore (`mode: replace`) pauses the Syncthing folders holding the path the same way; 400 `confirmation_required`; 409 for system restore points unless synodeb (root rollback, see `docs/synodeb-integration.md`, S6) |
| GET | `/api/v1/snapshots/{id}/preview-rollback` | — | `RollbackPreview` {id, system, allowed, refusal?: no_boot_layer\|no_kernel\|no_modules\|not_readonly, kernel?, running_kernel?, modules, subvolume?, syncthing_folders [labels], restart_containers [names]}; no side effect. `syncthing_folders`: Syncthing folders inside the share (paused before a rollback and left paused; a rollback that never runs, Docker not answering or a container not stopping, checks the containers before it pauses anything and resumes the folders it paused); `restart_containers`: running containers with a bind of the share or inside it (stopped around the swap). `no_boot_layer`: no hardware module boot layer (`rynas_module::BootLayer`) points the boot entry at a restore point's kernel, a root rollback is a console procedure |
| DELETE | `/api/v1/snapshots/{id}?confirm={id}` | — | 202 (task `snapshot.delete`); 400 `confirmation_required`; 409 `conflict` when the chain or a replica target needs it |

Internal only (rynasd, never forwarded by rynas-web, called as root by `rynasctl`; the route
layer `require_root_peer` refuses with 403 `forbidden` any connection whose `SO_PEERCRED` uid is
not 0 — rynasd serves its socket with `ConnectInfo<PeerCred>`):
`POST /v1/scheduler/tasks/{id}/finished` (`TaskFinished` {invocation_id, result, exit_code,
exit_status}) and `POST /v1/scheduler/tasks/{id}/execute` (202 `TaskStarted`).

Task Scheduler (key `scheduler`, `SchedulerConfig` {tasks}):
- Every task is persistent systemd units written by the apply, with the managed header and hash
  (anti-drift, revisions, rollback like every file): `/etc/systemd/system/rynas-task-<id>.service`
  (`Type=exec`, `RuntimeMaxSec=` from `timeout_s`, `Nice=` (10 for user tasks), `IOWeight=`,
  `NoNewPrivileges=`/`PrivateTmp=` for user tasks, `SyslogIdentifier=`, and
  `ExecStopPost=+rynasctl task-finished <id>`, run as root whatever `User=`) and, unless the
  trigger is `manual`, `rynas-task-<id>.timer` (`OnCalendar=` + `Persistent=` +
  `RandomizedDelaySec=`, or `OnBootSec=` for the boot trigger; `AccuracySec=1s`; no `[Install]`).
  Enabling is a line in `/etc/systemd/system/timers.target.d/rynas-tasks.conf`
  (`Wants=` the timers of the enabled tasks), not a symlink made by `systemctl enable`, so it is
  covered by the same file machinery. Apply: files → `daemon-reload` → timers of removed or
  disabled tasks stopped (the service of a removed task too), changed timers restarted, the
  others started → health: every enabled timer active. Units, scripts and the drop-in of
  removed tasks are deleted (only files carrying rynas's header).
- User actions (`command`, `script`) run as `root` (administrators only, checked by rynasd from
  the forwarded user's system groups on create, change, delete, enable/disable and run now, and
  on restore of a revision, archive import and apply of a changeset that bring a different root
  task: `rynas_scheduler::domain::root_task_changes`) or a local user (uid 1000–59999; system accounts refused). The script
  (a command becomes `#!/bin/sh` + the line) is stored root:root 0700 in
  `/var/lib/rynas/tasks/<id>/run` and reaches the interpreter of its `#!` line on standard input
  (`StandardInput=file:`, opened by the service manager before it drops privileges): the user
  never gets a path to it and cannot change it. A root task whose command (or interpreter) is
  a file that someone other than root can change (the file or a folder above it) is refused.
- Internal actions (`snapshot`, `scrub`, `smart_test`, `recycle_cleanup`) run
  `rynasctl job run <id>`, which asks rynasd to start the task (`snapshot.run`, `btrfs.scrub`,
  `smart.test`, `smb.recycle-cleanup`: UPID, log, task panel), prints its log as it grows and
  exits with its result; SIGTERM (stop, `RuntimeMaxSec`) cancels it.
- Calendar: `OnCalendar=` checked for safe characters, then by `systemd-analyze calendar` (before
  staging and again by the apply); cron input (`m h dom mon dow`, `@daily`...) is converted
  (`@reboot` → boot trigger; a day of month and a day of week both restricted is refused: cron
  ORs them, systemd ANDs them).
- History (`/var/lib/rynas/scheduler.db`): one row per run from `$SERVICE_RESULT`, `$EXIT_CODE`,
  `$EXIT_STATUS`, `$INVOCATION_ID` and `ExecMainStartTimestamp`; the output (last 256 KiB of
  `journalctl -o cat _SYSTEMD_INVOCATION_ID=…`, read after `journalctl --sync`) is copied because
  the journal rotates. Caps: 100 runs and 100 skipped starts per task, 5000 rows in all.
- Notifications per task (`never`, `on_failure` (default), `always`; `notify_output` attaches
  the last 3500 characters of the output) through `rynas_notify::Notifier` (the engine): a failed
  run fires the condition (error), a success resolves it (the engine ignores resolutions of
  conditions that are not open), with `always` a success that resolves nothing is a oneshot info
  (`…:ok`). Keys: `snapshot:job:<job>` (category backup, source `snapshots`) for snapshot jobs,
  `scheduler:task:<id>` (category task, source `scheduler`) for every other task; fields `task`,
  `result`, `exit_code`. The rynasd tasks started by units (`rynasctl job run`) run as user
  `scheduler` and are skipped by the generic `task:<type>` watch: one notification per run.
- Timer states (`systemctl list-timers -o json`) and running units are read at most every 2 s
  (single flight).
- Live output (issue #12, `rynasd::scheduler_live`, pure parts in `rynas_scheduler::live`):
  `GET /api/v1/scheduler/tasks/{id}/live` follows the invocation of `rynas-task-<id>.service`
  that runs when the stream opens, whatever started it (timer, Run now, `systemctl`): its
  `InvocationID` from `systemctl show`, then `journalctl --all -o json --output-fields=MESSAGE
  --follow --lines=5000 _SYSTEMD_INVOCATION_ID=<id>` as a child of rynasd (`kill_on_drop`, no
  shell, cleared environment). Events: `run` (`LiveRun` {invocation_id, start_ms?}); `lines`
  (JSON array of strings, one journal entry each, carriage returns and escape sequences kept
  JSON-escaped, bytes that are not UTF-8 as U+FFFD; batched by 64 KiB, 500 entries or 150 ms);
  `end` (`LiveEnd` {ran}: the unit stopped or changed invocation, after the entries journald
  still had — `journalctl --sync`, then until 400 ms without entries, at most 2 s — or nothing
  was running, `ran: false`); `failed` ({code, message}: journalctl could not start
  (`journal_unavailable`) or stopped early (`journal_stopped`), or systemd did not answer when
  the stream opened (`state_unreadable`); the interface translates `code`, `message` is the
  technical detail in English; not `error`, the browser's own event name).
  The unit's state is read every second in a task of its own (`systemctl show`, 3 s limit); a
  read that fails is asked again at the next tick, never taken for "stopped". Before `end`, the
  entries already read are sent (while they come ≤ 50 ms apart, at most 20 000). A comment every 5 s keeps proxies open and makes a
  vanished client show up: the response body is dropped, the task that owns the child returns,
  the child is killed and reaped (test `closing_the_live_output_kills_journalctl`). Caps in
  rynasd: 4 streams per user, 32 in all (each one a `journalctl`); rynas-web counts the stream
  like `/events` (6 per session, oldest closed; 128 in all) and cuts it when the session ends.
  rynas-web never compresses `text/event-stream`, and the stream does not renew the session's
  idle timeout (like `/events` and `*/stream`). Read rights: those of the history (any
  signed-in user; a caller without a user shares one count). journald splits standard output
  at newlines, so a line rewritten with `\r` (`rsync -P`, `curl`) arrives when it ends (or at
  `LineMax=`, 48 KiB); the UI shows what follows the last `\r`. With `--dry-system`, "Run now"
  starts a scripted run of about 45 s (`scheduler_live::Demo`: rsync-like progress, a long line,
  a byte that is not UTF-8) that streams the same way and is recorded in the history at its end.
- UI (Task Scheduler): a running task's row has a "Live output" button; the history drawer lists
  the run going on now first and shows its live output when opened during a run (timer runs
  too). Follow keeps the newest line in view; the view keeps the last 5000 lines / 512 KiB
  (a note says when earlier lines are hidden); long lines wrap, no horizontal scroll; a dropped
  connection is opened again after 2, 4 … 30 s (the pause resets only after the stream stayed up
  30 s or ended normally; the view starts over from the backlog); a `failed` stream shows the
  error box with Retry. When the
  run ends the view gives way to its history entry (newest run, with the copied output).

Snapshots (key `snapshots`, `SnapshotsConfig` {jobs, system}):
- One btrbk configuration per job, `/etc/rynas/btrbk/<job>.conf` (managed header; checked with
  `btrbk -c <candidate> config print` before it replaces the current one): `timestamp_format long`
  (names `<job>.YYYYMMDDTHHMM`, local time, `_N` on collision), `snapshot_create always`, GFS
  retention as `snapshot_preserve` (`24h 14d 8w 12m`; presets standard/light/long) and
  `snapshot_preserve_min` (`latest`, `all`, `<n>h|d|w|m|y`), and the job lock
  `/run/lock/rynas-btrbk-<job>.lock`, also taken by rynas's delete and rollback (a held lock
  refuses with 409). The volume is the common ancestor of the subvolume and the snapshot
  directory (default `<parent of subvolume>/.snapshots/<job>`, created 0755 by the apply). Health:
  the subvolume is a btrfs subvolume and the directory is on the same filesystem (fs UUID).
- A job runs as task `snapshot.run` (`btrbk -c … run --format=raw`, summary of what was
  created and deleted, failure on any btrbk error).
- Listing reads the snapshot directory and `BTRFS_IOC_GET_SUBVOL_INFO` (unprivileged); nothing
  reads or enables qgroups. Deletion verdicts: the newest read-only snapshot of a job stays
  (`latest`: base of the next incremental send), writable entries and non-subvolumes are never
  touched; delete re-checks on a fresh scan under the job lock, then `BTRFS_IOC_SNAP_DESTROY`.
- Browse: descriptor walk from the snapshot (`O_PATH|O_NOFOLLOW`, same `st_dev`, `.`/`..`
  refused), read-only snapshots only. Restore: the live side is walked the same way (folders
  deleted since the snapshot are recreated); files are reflinked (`FICLONE`), owner, mode,
  extended attributes (POSIX ACLs) and times kept; `copy` writes `<name> (restored YYYY-MM-DD
  HHMM)<.ext>`, `replace` first renames the current version
  `<name>.rynas-before-restore-<stamp>`; nothing is overwritten.
- Rollback of a share: writable snapshot of the snapshot next to the subvolume, then
  `rename(2)` of the live subvolume to `<name>.rynas-rollback-<stamp>` and of the copy to its name
  (`RENAME_NOREPLACE`, the first rename undone if the second fails); refused on mount points and
  across filesystems. NFS clients must mount again (new subvolume).
- SMB previous versions: a job created for a share with SMB stages `shadow_copy` {enabled, the
  job's directory, prefix = job name}, which renders `shadow_copy2` with `shadow:format =
  %Y%m%dT%H%M`, `shadow:localtime = yes` (step 8); deleting the job turns it off.
- System restore points (`system` {enabled, subvolume `/`, snapshot_dir `/.snapshots/rootfs`,
  prefix `rootfs`, keep 10}): `/etc/apt/apt.conf.d/80rynas-snapshot` (no header: apt.conf has no
  `#` comments; the hash detects drift) runs `rynasctl snapshot system --reason apt …` as
  `DPkg::Pre-Invoke` (`|| true`: never blocks apt; works without rynasd): one
  `BTRFS_IOC_SNAP_CREATE_V2` read-only snapshot with a btrbk name, skipped when the source
  generation is not newer than the latest restore point (btrbk's `onchange`) or that one is less
  than 2 minutes old; the oldest beyond `keep` are deleted; reasons in
  `/var/lib/rynas/snapshots/system.jsonl` (500 lines). Rolling the system back (rename of
  `@rootfs`, kernel on the DOM) is a task on synodeb (`synodeb-dom sync --root`, crate module
  `rynas_btrfs::rootfs`, details in `docs/synodeb-integration.md`, S6) and a console
  procedure elsewhere.

`rynasd.service` gains `CAP_SYS_ADMIN` (subvolume deletion by btrbk and rynas) and `CAP_FSETID`
(restored setgid bits). The package installs `rynasctl` and recommends `btrbk, btrfs-progs`.
Development: with `--dry-system` the units, scripts and btrbk files go below the dry root, unit
commands are only logged, subvolumes are probed on the host read-only; the read-only systemd
questions (calendar, timers, journal, crontabs) are answered by the host.

Real check: `packaging/test-snapshots.sh` (Debian 13 container with systemd, loop-mounted btrfs,
btrbk 0.32.6, the real units): share + snapshot job through the API, apply (units, timer active,
`shadow_copy2`), run now through `rynasctl job run`, history and output from `rynasctl
task-finished`, listing, browse, restore copy/replace, retention preview, chain-safe delete,
rollback, a user task as a local user (exit code and output recorded, failure notification),
calendar/cron previews, system timers and crontabs, restore point from the apt hook
(deduplicated), removal of job and tasks with no drift left.

## API v1: Synology hardware and power schedule (P4)
Crates `rynas-hw` (the provider interface: `HardwareProvider` for status, `HardwareControl` for
actions and model data), `rynas-hw-synology` (the `synology` provider over synodeb's synohwd,
D-SYNOPLUG, `../plugins/synology.md`; built into rynasd today, behind the traits so it can move
into a plugin process) and `rynas-power` (the power schedule, any Debian machine). Two
configuration domains applied by rynasd: `synology.hw` (order 50, registered only on a
Synology: synology-nas platform driver bound and DMI naming Synology or a known model) and
`power.schedule` (order 45, after the scheduler whose tasks run the shutdown rules). Types in
`rynas_api_types::synology` and `rynas_api_types::power`. No new error code. The Synology
endpoints are the module's routes (D-MODULE, `rynas_module::Module::router`): rynasd nests them
under `/v1/modules/synology` only where the module is detected, rynas-web forwards
`/api/v1/modules/<id>/…` by prefix without knowing any module; elsewhere they answer 404
`not_found` like any unknown path, and on synodeb without Synology hardware every route answers
404 `not_found`. `/api/v1/hardware` (provider-neutral summary, the provider of the module that
knows the machine, `rynas_web::hardware::detect`) and the bay identify are the core's. The UI
shows the Hardware › Synology tab only when the live provider is `synology` or
`GET /modules/synology/settings` answers (G8d).

| Method | Path | Body | Response |
|---|---|---|---|
| GET | `/api/v1/modules/synology/status` | — | `SynologyStatus` {model, running, stale (older than 3 periods + 10 s, synohwd's rule), read_at_ms?, age_s?, period_s?, fan_duty_pct?, fan_fail, fans [{number, rpm?, alarm: ok\|stopped\|unknown}], status_led? off\|green\|green_blink\|orange\|orange_blink, bays [{number, present, powered, device?, temperature_c?, asleep}], cpu_temperature_c?, nvme/nic [{name, temperature_c?}], events [{at_ms?, text}], diagnostics {up_current_raw?}, boot?, led_schedule_supported, led_level_min?, led_level_max?, led_level_default?, led_level_now?, led_mode_now? normal\|reduced\|off (front LED chip, synodeb ≥ 4.8)} |
| GET/PUT | `/api/v1/modules/synology/settings` | `SynologySettings` {fan_mode low\|high\|full, fan_period_s 5–300, fan_min_duty_pct 0–99, hysteresis_c 0–20, thermal_shutdown, power_button poweroff\|log\|ignore, reset_button log\|ignore\|network_rescue, beep_on_start, beep_on_error, disk_leds, led_brightness 1–255, disk_standby_minutes 0–330, wol, ac_recovery, led_schedule "" or 168 × 0\|1\|2 (Sunday first, the vendor's format), led_reduced_level 0–7} | `SynologySettingsState` {applied, pending?, foreign_commands, platform {model, bays, fans, synohwd_running}}; PUT stages; 400 `invalid_value` out of range (synohwd would clamp: rynas refuses), also a reduced level outside the running synohwd's `led_level_min..=max` or a new schedule when its status has no LED chip, 400 `bad_request` for unknown choices (`command:` values are not accepted: reserved for rynas handlers) |
| POST | `/api/v1/modules/synology/beep` | `BeepRequest` {kind: short\|long} | 204: uP `2`/`3` through synohwd's FIFO; 503 `backend_unavailable` when synohwd does not read it, 409 `busy` when the FIFO is full |
| POST | `/api/v1/modules/synology/mute` | — | `MuteResult` {stopped_beep, acknowledged}: synohwd's beeps are single (no sequence it accepts stops one), so this acknowledges the open hardware notifications (their reminders stop) |
| POST | `/api/v1/hardware/bays/{n}/identify` | `IdentifyRequest` {duration_s? 1–300, default 30} or empty | provider-neutral (the hardware module's `HardwareControl`; 404 without one). Synology: 204, the bay's orange LED blinks (kernel `timer` trigger, else a software blink), green off, then both restored; 404 for a bay the model does not have |
| GET | `/api/v1/modules/synology/fan-curves` | — | `FanCurves` {model, active_mode (applied `fan_mode`), modes [{mode low\|high, curves [{class disk\|nvme\|cpu\|nic, points [{threshold_c, duty_pct}], shutdown_c}]}], readings [{class, sensor, temperature_c?}], duty_pct?}: the vendor's tables of the model (synohwd's `FAN_TABLES`/`MODEL_FAN_TABLES`) |
| GET/PUT | `/api/v1/power/schedule` | `PowerSchedule` {rules [{id, enabled, action startup\|shutdown, days [mon…sun], hour, minute, shutdown? {when_busy wait\|skip\|force, max_wait_min 1–720, check_storage, check_tasks, check_smb}}]} | `PowerScheduleState` {applied, pending?, rules [{id, pending?, task_id?}], next: `PowerNext`}; PUT stages the schedule and the scheduler tasks `power-off-<rule>` in one changeset; 400 `invalid_value`: ids, empty days, startup and shutdown at the same minute, a shutdown less than 10 minutes after a startup (across midnight and the week too), more than 50 rules |
| GET | `/api/v1/power/next` | — | `PowerNext` {next_startup_ms?, next_startup_rule?, next_shutdown_ms?, next_shutdown_rule?, time_zone, wake {supported, rtc?, armed_ms?, last_armed? {at_ms, wake_ms?, rule?, rtc?, reason boot\|shutdown, error?}, warning?}, last_boot? {boot_ms, cause scheduled_startup\|watchdog\|unknown, previous_shutdown_clean?}} of the applied schedule |
| GET | `/api/v1/system/power` | — | `SystemPowerState` {pending? {action restart\|shutdown, at_ms, by?}, warnings [{code raid_busy\|scrub_running\|task_running\|scheduler_task_running\|smb_open_files\|apt_running\|ups_on_battery\|boot_trial, subject?, op?, pct?, n?, text}]}; administrators only (rynasd checks too). See `../phase2/restart-shutdown.md` |
| POST | `/api/v1/system/power` | `SystemPowerRequest` {action restart\|shutdown, delay_min 0\|1\|5} | 202 `TaskStarted` (`system.restart` / `system.shutdown`: warnings logged, audit line, notification `power.manual_*`, `shutdown -r\|-P now\|+N`); 400 `invalid_value` (`delay_min`) |
| POST | `/api/v1/system/power/cancel` | — | 204 (`shutdown -c`); 409 `nothing_pending` |
| GET | `/api/v1/pc-backups/setup` | — | `ReceiveSetup` {account, filter, host, ssh_port?, volumes, problems [{code sshd_missing\|sshd_allow_list\|sudo_missing\|btrfs_missing\|filter_missing, subject?}]}; administrators only (all `/pc-backups` routes). See `../research/pc-backup.md` §10 |
| POST | `/api/v1/pc-backups/plan/adopt` | `AdoptRequest` {path} | `AdoptPreview` {path, subvolume, list, groups, other_entries, suggested_device?}; read only; 400 `invalid_value` (`path`) |
| GET | `/api/v1/pc-backups/targets` | — | `[PcTarget]` {device, description, path, public_key, key_fingerprint?, alert_days, alert_hours (0: alert_days counts), delete {allowed, keep_last, min_age_days}, retention {owner pc\|nas, gfs `Retention`}, ignored_groups, adopted, created_at_ms, state ok\|late\|waiting\|missing, snapshots, incomplete, last_received_ms?, groups, usage?, issues [{code late\|subvolume_late\|receive_failed\|receive_stuck\|low_space, subject?, since_ms?, free_bytes?, needed_bytes?}], bare_metal {ready, manifest_snapshot?, subvolumes, loader?, disks? [`pcagent::Disk`], layout? [{name, path, mount}], boot_copies? [{mount, dir, bytes, files, signature, skipped?}], missing, warnings [{code no_snapshots\|no_manifest\|manifest_invalid\|manifest_unsupported\|no_root\|subvolume_missing\|loader_unknown\|manifest_stale\|latest_run_incomplete, subject?}]}, free_bytes?, volume_bytes?, receiving, last_prune? {at_ms, deleted, interrupted, error?}, agent, runs (backups held: the runs of the detail), measure {task?, error?, error_at_ms?}, pc_size? {used_bytes, size_bytes, at_ms?} (0.9.13: the PC's own size from its manifest, the filesystems of the backed-up subvolumes; free, logical, whole filesystems)} |
| POST | `/api/v1/pc-backups/targets` | `PcTargetCreate` {device, description, path, adopt, public_key, alert_days, delete, alert_hours, retention, agent} (`agent`: a folder for rynas-agent over HTTPS: no key (400 `public_key` otherwise), no SSH account, `0700 root:root`, retention owner forced to `nas`) | 202 `TaskStarted` (`pcbackup.create`: account + sudoers, new subvolume or adopted folder, `authorized_keys`); 400 `invalid_value` (`device`, `path`, `public_key`, `alert_days`, `alert_hours`, `delete.*`, `retention.gfs.*`); 409 `already_exists`. With `retention.owner: nas` the key line gets `--delete-interrupted` instead of `--delete`: the PC can only add |
| GET / PUT / DELETE | `/api/v1/pc-backups/targets/{device}` | — / `PcTargetUpdate` {description, public_key, alert_days, delete, alert_hours, retention? , ignored_groups?, agent? (switch btrbk ↔ rynas-agent; snapshots kept, the chain goes on; with the agent the key line goes and retention is `nas`)} (missing: unchanged) / — | `PcTargetDetail` {target, list [`ReceivedSnapshot` {…, parent, size? {referenced_bytes, exclusive_bytes, read_at_ms, from_quota}, sent_bytes? (0.9.13: what the agent's compressed stream weighed)}], runs [{timestamp, created_ms?, snapshots, lacks, incomplete, referenced_bytes?, exclusive_bytes?}], sizes_from_quota, measure_plan? {pairs, walks, walk_tree_bytes, estimate_s, measured_here} (0.9.13: what Measure would do and about how long; `../research/pc-backup.md` §11.12.1), key_line?, key_commands, client_config, test_commands (the SSH steps of btrbk: empty for agent folders), manifest_hook (btrbk PCs with rynas-agent: a systemd drop-in for `btrbk.service` running `rynas-agent manifest --quiet`, shown only; empty for agent folders)} (`?host=` for the PC's snippets) / 202 (`pcbackup.update`) / 202 (`pcbackup.remove`: key gone, folder kept); 404 `not_found` |
| POST | `/api/v1/pc-backups/targets/{device}/usage` | — | 202 (`pcbackup.usage`: the space by neighbours, `../research/pc-backup.md` §11.12; single-flight, idle priority, cancellable; progress weighted by the expected time of each part; the first measure of a subvolume searches its newest snapshot in full: the page asks first with `measure_plan`; each compared pair is kept as it ends, so a stopped or failed measure is taken up without comparing it again; a snapshot deleted or received meanwhile makes it list the folder again and go on, at most 4 times, a fifth change ends it partial; started by rynas when an agent backup run that received something is over, or by the hourly pass when that run never reported its end) |
| GET | `/api/v1/pc-backups/targets/{device}/browse?snapshot=&path=` | — | `SnapshotListing`; 400 `invalid_value` (`snapshot`, `path`) |
| POST | `/api/v1/pc-backups/targets/{device}/copy-out` | `CopyOutRequest` {snapshot, path, destination} | 202 (`pcbackup.copy_out`, reflink or copy, never overwrites); 400 `invalid_value` (`destination`, `path`) |
| POST | `/api/v1/pc-backups/plan/retention` | `PcRetentionPlanRequest` {device, retention, delete} | `PcRetentionPreview` {items [{name, group, keep, reason parent\|floor\|recent\|hourly\|daily\|weekly\|monthly\|yearly\|future\|interrupted\|expired}], delete, frees_at_least_bytes?}; read only; 400 `invalid_value` (`retention.gfs.*`), 404 (`device`). See `../research/pc-backup.md` §11.8 |
| POST | `/api/v1/pc-backups/targets/{device}/prune` | — | 202 (`pcbackup.prune`: one retention pass now, under the folder's lock, at most 50 deletes; also after every receive and on rynasd's own timer when a snapshot is due to go); 409 `conflict` when the PC owns retention |
| POST | `/api/v1/pc-backups/targets/{device}/sizes?again=` | — | 202 (`pcbackup.sizes`: `btrfs filesystem du -s` of each snapshot not measured yet, idle I/O, cancellable; nothing to do with quota groups on) |
| DELETE | `/api/v1/pc-backups/targets/{device}/snapshots/{name}` | — | 202 (`pcbackup.delete_snapshot`, under the folder's lock); 409 `conflict` (`snapshot`: the parent of the next incremental send), 409 `busy` (an interrupted receive while a receive runs), 404 |

Internal only (rynasd, never forwarded, called as root by `rynasctl power scheduled-shutdown
<rule>`): `POST /v1/power/schedule/rules/{rule}/shutdown` (202 `TaskStarted`, task
`power.shutdown`).

Synology settings (`synology.hw` → `/etc/synohwd.toml`):
- Managed header and hash (drift), every key written in synohwd's order. Apply: `systemctl
  restart synohwd` (synohwd has no reload: SIGHUP stops it), health: unit active.
- Import (first read, drift import): synohwd's own lenient reading of the file (wrong type →
  default, integers clamped, unknown keys ignored); `command:` actions rynas does not manage are
  reported in `foreign_commands` and replaced by the default on the first apply. The reset
  button's `network_rescue` is `command:/usr/libexec/rynas/rynasctl net reset-button` (D-NET).
- `synology.hw` is the only writer of `/etc/synohwd.toml` and the owner of the reset-button
  network rescue (`network.rescue` reflects it read-only). At the start of rynasd it adopts
  the file once (network rescue on by default) and folds in the `# BEGIN rynas network` block
  older versions of `network.rescue` wrote (see the networking section).
- Actions use `HardwareControl`: FIFO commands are validated like synohwd's `check_cmd`
  (`V<nn>` or one of `2-9:;DRtuqpsrlk@AB`, never `1`/`C`), written with a non-blocking open.
  Bay LEDs are LED class devices (`syno:{green,orange}:diskN`), not uP commands; synohwd's LED
  loop only rewrites a bay when its wanted state changes, so identify can borrow and restore it.
- Notifications: the existing hardware watch of rynas-web (fan alarms, `fan_fail`, stale
  provider, temperatures) plus `hardware:thermal:<sensor>` (critical, "thermal shutdown
  imminent", 2 °C below the model's shutdown threshold, 3 °C hysteresis). synohwd's own "fan
  failure"/"fans ok again" forwards (synodeb `notify`, S1) map to the same key
  `hardware:fan_fail`, so one condition is one notification.

Power schedule (`power.schedule`):
- Times are the system time zone's wall clock. A time that does not exist on the
  spring-forward day happens right after the gap (02:30 → 03:30), one that exists twice on the
  fall-back day happens once, at the first occurrence (the same rule as systemd timers).
- Shutdown rules are internal scheduler tasks (`TaskAction::power_shutdown {rule}`, calendar
  `Mon,Tue *-*-* 23:30:00`, `Persistent=false`: a shutdown missed while off never happens at
  the next boot; `RuntimeMaxSec` = wait + 10 min). They are created, changed and deleted with
  the schedule (the scheduler API refuses to create one and answers 409 to a delete). The unit
  runs `rynasctl power scheduled-shutdown <rule>`, which follows rynasd's task
  `power.shutdown`: checks (RAID resync/recovery/reshape/check from `/proc/mdstat` and rynas
  scrubs; other running rynas tasks and scheduler units; SMB open files from `smbstatus -L
  --json`), then the rule's policy (`wait`: re-check every minute up to `max_wait_min`, then
  skip; `skip`; `force`) and `systemctl poweroff`. Skips and shutdowns are notifications
  (category system, source `power`).
- Startup: `rynas-power-wake.service` (generated, `Type=oneshot`, `RemainAfterExit=yes`,
  `After=synohwd.service` so it stops — and arms — before synohwd's shutdown hook reads the
  alarm and sends `s`/`r` to the microcontroller; pulled in by
  `multi-user.target.d/rynas-power.conf`). `ExecStart=`/`ExecStop=` run `rynasctl power
  arm-wake --boot|--shutdown`, which reads `/etc/rynas/power-schedule.json` (written by the
  apply), computes the next startup (at least 2 minutes ahead) and runs `rtcwake -d <rtc> -m
  no -t <epoch>` (`-m disable` without startup rules; sysfs `wakealarm` when `rtcwake` is
  missing). The RTC is the Synology S-35390A (`…-0030`) when present, else `rtc0`. It works
  without rynasd and never fails the unit; every stop arms (manual, scheduled, UPS), every
  start re-arms. The apply restarts the unit (new rules in the RTC at once).
- Boot record (`/var/lib/rynas/power/state.json`): a new `boot_id` at `--boot` records the
  boot time, its cause (watchdog `bootstatus` & 0x20; scheduled startup when the boot began
  between 1 min before and 10 min after the armed alarm; otherwise unknown: power button,
  WoL and AC recovery are indistinguishable) and whether the previous boot ended with a clean
  shutdown (`ExecStop=` ran; a restart within the same boot does not count).
- No RTC or no `wakealarm`: `wake.supported = false` with a warning; shutdown rules still work.

rynasd options: `--hw-root` (root of `/sys`, `/proc`, `/run/synohwd`, default `/`; also passed to
the generated wake unit as `rynasctl … --root`), hidden `--poweroff-command` (tests).
`rtcwake` comes with util-linux (essential on Debian 13).

Real check: `packaging/test-synology.sh` (Debian 13 container with systemd, a fake DS920+ tree
with LEDs and an RTC below `/srv/fakehw`, a fake synohwd unit reading the FIFO, an `rtcwake`
shim that only writes the fake RTC, an `smbstatus` shim, a fake poweroff; the host's RTC and
power state are never touched): settings applied and synohwd restarted, beeps through the FIFO,
identify and restore of the LEDs, fan curves, the schedule with its task and timer, the alarm
armed at apply and at every stop, the next times, a scheduled shutdown skipped while SMB files
are open and done when idle, removal with no drift left.
## API v1: UPS (P6)
D-UPS, choices in `../research/ups.md` (section "Generic backend"). Status from NUT's upsd, read
by rynas-web (non-root); policy settings, battery test, on-battery watcher and pre-shutdown stop
in rynasd (`crates/rynasd/src/ups.rs`). Backend (`UpsBackend`): **`nut`** wherever `/etc/nut`
has `nut.conf` or `upsd.users` (any Debian with the `nut` package), **`synodeb`** where
`/etc/synodeb/ups.conf` exists (`../synodeb-integration.md`, S2–S4), else `not_installed`. The
upsd protocol client is the crate `rynas-nut` (shared by both daemons).

| Method | Path | Body | Answer |
|---|---|---|---|
| GET | `/api/v1/ups` | — | `UpsStatus` {link connected\|not_configured\|unreachable, name?, flags [OL, OB, LB, CHRG, DISCHRG, RB, FSD…], battery_charge_pct?, battery_runtime_s?, load_pct?, input_voltage_v?, output_voltage_v?, manufacturer?, model?, serial?, beeper?, battery_date?, test_result?, driver?, commands [the `test.battery.*` instant commands of `LIST CMD`], read_at_ms}; served by rynas-web (last reading if younger than 5 s) |
| GET/PUT | `/api/v1/ups/settings` | `UpsSettings` {safemode_after_s? (60–86400, whole minutes; null = off), pre_safemode_timeout_s (10–900, default 120)} | `UpsSettingsState` {available, backend nut\|synodeb\|not_installed, applied, pending?}; PUT stages `ups.safemode`; 404 `not_found` when NUT is not installed |
| POST | `/api/v1/ups/test` | `BatteryTestRequest` {test quick\|deep\|stop} | 202 `TaskStarted` (task `ups.test`); 404 when NUT is not installed |
| POST | `/api/v1/ups/install` | — | 202 `TaskStarted` (task `ups.install`: `apt-get install nut` through the transient `rynas-apt` unit, then a check that `nut.conf` and the drivers are there); administrators only (rynasd checks too, 403 `forbidden`); 409 `already_exists` when NUT is installed, 409 `conflict` with a module's UPS layer |
| POST | `/api/v1/ups/update-nut` | — | 202 `TaskStarted` (task `ups.update-nut`: `apt-get install --no-remove` of the apt candidate of `nut-server`/`nut-client`, else `-t <codename>-backports` when a configured backports suite has it, else rynas's NUT packages from `/var/lib/rynas/packages` or downloaded from the fixed release `nut-2.8.5-0rynas1` (every pinned file with its SHA-256, 16 MiB cap; a download error fails the task with the reason), through the transient `rynas-apt` unit, then udev rules applied to the plugged-in UPS, failed driver units reset, version checked, detection report dropped); only while `UpsDeviceState.nut_update.source` is set; administrators only (403 `forbidden`); 409 `conflict` with a module's UPS layer, without NUT, when nothing needs or brings a newer NUT, when the packages are missing, or when apt's simulation fails (e.g. it would remove `nut-snmp`) |
| GET/PUT | `/api/v1/ups/device` | `UpsDeviceConfig` {name (default `ups`), device `UpsDevice` {driver, port, options [{key, value?}]}, take_over [ups.conf sections]} | `UpsDeviceState` {backend, blocked? nut_missing\|synodeb_too_old, nut_version?, applied?, pending?, foreign [`UpsSection` {name, driver?, port?, conflict}], drivers_running, detect? (last `UpsDetectReport`), nut_update? `UpsNutUpdate` {version, source? apt\|rynas (null: rynas's packages are not in `dir`), dir} (only when the last detection skipped a setting for its NUT version, plain NUT only)}; PUT stages `ups.device` (409 `conflict` with `field` `take_over` for a section in the way, 409 when blocked) |
| POST | `/api/v1/ups/detect` | `UpsDetectRequest` {device? (test only this one), stop_drivers} | 202 `TaskStarted` (task `ups.detect`; the report lands in `GET /api/v1/ups/device`); 409 `busy` while one runs |
| GET | `/api/v1/ups/drivers` | — | `Vec<NutDriver>` {name, manufacturers} (installed drivers, manufacturers from NUT's driver.list) |
| POST | `/api/v1/ups/plan/device` | `UpsDeviceConfig` | `UpsSetupPlan` {files [{path, before?, after, removed}], commands, conflicts} (no side effects, passwords masked) |

- Install NUT (2026-11-11): without NUT and without a module layer, the "UPS service not
  running" card of Hardware › UPS has an **Install NUT** button (administrators only); the other
  cards point to it. The task installs the Debian metapackage `nut` (`nut-server` + `nut-client`:
  upsd, upsmon, upsc, drivers in `/lib/nut`) and starts nothing itself: Debian ships
  `MODE=none` and no UPS; its maintainer scripts enable the units, which then either sit idle or
  fail to start for lack of a UPS (`nut-server`/`nut-monitor` failed is normal here), and with
  no `MONITOR` line upsmon never shuts the machine down;
  "UPS setup" then writes `MODE`, the UPS and upsmon and enables/restarts the units. The backend
  is read from the files at every request, so the pages flip without restarting rynasd (the
  cached NUT version is cleared). `--dry-system` writes Debian's default files below the dry
  root instead. After the package install the task applies NUT's udev rules to a UPS already
  plugged in (`udevadm control --reload-rules`, `udevadm trigger --subsystem-match=usb
  --action=change`, `udevadm settle --timeout=30`; otherwise the device stays root-only and
  the drivers fail with "insufficient permissions") and resets failed `nut-driver@` units.
- Update NUT (D-UPS-NUT, 2026-11-11): "Install NUT" stays on the distribution's package; only
  when a detection skipped a setting for its NUT version (USB `0925:1234` needs 2.8.5, trixie
  has 2.8.1) does the wizard offer **Update NUT to X** (`/api/v1/ups/update-nut`): from an apt
  candidate, else a configured `trixie-backports`, else rynas's rebuild of Debian's NUT for
  Debian 13 (`packaging/nut/`, built once, release `nut-2.8.5-0rynas1`, from
  `/var/lib/rynas/packages` or downloaded and checked against the pinned SHA-256).
  With a module's UPS layer, or when rynas has nothing to install, the note only says a newer
  NUT is needed. `--dry-system`: `FAKE_NUT_VERSION=2.8.1` (tools/ui-audit) starts with an old
  NUT and the update writes the new version into the dry root's `/etc/nut/fake-version`.
- upsd `127.0.0.1:3493` (`rynas-web --upsd`, `rynasd --upsd`), plain-text protocol `LIST UPS`,
  `LIST VAR <ups>`, `LIST CMD <ups>` (first UPS; a refused `LIST CMD` gives no commands), 2 s
  bound, no login, no child process. rynas-web polls every 5 s only while an `/events` stream
  listens (30 s while no UPS answers); `ups.status` on `/events` on change or every 60 s;
  `resync` `{"stream":"ups"}`.
- `ups.safemode` (registered everywhere):
  - nut: the rynas file `/etc/rynas/ups.conf` (whole file, header) with `SHUTDOWN_AFTER=<s>`
    (0 = off) and `STOP_TIMEOUT=<s>`. No reload: rynasd's watcher reads it at every power event.
  - synodeb: a `# BEGIN rynas ups` block of `/etc/synodeb/ups.conf` with `SAFEMODE_AFTER=<s>`
    and `PRE_SAFEMODE_TIMEOUT=<s>`; other assignments of the two keys outside the block are
    dropped, the rest stays synodeb's. No reload: `synodeb-ups` reads the file at every event.
  Import: the shell's view (last assignment wins). Low battery always ends in a shutdown
  (upsmon, as the admin configured it) or Safe Mode (synodeb, LOWBATT and OB+LB).
- Watcher (nut only; rynasd, every 5 s, 30 s while no UPS answers; never under `--dry-system`
  without `--upsd`): notifications "UPS on battery" / "UPS back on mains power" (category ups);
  OB for `SHUTDOWN_AFTER` → pre-shutdown stop (reason `waittimeup`, within `STOP_TIMEOUT`) then
  `upsmon -c fsd` (`systemctl poweroff` and an error notification if upsmon refuses); OB+LB or
  FSD → pre-shutdown stop only (`lowbatt`/`fsd`; upsmon shuts down by itself). Once per outage;
  an unanswered reading changes nothing.
- `ups.test`: the result before (`ups.test.result`, or `synodeb-ups test result`), the command,
  then the result every 10 s until it changes to an outcome (quick ≤ 5 min, deep ≤ 3 h); "error",
  "fail", "abort" fail the task; cancel sends stop.
  - nut: the UPS must list the command; `INSTCMD <ups> test.battery.start.quick|deep` /
    `test.battery.stop` after `USERNAME rynas` + `PASSWORD`. The upsd user is a managed block
    (`# BEGIN rynas ups`) of `/etc/nut/upsd.users`: `[rynas]`, `password`, one `instcmds` line per
    test, nothing else; mode and owner of the file kept. The password (32 letters/digits) is
    generated once into `/etc/rynas/nut-upsd.secret` (root 0600) and never logged. The block is
    written only at a test, when missing or changed (drift is put back), then upsd reloads
    (`systemctl reload nut-server.service`, else `upsd -c reload`). A `[rynas]` section outside
    the block fails the task instead of being overwritten.
  - synodeb: `synodeb-ups test quick|deep|stop`.
  - `--dry-system`: logged only, except the nut backend with an explicit `--upsd` (a test upsd:
    the block goes to the dry root, the reload is logged, INSTCMD is sent).
- Pre-shutdown stop (`stop_work`): critical notification "UPS shutdown: <reason>" (nut) or
  "Safe Mode: <reason>" (synodeb), queued rynas tasks cancelled first (a freed slot would start
  them), then running ones (not `config.*`), running scheduler units stopped, within the budget
  (synodeb hook 25 s, nut `STOP_TIMEOUT`). After the stop for the time on battery, upsd is read
  again: mains back meanwhile means no shutdown.
  Internal only (root peer, `rynasctl ups safe-mode <reason>` from
  `/etc/synodeb/ups-pre-safemode.d/50-rynas`, a link the Synology module makes at the start of
  rynasd to `/usr/lib/rynas/modules/synology/ups-pre-safemode`, shipped in the package):
  `POST /v1/ups/safe-mode` {reason} → `SafeModeReport` {cancelled_tasks, stopped_units}. The
  hook is bounded to 40 s and exits 0 without doing anything when `rynasd.service` is not active.
- Scheduled battery test: a Task Scheduler command task as root running `rynasctl ups test
  quick` (or `deep`); `rynasctl ups test quick|deep|stop` starts `ups.test` through rynasd on
  either backend and follows it to its outcome (exit status = result).

## API v1: file manager (P5)
`/api/v1/files/<route>` ⇄ `/v1/files/<route>`, every method, SynoFile's route names and JSON
shapes; every signed-in user (rynasd runs each request in `rynas-files-worker` as the session's
Linux user; administrators keep `CAP_DAC_READ_SEARCH`, `CAP_DAC_OVERRIDE` and `CAP_FOWNER`
under a Landlock ruleset that allows writes in the shares only); bodies stream both ways (uploads up
to 80 MiB per request). Route table, security model, deviations and error codes:
`../plugins/files.md`. The worker crate has its own lock file:
`cargo test --manifest-path crates/rynas-files-worker/Cargo.toml`.

## API v1: network (P4)
Crate `rynas-net` (D-NET, design in `../research/network.md`), served by `rynasd`
(`crates/rynasd/src/network.rs`) and forwarded by `rynas-web` with the session user and the
**local address of the session's TCP connection** (internal header `x-rynas-local-addr`,
`getsockname` captured when the connection is accepted: `crates/rynas-web/src/conn.rs`). Types
in `rynas_api_types::network`. Session, CSRF and error rules of steps 4 and 6; no new error code.

Phase 1 scope: read-only inventory of everything; edits (IPv4 static/DHCP, gateway, DNS, MTU)
only on interfaces that systemd-networkd manages or may manage (Ethernet ports, not enslaved,
networkd running); ifupdown and NetworkManager interfaces are read-only until adopted.

| Method | Path | Body | Response |
|---|---|---|---|
| GET | `/api/v1/network/interfaces` | — | `Vec<NetInterface>` {name, index, kind, physical, mac, mtu, max_mtu, oper_state, carrier, speed_mbps, duplex, driver, addresses, dns, backend networkd\|ifupdown\|network_manager\|none, managed_by_rynas, editable, read_only_reason, config_file, applied, pending, ifupdown (stanzas), link_local_v4, management, bond?: `BondStatus` {mode, active_member, members [{name, link_up, speed_mbps, link_failures, active, aggregator_id, mac}], aggregator_id, partner_mac, lacp_ok}}; a bond the user stages appears before it exists (`pending` only) |
| GET | `/api/v1/network/state` | — | `NetworkState` {hostname, services, routes, dns, trial?, lkg_revision?, last_rollback?, pending, management_interface?, ifupdown_adoptable, timeout_default_s/min/max, read_at_ms} |
| PUT | `/api/v1/network/interfaces/{name}` | `InterfaceConfig` {ipv4 dhcp\|static\|disabled, addresses, gateway?, dns, mtu?} | `NetInterface` (stages the session user's change; staging the applied value drops it). With `bond`: `BondConfig` {members, mode active-backup\|balance-alb\|802.3ad\|balance-xor\|balance-tlb\|balance-rr\|broadcast, hash_policy?, lacp_rate slow\|fast, primary?, miimon_ms (100), mac? (default: the member that holds an address, else primary, else first), min_links?, updelay_ms?, downdelay_ms?} stages a new or changed bond `bond0`–`bond99` (the members' own staged changes are dropped; ports that leave get IPv4 disabled); 400 `invalid_value` with `field` (`bond.members`, `bond.primary`, `bond.hash_policy`, `mtu`...), 404, 409 `conflict` (read-only interface) |
| DELETE | `/api/v1/network/interfaces/{name}` | — | 204: stages the deletion of a bond rynas manages (the member with the bond's MAC takes its settings and DHCP identity, the others IPv4 disabled), or drops a bond only staged; 404 (D-BOND, `../research/network.md` §3.7) |
| POST | `/api/v1/network/discard` | — | 204 |
| POST | `/api/v1/network/apply` | `NetApplyRequest` {timeout_s? (60–600, default 120), skip_test, comment} | 202 `NetApplyStarted` {task_id, token?, deadline_ms, timeout_s, candidate_urls, management_touched}; 400 `invalid_value` (validation, zero management paths, skip_test on the management interface), 409 `nothing_pending` |
| POST | `/api/v1/network/confirm` | `NetConfirmRequest` {token} | `NetConfirmed` {revision}; 400 `invalid_value` (wrong token); 409 `conflict` (not over the new network, too late), `nothing_pending`. A migration done at boot (`adopt_at_boot`) has no token: any administrator keeps it with an empty token, over an address of the NAS |
| POST | `/api/v1/network/rollback` | — | 202 `TaskStarted` (task `network.rollback`); also cancels an adoption planned for the next boot; 409 `nothing_pending` |
| GET / PUT | `/api/v1/network/rescue` | `RescueSettings` {mdns_service} | `RescueInfo` {mdns_name, mdns_active, link_local [{interface, mac, address, active}], reset_button?: `ResetButton` {module, configured, pending?}, settings, pending?} (PUT stages the key `network.rescue`; apply with `/config/apply`). The reset button exists only where a hardware module has one (`Module::reset_button`: on a Synology a reflection of `synology.hw`) and is read-only here; a PUT with `reset_button` answers 400 `invalid_value` |
| POST | `/api/v1/network/adopt` | `NetAdoptRequest` {mode now\|next_boot, timeout_s?, confirm} | `now`: 202 `NetApplyStarted` (task `network.adopt`); `next_boot`: 200 `NetAdoptScheduled` {revision, interfaces}; 400 `confirmation_required`, `invalid_value` (bridges/VLANs/static IPv6 and bond options rynas does not understand are not migrated; bonds are, with their MAC and DHCP identity) |
| GET | `/api/v1/network/revisions` | — | `Vec<NetRevision>` {id, ts_ms, author, comment, kind snapshot\|apply\|adopt\|rescue\|restore, interfaces, backend, good, lkg}, newest first |
| POST | `/api/v1/network/revisions/{n}/restore` | `NetRestoreRequest` {timeout_s?} | 202 `NetApplyStarted` (task `network.restore`, a timed trial like an apply) |
| POST | `/api/v1/network/diagnostics/ping` | `PingRequest` {host, count? 1–10, interface?, size?, dont_fragment} | `DiagnosticResult` {tool, ok, exit_code?, output (64 KiB), duration_ms, report?} |
| POST | `/api/v1/network/diagnostics/traceroute` | `TracerouteRequest` {host} | `DiagnosticResult` (`mtr --json` → `report`, else `traceroute`, else `tracepath`) |
| POST | `/api/v1/network/diagnostics/dns` | `DnsLookupRequest` {name, record_type?, server?} | `DiagnosticResult` (`resolvectl query`, `dig`, `getent`) |

Internal only (rynasd socket, called by `rynasctl`): `POST /v1/network/events/flush` (queued
notifications to the engine; rynasd also collects them at start and every minute).

The transaction (`rynas_net::txn`):
1. **Validate**: addresses are host addresses (not network/broadcast, loopback, link-local,
   multicast), prefix 8–32, gateway inside one of the interface's subnets and not its own
   address, DNS unicast, MTU 576..driver `max_mtu`, no subnet on two interfaces (rynas's and
   the others' static addresses), **at least one management path** (a port keeping an IPv4
   configuration). The interface of the session (from the local address) is the management
   interface: when the change touches it, or it is unknown (loopback, a proxy), the timed test
   cannot be skipped.
2. In the task: duplicate address check of new addresses (`arping -D`, iputils), **snapshot**
   of every governed file (rynas `.network` files, `/etc/network/interfaces`, the target's
   paths) with the observed MTU/static addresses/gateway of the interfaces, stored as a
   revision (`/var/lib/rynas/net/revisions/<n>.json`, files inline with SHA-256; 50 kept, the
   last known good and the trial's always); the target revision; **trial marker**
   `net/trial.json` (token stored as SHA-256, fsync).
3. **Rollback timer**: `systemd-run --unit=rynas-net-rollback --on-active=<N>s --collect
   rynasctl net rollback --reason timeout`, armed before any file changes (if it cannot be
   armed nothing changes).
4. **Files** written atomically (`.rynas-new` + rename + fsync of the directory):
   `/etc/systemd/network/05-rynas-<iface>.network` with the managed header. Prefix `05-`, not
   the `30-` of the research note: networkd applies the first matching file in lexical order,
   so rynas's must sort before the synodeb image's `10-lan10g`/`20-lan`/`99-fallback` (kept
   untouched). Every file has `LinkLocalAddressing=yes` and `IPv4LLStartAddress=169.254.x.y`
   (x = 1 + (mac[3] xor mac[4]) mod 254, y = mac[5]); DHCP files `UseHostname=no`.
   `networkctl reload` + `networkctl reconfigure` of the touched links.
5. **Verify** for up to 20 s: static addresses present, removed ones gone, MTU (the old MTU
   when the file sets none), default route through the gateway; **repair** what networkd
   leaves (it does not reset an MTU when `MTUBytes=` disappears — the netplan LP#1768802
   lesson; old addresses only once the new ones are up). A failed verification restores the
   snapshot at once (task error, rollback report `verify_failed`).
6. **Wait** for `POST /network/confirm`: the token, before the deadline (counted on the boot
   clock, `CLOCK_BOOTTIME` of the boot the trial began in, like the timer: an NTP step during
   the trial neither ends it early nor stretches it; `Marker.boot_id`/`deadline_boot_ms`,
   `Engine::trial_expired`), and — when the change
   touches the management interface or removes addresses — a local address that exists after
   the change (not loopback, not a removed address): the confirmation came over the network as
   it is now. Confirmed: timer stopped, the target becomes the last known good, the staged
   changes it applied are dropped. Not confirmed: the timer runs `rynasctl net rollback` (works
   without rynasd, under the store's `flock`), which restores the snapshot, repairs (also
   re-adding addresses and the default route by hand) and verifies again; report in
   `net/last-rollback.json` and a notification (`network:rollback`, warning; critical when the
   restored state cannot be verified). rynasd's task rolls back by itself only if the timer did
   not fire 20 s after the deadline (`--dry-system`: at the deadline, there is no timer).
   Cancelling the task rolls back too.

Safety net (units in `packaging/systemd/`, enabled by the package, not started at install):
- `rynas-net-guard.service` (`DefaultDependencies=no`, `Before=systemd-networkd.service
  networking.service`, only when `net/trial.json` or `net/boot-adopt.json` exists): an
  interrupted trial is undone **before networkd starts** (files and unit enablement only,
  report `boot_guard`); a migration planned for this boot is carried out (see below).
- `rynas-net-watchdog.timer` (5 min after boot) → `rynasctl net watchdog`
  (`TimeoutStartSec=3h15min`): healthy = a port with a cable has a routable IPv4 address with
  a gateway that answers ping, or else ARP (many firewalls and VRRP addresses never answer
  ping: a neighbour entry the kernel resolved during the ping counts; `DELAY`/`PROBE` are
  waited for up to 8 s), or no default route at all. **Settings that worked before
  this boot** = the files of the last known good revision **and** the digest of the whole
  network folder (`/etc/systemd/network`, `/etc/network/interfaces` and `interfaces.d`)
  recorded when it was committed (`Revision.digest`: a foreign `10-foo.network` or an
  `interfaces.d` stanza added later breaks the match), or the digest of the files found
  healthy before (`net/healthy.json`, written by the watchdog and by rynasd's minute check
  when the files changed or boots without network are still counted for them, never again
  while they stay the same, never during a trial). They are kept: warning
  `net.unreachable` (firing, key `network:unreachable`), quiet signal `Signal::Unreachable`
  (orange LED, no beep), a check every 30 s, resolved (`net.reachable`) at the first healthy
  check. **Bounded fallback** (a NAS moved to another network or whose subnet changed would
  otherwise stay unreachable, and generic Debian has no reset button): after **2 hours with a
  cable and no healthy network** (cables pulled restart the count; at most 3 hours of
  watching), or at the **3rd boot in a row** that finds these files unhealthy (6 checks in a
  row; `net/unreachable-boots.json`, keyed by the folder digest, reset by any healthy check),
  the watchdog **adds** reachability instead of replacing the settings: DHCP and link-local on
  every port (the factory network) with the static IPv4 addresses running now kept on their
  port (a bond's or bridge's on its first physical member; a VLAN's not) in `[Address]`
  sections with `DuplicateAddressDetection=ipv4` (configured only if no other host answers
  for the address: never a duplicate on the new network) and their gateway as a `[Route]`
  with `Metric=2048`, behind DHCP's default route (1024) and still used without a DHCP
  server. A blackout loses nothing (same address, same gateway), a moved NAS gets an address
  and a gateway from the new network. Notification `net.rescue_kept` (critical), long signal;
  the previous settings are a revision to restore. The rescue file reads back as DHCP (the
  kept lines are not settings: the next change of that port drops them). **Settings never
  confirmed healthy**: after 6 unhealthy checks in a row (30 s apart, within 10 min; a healthy
  check cancels) the last known good revision is restored if the files differ from it (30 s
  to come up), then the **rescue configuration** (DHCP + link-local on every port, foreign
  `.netdev` suspended, ifupdown put aside); notification `network:watchdog` critical, long
  signal of the hardware module (`rynas_net::rescue::Feedback`, `Module::rescue_feedback`: on
  a Synology a long beep + orange LED through synohwd's FIFO; silent elsewhere). No cable on
  any port: never a change. A trial or a new last known good revision during the wait stops
  it, and it is checked again under the lock right before restoring or rescuing (a trial
  started meanwhile is never dropped). The signal (marker `/run/rynas/net-signal`) ends with
  `Signal::Clear` when the network is healthy again (watchdog, or rynasd every minute) or when
  an administrator acknowledges a notification of `network:watchdog|unreachable|reset`
  (rynasd watches the notification engine's changes); on a Synology the status LED gets back
  the code synohwd shows (see the Synology module).
- Reset button (Synology): **one owner**. `/etc/synohwd.toml` has a single writer, the
  `synology.hw` key (`PUT /api/v1/modules/synology/settings`, `reset_button:
  network_rescue` = `reset_button = "command:/usr/libexec/rynas/rynasctl net reset-button"`);
  `network.rescue` keeps the Avahi file and the link-local settings and only reflects the
  button (`RescueInfo.reset_button`, the module's `Module::reset_button`). Default on a Synology:
  network rescue on — at the first start of rynasd where `/etc/synohwd.toml` exists and
  `synology.hw` was never applied, rynas adopts the file (what synohwd runs with + network
  rescue; kept off if an older `network.rescue` had `reset_button: false`). Migration: up to
  this change `network.rescue` wrote the line as a `# BEGIN rynas network` block of the same
  file (two writers: drift on every apply, last writer wins); at start, a file that still has
  the block is rewritten by `synology.hw` with the button setting the block had, without the
  block (one revision, synohwd restarted once). The microcontroller reports one event per press,
  so the gesture is a **double press within 10 s** timed in `/run/rynas/net-reset-press`
  (presses closer than 1 s are one press): first press = signal `PressAgain` (Synology: short
  beep + orange blink), second = signal `Restoring` (long beep) + factory network (as the rescue configuration), the previous settings kept as a
  revision to restore.
- Avahi: `/etc/avahi/services/rynas.service` (`_rynas._tcp` and `_http._tcp`/`_https._tcp` on
  `--web-port`); avahi-daemon publishes `<host>.local` itself. `network.rescue` is applied with
  its defaults at the first start of rynasd (stored values of older revisions with
  `reset_button` are read without it).

ifupdown adoption: `/etc/network/interfaces` (with `source`/`source-directory` includes) is
parsed and shown read-only (method, address + netmask, gateway, dns-*, mtu, bond-*,
bridge_ports, vlan-raw-device, other options). "Let rynas manage" generates equivalent networkd
files with the **same addresses** (bonds, bridges, VLANs and static IPv6 refuse the migration
in phase 1); `interfaces` becomes loopback-only and the original goes to
`interfaces.rynas-bak`. Live: `systemctl stop networking` (ifdown with the old file), files,
flush, networking disabled, networkd (and resolved when installed) enabled and restarted, timed
confirmation; rollback: `interfaces` back, networkd stopped and disabled, `ifdown --force` +
flush, networking enabled and restarted, verified against the ifupdown file. `next_boot`: the
target is stored and the boot guard switches at the next boot with a 180 s marker; `rynasctl
net rollback --reason boot_check` then keeps it when a connected port has a routable address,
else brings ifupdown back.

The planned migration is shared state, not the planning browser's: `GET /network/state`
reports it as `trial` {kind `adopt_at_boot`, `deadline_ms` 0, author, `started_ms` = when it
was planned}, so every session shows "Migration planned for the next reboot" (who, when) with
Cancel until the reboot, even days later. After the boot the same trial has a deadline and
nobody holds a token (no browser applied it): the page says the network was migrated at this
boot, counts down, and offers **Keep it now** (`POST /network/confirm` with an empty token,
any administrator, over an address of the NAS) and **Go back to ifupdown** (`POST
/network/rollback`). Only the timer (`boot_check`, `timeout`) keeps the migration when a port
is routable; a manual rollback always restores ifupdown. (Found on the DS920+ on 2026-11-07: a
migration planned two days earlier ran at a reboot; the plan had never been shown again after
the page reload, the page showed the generic countdown with "confirm from the browser where the
change was applied", and its Roll back kept the migration instead of undoing it.)

`rynasctl net rollback|boot-guard|watchdog|reset-button|confirm --token|status` (root; the
store lock serializes them with rynasd). Diagnostics: argv only, validated host names (never a
leading `-`), timeouts (ping count×2+4 s, traceroute 45 s, DNS 10 s; rynas-web waits 60 s), 20
runs per minute for everybody (429 `rate_limited` + `Retry-After`), output capped at 64 KiB.

`rynasd.service` gains `CAP_NET_ADMIN`, `CAP_NET_RAW`, `AF_PACKET` and
`StateDirectory=rynas/net`; rynasd options `--web-port` (8080) and `--web-https`. The package
recommends `iputils-arping, iputils-ping, avahi-daemon` and suggests `mtr-tiny`. Not yet:
bonds/VLANs/bridges, IPv6 settings, hostname and global DNS (resolved drop-in), firewall
anti-lockout (phase 2 with nftables), network revisions in `.rynasbak`.

Real check: `packaging/test-network.sh` (Debian 13 container with systemd as PID 1 in its own
network namespace; veth pairs to a namespace playing the LAN; the test-only
`RYNAS_NET_TEST_PORTS` makes them count as ports): apply + confirm over the new address
(loopback refused), the management interface changed with a mandatory test, an unconfirmed
change rolled back by the systemd timer with MTU and address verified, a "reboot" during a
trial undone by the boot guard, ifupdown adopted, expired (ifupdown back) and adopted again,
diagnostics, deterministic link-local address active, reset-button double press with the web
interface reachable on link-local.

## API v1: system updates (P6)
Crate `rynas-updates` (parsers, the `updates.auto` domain), served by `rynasd`
(`crates/rynasd/src/updates.rs`, root: apt and `synodeb-dom` need it) and forwarded unchanged
by `rynas-web` (deadline 90 s: the first read after apt's state changed runs two simulations).
UI: System › Updates (`crates/rynas-ui/src/pages/updates.rs`). Ideas from Proxmox VE,
Cockpit, TrueNAS and a commercial NAS OS: `../research/updates.md`. Types in `rynas_api_types::updates`. No new
error codes.

| Method | Path | Body | Response |
|---|---|---|---|
| GET | `/api/v1/updates` | — | `UpdatesStatus` {apt, read_at_ms, lists_updated_ms?, packages: [`UpdatePackage` {name, arch, current?, candidate, origin, security}], removals, held, autoremovable, reboot_required, reboot_packages, error?, running_task?, unattended_installed} |
| POST | `/api/v1/updates/check` | — | 202 (task `updates.check`: `apt-get update`) |
| POST | `/api/v1/updates/install` | `InstallRequest` {packages (empty = all), confirm_removals} | 202 (task `updates.install`: `apt-get full-upgrade` or `install --only-upgrade -- <pkgs>`); 400 `confirmation_required` (`field` = `confirm_removals`) when a removal is not confirmed |
| POST | `/api/v1/updates/autoremove` | `AutoremoveRequest` {packages} | 202 (task `updates.autoremove`); 400 `confirmation_required` unless `packages` is exactly what autoremove would remove |
| POST | `/api/v1/updates/packages/{name}/changelog` | — | 202 (task `updates.changelog`: `apt-get changelog`, network; the text is the task log) |
| GET/PUT | `/api/v1/updates/auto` | `AutoUpdates` {mode off\|security\|all, hour, minute, window_min 10–360, reboot, reboot_hour, reboot_minute} | `AutoUpdatesState` {applied, pending?, unattended_installed} (PUT stages `updates.auto`) |
| GET | `/api/v1/updates/kernel[?refresh=1]` | — | `KernelStatus` {running, installed, boot_layer, boot?: `BootImage` {entries, default, fallback, trial none\|armed\|trying, running, outdated, kernel, kernel_old, free_bytes}, read_at_ms, error?}: `boot` is the boot device of a hardware module's boot layer (`rynas_module::BootLayer`; Synology: the DOM through `synodeb-dom status --json`), absent on a plain Debian |
| GET/PUT | `/api/v1/updates/backports` | PUT `BackportsRequest` {enabled} | GET `BackportsState` {available, codename?, enabled, by_rynas, by_system}; PUT (admins) → 202 (task `updates.backports`: writes or removes only `/etc/apt/sources.list.d/rynas-backports.sources` (deb822, the system's Debian mirror and components for `<codename>`, `Suites: <codename>-backports`, Debian's archive keyring), then `apt-get update` in the rynas-apt unit); 409 `conflict` when not available (not plain Debian, or a module system layer), already in that state, or configured by another source (read-only "configured by the system"); 409 `busy` while another `updates.*` task runs. D-BACKPORTS |
| GET | `/api/v1/updates/kernel/channel[?refresh=1]` | — | `KernelChannelState` {supported, module, series [{id, branch?, image, installed, current}], metapackages, held, installed_version?, installed_release?, newer [`KernelOffer` {release, version, available, published_ms?, published_known, upstream?, changelog?, changes, cves?}] newest first, cve_titles, feed_error?, feed_read_ms?, last_install_ms?, last_notified_ms?, auto_due_ms?, policy}: apt's candidate of the series' image metapackage is what can be installed; a module's kernel feed (format 1, `rynas_module::KernelChannel`) adds dates, change logs, the publisher's changes and CVEs (read at most every 6 h: an older one is answered at once while a fresh one is read behind it; `refresh` at most once a minute). apt's and dpkg's answers are kept while apt's state does not change; `refresh` reads them anew. D-KERNEL |
| GET/PUT | `/api/v1/updates/kernel/policy` | `KernelPolicy` {mode system\|manual\|notify\|auto, interval_days 1–365 (30), min_age_days 0–365 (14), reboot (true)} | `KernelPolicyState` {applied, pending?} (PUT stages `updates.kernel` and, with it, the scheduler task `kernel-update` in the window of `updates.auto`). Default: `manual` where a hardware module ships the kernels, else `system`; every mode but `system` holds the kernel metapackages (`apt-mark hold`); `system` lets them go only when it replaces a holding mode, so a hold made by hand on a machine always in `system` stays (rynasd's start and the daily check only ever hold). A stored policy that cannot be read is logged and changes no hold; unknown fields of the stored document are ignored. D-KERNEL |
| POST | `/api/v1/updates/kernel/install` | `KernelInstallRequest` {version} | 202 (task `updates.kernel`: the series' metapackages let go, `apt-get install` (nothing may be removed), held again (in `system`, the holds released for it), then the module's step after a kernel change, which runs once apt succeeded even when the hold could not be set again: the task then ends with that error, the install is recorded and, in `auto`, the installed notification and the restart still follow); 409 `confirmation_required` when apt would install another version now; 409 `busy` while another `updates.*` task runs |
| POST | `/api/v1/updates/kernel/series` | `KernelSeriesRequest` {series} | 202 (task `updates.kernel-series`: the target series' image metapackage (and headers when some are installed); going to an older branch also removes the newer series' metapackages; then the module's step and the holds); 400 for an unknown or the current series |

Rules:
- **Cheap reads**: the list is parsed from `apt-get -s -o Debug::NoLocking=true full-upgrade`
  and `apt-get -s autoremove` (no python, no lock), cached until the mtime of
  `/var/lib/dpkg/status`, `/var/cache/apt/pkgcache.bin` or `/var/lib/apt/lists` changes or an
  `updates.*` task ends; one refresh at a time. Security = an origin from a `*-security` suite.
  `reboot-required(.pkgs)` is read on every GET.
- **Outside the sandbox**: rynasd has `ProtectSystem=yes` (`/usr`, `/boot` read-only: dpkg
  and `update-initramfs` would fail) and `MemoryMax=256M`, so every apt run that writes
  (`update`, upgrades, autoremove) goes through `systemd-run --wait --pipe --collect --quiet
  --unit=rynas-apt-<n>` (default service environment, `Nice=5`), its output streamed into the
  task log. Simulations and `apt-get changelog` stay inside rynasd (read-only). Cancelling or a
  timeout stops following the unit, not dpkg (apt's lock keeps a second run out). No
  `ReadWritePaths=/usr` in rynasd.service.
- **Tasks**: one `updates.*` task at a time (409 `busy`). apt runs with `-y`,
  `--force-confdef --force-confold` (local conffiles kept), `DEBIAN_FRONTEND=noninteractive`,
  `NEEDRESTART_MODE=l` (needrestart lists, never restarts rynasd mid-task),
  `APT_LISTCHANGES_FRONTEND=none`. Removals are checked at once against the cached simulation
  and again by the task against a fresh one (a new removal aborts it). **autoremove is never
  run automatically** (on synodeb it would remove the old synodeb kernel and `synology-ds923`).
- **`updates.auto`** (order 70) → `/etc/apt/apt.conf.d/53rynas-unattended-upgrades` (after
  Debian's `50` and synodeb's `52` file: `#clear`s and rewrites the origins, Unattended-Upgrade
  on/off, Automatic-Reboot(-Time, -WithUsers), every `Remove-Unused-*` false, MinimalSteps;
  synodeb's Package-Blacklist still applies; lists refreshed daily in every mode) and drop-ins
  of `apt-daily-upgrade.timer` (window: `OnCalendar` + `RandomizedDelaySec`) and
  `apt-daily.timer` (an hour before); apply = `daemon-reload` + restart of the installed
  timers. Never applied: imported as `all` when some `apt.conf.d` file turns
  unattended-upgrades on (synodeb does), else `off`. The `.deb` recommends
  `unattended-upgrades`.
- **Kernel / DOM**: `uname -r`, `/boot/vmlinuz-*` and `synodeb-dom status --json` (schema 1,
  only where it exists; root, mounts the DOM): cached 6 h, `refresh=1` at most once a minute.
  Read-only for now.
- **Notification**: a daily check (10 min after start, then every 24 h) emits `updates:available`
  (category `update`, `warning` with security updates, `notice` otherwise, `resolved` when
  nothing is left); every install/check task re-evaluates it. It runs `apt-get update` itself
  only when the lists are older than 36 h (apt's own timer normally keeps them fresh). apt
  state is on the root SSD: no data disk is touched.
- `--dry-system`: apt and synodeb-dom are never run; simulations and the DOM status come from
  the fixtures of `rynas-updates`, tasks only log the command lines.

Not done yet: restore point before installing (needs the root rollback work), reboot from the
page, needrestart's service list, apt-listchanges NEWS, real-machine test (`packaging/` container
test with a local apt repository).

## API v1: removable drives
Crates `rynas-removable` (discovery, mount options and names, holders, actions behind a
`Host` trait, SMB include) and `rynasd::removable` (watcher, tasks, the `removable`
configuration key, notifications). Design and research: `../research/removable-drives.md`.
Types in `rynas_api_types::removable`. Actions are immediate (not staged) and run as tasks
`removable.<verb>`; each request is first checked against a fresh reading (404 `not_found`,
409 `conflict` for a state that does not fit, 409 `busy` with the holding processes in the
message, 503 `backend_unavailable`). No new error code.

| Method | Path | Body | Response |
|---|---|---|---|
| GET | `/api/v1/removable` | — | `RemovableState` {drives: [`RemovableDrive` {name, dev_path, bus usb\|sd\|optical\|other, title, vendor, model, serial, size_bytes, removable_media, no_media, read_only, usb? {speed_mbps, version}, remove_method power_off\|eject\|release, busy, pending?, volumes: [`RemovableVolume` {name, dev_path, label, fs_type, uuid?, size_bytes, luks, unlocked, clear?, supported, mount_point?, read_only, total_bytes?, used_bytes?, avail_bytes?, share?, pending?}]}], mount_root, read_at_ms} |
| POST | `/api/v1/removable/refresh` | — | `RemovableState` after a forced reading (filesystem drivers read again) |
| GET | `/api/v1/removable/mounts` | — | `Vec<RemovableMount>` {removable: true, device, drive, device_name, label, fs_type, mount_point, read_only, remove_method}: the file manager's list |
| GET/PUT | `/api/v1/removable/settings` | `RemovableSettings` {auto_mount (true), read_only (false), notify_safe_removal (true), share {enabled (false), access read_write\|read_only, group ("rynas-admin")}} | `RemovableSettingsState` {applied, pending?, smb_available} (PUT stages `removable`; 400 `invalid_value` field `share.group`) |
| POST | `/api/v1/removable/volumes/{name}/mount` | optional `MountRequest` {read_only} | 202 (`removable.mount`); 409 locked LUKS, no driver, already mounted |
| POST | `/api/v1/removable/volumes/{name}/unmount` | — | 202 (`removable.unmount`); 409 `busy` |
| POST | `/api/v1/removable/volumes/{name}/unlock` | `UnlockVolumeRequest` {passphrase (1-512, stdin only), mount (true)} | 202 (`removable.unlock`); 409 not LUKS / already unlocked / no cryptsetup; a wrong passphrase fails the task |
| POST | `/api/v1/removable/volumes/{name}/lock` | — | 202 (`removable.lock`); 409 `busy` |
| GET | `/api/v1/removable/volumes/{name}/holders` | — | `Vec<VolumeHolder>` {pid, command, user} (empty when not mounted) |
| POST | `/api/v1/removable/drives/{name}/remove` | — | 202 (`removable.remove`): safe removal (unmount, lock, power off / eject / release); 409 `busy` |
| POST | `/api/v1/removable/mount-all` | — | 202 (`removable.mount-all`); 409 nothing to mount |
| POST | `/api/v1/removable/remove-all` | — | 202 (`removable.remove-all`); 409 `busy` before anything is unmounted |

Live updates: rynasd's task stream adds `removable` (data `RemovableState`, the latest on
connect, then on change) and `removable_resync` with `?removable=1`; rynas-web forwards them on
`/api/v1/events` as `removable.state` and `resync {"stream":"removable"}` (no browser polling).
Rules: readings every 2 s by a dedicated scanner thread below `--hw-root` (sysfs, udev
database, mount table: no command, no disk access); mounts through `systemd-mount` transient
units in PID 1's namespace (plain `mount` without systemd); never a lazy unmount; mounted
volumes below `/media/<label>` with names remembered per UUID
(`/var/lib/rynas/removable/names.json`); SMB shares of mounted volumes in
`/etc/samba/rynas-removable.conf` (included at the end of `smb.conf`), removed with their
connections before an unmount; `--dry-system` reads the drives and only logs the actions.
Tests: `crates/rynas-removable` (fixture sysfs trees, recording host), `crates/rynasd/tests/removable.rs`
(simulated host whose mount table and USB ports follow the commands). Not yet: per-device
overrides, filesystem check/repair, NTFS dirty-flag clearing, formatting.

## API v1: processes
Module `rynasd::processes`, types in `rynas_api_types::processes`, design and research in
`../research/processes.md` (D-PROCESSES). Administrators only, reads included (command lines
can hold secrets): rynasd's `admin_only` layer plus the role check and an audit line
(`rynas::audit`) on every action. `/proc` is read directly; a sample is taken only when a
request asks and the last one is older than 1 s, the previous sample (for CPU % and I/O
rates) is dropped 60 s after the last request. Every action names the process by PID **and**
start time (`start_ms`): another start time is 404 `not_found` (the PID was reused).
Protected processes (PID 1, kernel threads, rynasd and rynas-web with their children, the
main sshd, journald, logind, udevd, networkd, D-Bus) answer 403 `process_protected`.
`--dry-system` logs signals, priorities and restarts and does none.

| Method | Path | Body | Response |
|---|---|---|---|
| GET | `/api/v1/processes?kernel=true` | — | `ProcessList` {read_at_ms, cpus, mem_total_bytes, cpu_pct?, groups: [`ProcessGroup` {kind service\|container\|session\|user\|kernel\|system, id, name, app?, stack?, restartable}], processes: [`ProcessInfo` {pid, ppid, start_ms, name, cmd (≤ 256 chars), user, state running\|sleeping\|disk_wait\|stopped\|zombie\|idle\|other, threads, nice, cpu_pct? (100 = one core), rss_bytes, read_bytes_s?, write_bytes_s?, group (index), protected}], dry}; kernel threads only with `kernel=true` (their group is always listed) |
| GET | `/api/v1/processes/{pid}?start_ms=` | — | `ProcessDetail` {info, group, cmdline, exe?, cgroup?, io_class none\|realtime\|best_effort\|idle, io_level, pss_bytes?, swap_bytes?, read_total_bytes?, write_total_bytes?, ports: [`ListenPort` {protocol tcp\|udp, address, port}]} |
| POST | `/api/v1/processes/{pid}/signal` | `SignalRequest` {signal term\|kill, start_ms} | 204; 403 `process_protected` |
| POST | `/api/v1/processes/{pid}/priority` | `PriorityRequest` {start_ms, nice? (−20…19), io_class? best_effort\|idle, io_level (0–7)} | 204, applied to every thread; 400 `invalid_value` fields `nice`, `io_class`, `io_level`; 403 `process_protected` |
| POST | `/api/v1/processes/{pid}/restart-service` | `RestartRequest` {start_ms} | 202 (`processes.restart-service`: `systemctl restart <unit>`); 409 not a system service; 403 `process_protected` (protected units, SSH: its own page) |

Containers are restarted through `POST /api/v1/docker/containers/{id}/restart`. The browser
asks every 2 s while the page is visible (a written exception to S1, see D-PROCESSES). The
unit gains `CAP_KILL`, `CAP_SYS_NICE` and `CAP_SYS_PTRACE` (read only: the I/O counters and
listening ports of every user's processes; Marco 2026-11-11).

## API v1: space (D-SPACE)
Module `rynasd::space`, types in `rynas_api_types::space`, design in `../phase2/space.md`.
Administrators only (checked in rynasd too). Previews and deletions are tasks; every deletion
discovers again first and refuses protected snapshots.

| Method | Path | Body | Response |
|---|---|---|---|
| GET | `/api/v1/space` | — | `SpaceOverview` {volumes: [`VolumeSpace` {volume, mount, total_bytes, used_bytes, free_bytes, categories: [`CategoryUsage`], sources: [`SnapshotSource`], reclaimable_bytes, scanned_at_ms?, scan_s, auto_free, low_free, btrfs}], safe_actions: [`SafeAction`], review: [`ReviewItem`], scanning, scanned_at_ms?, pending: [volume]} (cached scan + live totals; `pending`: volumes whose snapshots changed, updated when their disks are next awake) |
| POST | `/api/v1/space/scan?volume=` | — | 202 `space.scan` (subject: the volume, if any; a full measure, on request only; ends partial when its time budget leaves sources unmeasured); 404 unknown volume; 409 `busy` |
| GET | `/api/v1/space/plan` | — | `SpaceScanPlan` {pairs, walks, walk_tree_bytes, full_walks, estimate_s, measured_here} (reads the snapshot folders: on request) |
| POST | `/api/v1/space/preview` | `SpacePreviewRequest` {paths} | 202 `space.preview` |
| GET | `/api/v1/space/previews/{task_id}` | — | `SpacePreview` {paths, refused: [{path, protected?}], freed_bytes?, freed_at_least_bytes?, method none\|qgroup\|extent_walk, done, error?} |
| POST | `/api/v1/space/delete` | `SpaceDeleteRequest` {paths, confirm = number of paths} | 202 `space.delete` (nothing deleted when one path is protected); 400 `confirmation_required` |
| POST | `/api/v1/space/actions/{kind}` | — | 202 `space.action`; 404 unknown kind |
| POST | `/api/v1/space/review/delete` | `ReviewDeleteRequest` {ids, confirm} | 202 `space.review-delete` |
| GET | `/api/v1/space/pins` | — | `PinnedSnapshots` {paths} |
| POST | `/api/v1/space/pin` · `/api/v1/space/unpin` | `PinRequest` {path} | 204; 400 `invalid_value` field `path` |
| GET · PUT | `/api/v1/space/settings` | `SpaceSettings` | effective settings; PUT stages key `space` (apply with `keys: ["space"]`) |

## API v1: interface preferences (sidebar layout, issue #11)
Module `rynasd::ui_prefs`, types and rules in `rynas_api_types::ui_prefs`. Preferences of the
web interface that follow the account across browsers and devices, kept on the NAS for each
user: every signed-in user, whatever the role, reads and writes only their own (rynas-web
forwards the session's user and realm in `x-rynas-user` and `x-rynas-realm`, never the
client's; the routes sit beside logout and TOTP, outside `require_admin`).
Not configuration: no pending changes, revisions or `.rynasbak` archive. One file per user,
`<state_dir>/ui-prefs/<key>/sidebar.json` (0600 in 0700 folders, temporary file + rename),
`<key>` = SHA-256 hex of the realm and the name (length-prefixed realm), so domain names
(`DOMAIN\user`, `user@realm`) work and users of the same name in two realms never share a file;
the default layout is never stored, so later defaults reach users who never changed theirs.

| Method | Path | Body | Response |
|---|---|---|---|
| GET | `/api/v1/prefs/sidebar` | — | `SidebarPrefs` {layout: `SidebarLayout`? (null = the default)} |
| PUT | `/api/v1/prefs/sidebar` | `SidebarLayout` {version 1, groups: [[entry id]], hidden: [id], known: [built-in id], pins: [`SidebarPin` {id, path, label, icon}]} | `SidebarPrefs` (null when the body is the default, which removes the file); 400 `invalid_value` with `field` `version`, `groups`, `hidden`, `known` or `pins`; 413 `payload_too_large` over 16 KiB |
| DELETE | `/api/v1/prefs/sidebar` | — | 204, back to the default |

Validation (`SidebarLayout::validate`): version 1; 1–16 groups, none empty; every built-in
entry of this release (`SIDEBAR_DEFAULT`: dashboard, storage, files, shares, snapshots, backup,
users, services, docker, apps, network, hardware, system) exactly once and nothing unknown;
`hidden` names placed entries only, each once, `known` built-in ones only; at most 16 pins, each placed
exactly once, id `p` + 1–8 lowercase letters or digits (unique), name 1–48 characters without
control characters, icon one of `PIN_ICONS`, path an address of the interface itself (`/` then
URL characters, a query allowed; no `//host`, scheme, fragment, backslash, `.` or `..` segment,
encoded dot `%2e` or `/api`). A stored file that no longer validates (written by a newer release before a
downgrade) is still answered: the interface merges every layout it reads with its own default
(`ui_prefs::merge`): unknown entries and invalid pins are dropped, a built-in entry missing
from the layout goes to its default place (after the nearest entry that precedes it in its
default group, else before the nearest that follows, else as a group of its own) and is shown
even if listed as hidden when it is newer than the layout (not in `known`). Entries the system
hides (Docker while it is not installed) stay hidden whatever the layout says.

The interface writes nothing before it has read the user's layout (a failed read is retried
with backoff and editing waits for it), sends one save at a time (then the latest board),
drops a load answer that arrives after sign-out, sends a pending change before sign-out and
with a `keepalive` request on `pagehide`. `index.html` asks for the layout early, but only
after the session's answer, so it never takes an HTTP/1.1 connection from the stylesheet or
the wasm.

## API v1: PC backup, file method (agent, restic repository per backup group)
Module `rynasd::pc_agent`, types in `rynas_api_types::pcagent`, design in
`../research/pc-backup.md` §4 (D-PCBACKUP, taken 2026-11-11; groups and the memory budget
§4.7). The btrfs method (snapshots received with btrbk) is `/api/v1/pc-backups/…`
(`rynasd::pc_backup`). Two audiences:

- **the console** (session + administrator, rynasd's `admin_only` layer and an audit line on
  every change), under `/api/v1/pcbackup/…`;
- **the agent** (`rynas-agent` on the PC or on a live system), with no session and no CSRF:
  a pairing code, a device token or a restore session, checked by rynasd only. rynas-web
  (`rynas_web::pc_agent`) passes these routes through as a stream (`Authorization`,
  `Content-Type`, `Content-Length`, `Range`, `Accept` and the client address; nothing else)
  and never reads a session for them.

**Backup groups.** A repository belongs to a group; by default every PC gets a group of its
own (any key of a restic repository reads all of it). A pairing may join an existing group
(identical data stored once; the PCs of one group can read each other's data, which the
console says). Every version carries the tags `rynas-pc` and `pc-<device>`: listings,
browsing and retention are per PC; the quota and the maintenance are per group, and the
bytes each PC uploads are counted per PC.

Codes and tokens: pairing codes `XXXX-XXXX-XXXX` (Crockford base32, 60 bits, one-time,
15 min), restore codes (same form, one-time, 1 h, read-only, one PC), device tokens and
restore session tokens (256 bits, hex). rynasd keeps only their SHA-256. Ten wrong codes in
ten minutes from one client (an IPv4 address, an IPv6 /64, as rynas-web saw it) refuse that
client's codes for ten minutes (429 `rate_limited`); 200 wrong codes from everybody only slow
every check down by two seconds, so nobody can lock the others out. A restore session ends one
hour after its last request and at the latest 48 h after the login, or with its report; sessions
are kept in the registry (a rynasd restart does not cut a restore off). Its password opens a key
file of its own (`restore-<device>`), never the NAS key; the key file is removed when the session
ends. In a shared group that key reads every PC of the group (the console says so).

State: `<state>/pc-agent/registry.json` (settings, groups, devices, history, codes hashed;
written atomically), the newest manifest of each PC in `<state>/pc-agent/manifests/`
(≤ 1 MiB, display only), restore logs in `<state>/pc-agent/restore-logs/`, the NAS key
password of each group sealed with rynasd's age key. Repositories: `<folder>/<group>/` (a
btrfs subvolume when the folder is on btrfs, `0700 root:root`), created by the NAS with the
worker (`init_pc`, then `add_key` for each PC and for the recovery kit).

**Maintenance** (daily at `maintenance_hour`, or on demand): forget per PC (its retention and
minimum age), prune, check with a rotating twelfth of the data read back, sizes again; in the
worker's unit with `MemoryMax` = `maintenance_memory_pct` of the RAM. The retention of a PC is
on hold (`PcDevice.retention_hold`, a `RetentionHold` as for the NAS backups) while its newest
version misses files that could not be read: a dry run only counts the versions past the
rules (`waiting`), and the first run that reads everything, the files repaired or excluded,
ends it. The need is estimated
from the size of the index files (40 bytes per blob on disk, 250 in memory, 32 MiB base); over
the budget, prune and check are postponed and `PcMaintenance.postponed` says why. A
maintenance starts only when no PC of the group uploaded in the last ten minutes or reports
progress; while it runs, uploads answer 423. Once a day: retried every 5 minutes from its hour while a PC is busy;
missed at its hour (NAS off or busy), it runs as a **catch-up** up to 6 hours after it, and a
catch-up (more than an hour late) also gives way to any PC of the group about to back up (online
in the last 15 minutes with a backup due or a command waiting), so a late maintenance never
takes the repository from the day's PC backups; past 6 hours it waits for the next day.

### Console

| Method | Path | Body | Response |
|---|---|---|---|
| GET | `/api/v1/pcbackup` | — | `PcBackupOverview` {settings `PcAgentSettings` {folder, default_quota_gib, maintenance_hour, maintenance_memory_pct}, groups: [`PcGroup`], devices: [`PcDevice`], pairings: [`PairingView` {id, description, group?, expires_ms}], memory_budget_bytes, fingerprint? (SHA-256 of the served certificate), dry} |
| PUT | `/api/v1/pcbackup/settings` | `PcAgentSettings` | 204; 400 `invalid_value` fields `folder` (inside a volume or the system folder), `maintenance_hour` (0–23), `maintenance_memory_pct` (10–80) |
| POST | `/api/v1/pcbackup/pairings` | `PairingRequest` {description, group? (join), quota_gib? (new group), btrfs_target? (a PC for the btrfs method: it takes the name of that agent folder, no repository, `group` empty; 400 without such a folder, 409 when the name is paired)} | 201 `PairingCreated` {id, code, expires_ms, fingerprint?, command (`{url}` for the browser to fill; with `--fingerprint` when TLS has one: the agent's `--yes` refuses https without it)}; 409 `conflict` without a folder; 400 field `group` |
| DELETE | `/api/v1/pcbackup/pairings/{id}` | — | 204 |
| PUT | `/api/v1/pcbackup/groups/{group}` | `PcGroupSettings` {description, quota_gib} | `PcGroup` |
| DELETE | `/api/v1/pcbackup/groups/{group}` | — | 202 (`pcbackup.delete-group`: the repository and every version deleted); 409 while a PC of the group is not revoked, 409 `busy` while the group is maintained or uploaded to (it is taken like a maintenance); the pending pairings that would join it are removed |
| POST | `/api/v1/pcbackup/groups/{group}/maintenance` | — | 202 (`pcbackup.maintenance`); 409 `busy` while a PC of the group uploads |
| POST | `/api/v1/pcbackup/groups/{group}/recovery-kit` | — | recent sign-in (403 `reauth_required`), not for paired devices. `RecoveryKit` {group, description, devices, repository, password, created_ms, fingerprint?}: a new recovery key file each time (the previous one is removed); the password is answered only here |
| GET | `/api/v1/pcbackup/devices/{device}` | — | `PcDeviceDetail` {device `PcDevice`, history: [`PcRun`] newest first, manifest? `Manifest`} |
| PUT | `/api/v1/pcbackup/devices/{device}` | `PcDeviceSettings` {description, plan `PcPlan` {interval_hours 1–168, start_delay_min ≤ 1440, excludes ≤ 200, freeze hot\|freeze, freeze_max_secs 5–3600, paused, window (optional allowed start window: 168 cells `0`/`1`, Sunday first, NAS local time; agents ≥ 0.8.20), calendar (optional set times: a systemd calendar expression in the NAS's zone, a missed time caught up once after the start delay; agents ≥ 0.8.21, older ones get the calendar's spacing as `interval_hours`), at_boot (also one backup at every start of the PC; agents ≥ 0.8.21), home_networks (≤ 16 router MACs, lower case `aa:bb:cc:dd:ee:ff`: scheduled backups only on those networks; agents ≥ 0.9.86), skip_on_battery, battery_min_pct 0–100 (on battery only from that charge; 0 never; agents ≥ 0.9.86)}, retention `Retention`, min_age_days, alert_hours, critical_hours, method files\|btrfs} | `PcDevice`; the plan reaches the agent at once (its long poll answers); 400 field `method` for btrfs without an agent folder of the PC's name, or files for a PC paired for btrfs only |
| DELETE | `/api/v1/pcbackup/devices/{device}` | — | 202 (`pcbackup.revoke`): the token stops at once, the PC's key file is removed; the versions stay readable in the group until the group is deleted |
| POST | `/api/v1/pcbackup/devices/{device}/backup-now` | — | 204 (a command for the agent's poll); 409 when revoked |
| POST | `/api/v1/pcbackup/devices/{device}/cancel` | — | 204 |
| GET | `/api/v1/pcbackup/devices/{device}/versions` | — | `[SnapshotEntry]` (`backup` types) of this PC |
| GET | `/api/v1/pcbackup/devices/{device}/browse?version=&path=` | — | `[NodeEntry]`, folders first |
| GET | `/api/v1/pcbackup/devices/{device}/download?version=&path=` | — | the file, streamed from the worker's stdout (no size limit, `Content-Disposition: attachment`, `Content-Length` from the worker); 2 downloads at once (429 beyond); a worker that fails after the first bytes breaks the body off (never a short "complete" file). Versions, browse, download and zip load the whole index: they run in a unit limited to the maintenance budget, are admitted only when their estimate fits next to running maintenances and reads, and answer 423 `busy` (with the estimate) otherwise or while the group is maintained |
| GET | `/api/v1/pcbackup/devices/{device}/zip?version=&path=…` | — | a zip (stored, zip64, data descriptors) of the files and folders named by every `path`, streamed |
| POST | `/api/v1/pcbackup/devices/{device}/restore-code` | — | 201 `RestoreCodeCreated` {code, expires_ms, device}: for a PC with file backups, a folder of btrfs snapshots (`device` = the folder's name, agent or btrbk over SSH, also without a paired PC), or both; 404 for an unknown name, 409 for a PC with neither. A new code replaces the PC's earlier ones. The administrator login of the TUI (`restore-choice`) lists the same PCs |
| GET | `/api/v1/pcbackup/devices` | — | `[RestorablePc]` {device, description, hostname, files, btrfs}: every PC a restore can read (the approver's choice, `../phase2/pc-restore-approval.md`) |
| GET | `/api/v1/pcbackup/restore-requests` | — | `[RestoreRequestView]` {id, pc (claimed), device (suggested match, or null), from_ip, tls, same_pc, created_ms, expires_ms}: revealed restores waiting for an approval; never the code |
| POST | `/api/v1/pcbackup/restore-requests/{id}/approve` | `RestoreRequestApprove` {code (typed from the PC's screen), device?} | 204: a restore code as above goes to the TUI's poll; 400 `code_mismatch` (3 wrong codes deny), 400 `code`/`device` missing, 404 unknown request or PC, 409 decided or nothing to restore, 410 `request_expired` |
| POST | `/api/v1/pcbackup/restore-requests/{id}/deny` | `RestoreRequestDeny` {block?} (optional) | 204 (`block`: no new requests from that address for an hour); 404, 409, 410 as above |

`PcDevice`: {device, description, hostname, os, arch, agent_version, created_ms,
last_seen_ms?, state waiting\|ok\|running\|late\|critical\|failed (late and critical only when a backup was due while the PC was online, see below), next_due_ms? (the next scheduled backup as the agent counts it, without the start delay: past = missed while off, caught up after the PC starts; none while paused), last_ok_ms?, last_run?
`PcRun`, progress? `PcProgress`, group, uploaded_bytes, versions, settings, bare_metal
`BareMetalReady` {ready, reasons}, command?, command_at_ms? (when the command was queued: pending while last_seen_ms is older; the agent's next poll refreshes last_seen_ms at once), revoked}. `PcGroup`: {group, settings,
repository, created_ms, devices, used_bytes, maintenance `PcMaintenance` {last_ms?, ok,
running, error?, freed_bytes, removed_versions, estimate_bytes, blobs, postponed?},
recovery_kit_ms?}. Notifications `pcbackup.agent_late` (warning) / `pcbackup.agent_critical`
(critical) close with `pcbackup.agent_resumed` once a good version arrives (not when the PC
merely restarts), or with `pcbackup.late_closed` when the PC's backups are paused or its alert
is turned off; a failed run raises `pcbackup.agent_failed` once per failure streak, with
`cause` when it has words of its own: `snapshot_backdated` (the PC's clock is behind) or
`no_room` (the group's quota or the volume is full, with `holder`, `held` and `first` when the
retention on hold of a PC of the group keeps old versions there). A good
run that could not read some files (`PcRun.unread`, the first ones as `<path>: <cause>`, and
`unread_count`) raises `pcbackup.agent_unread` (warning), again only when more files are
missing or after a run that read everything; an LVM snapshot that runs out of room during the run fails it, no version is written.

**Late means online while due** (both methods with rynas-agent): the NAS keeps, per PC, the start of its current stretch online (`online_since_ms`: the first contact after more than 5 min without one). A backup is missed when the agent would have started it (`rynas_schedule::window::agent_due` from the last good run, at least the plan's delay after the stretch began, then the allowed window) and the PC was still seen 30 min (`LATE_MARGIN_MS`) after that; the schedule is the one the agent's version follows (before 0.8.20 the interval only, 0.8.20 no set times). "Also at every start" is never judged (a boot cannot be told from a resume). Then the state is late, critical once the last good version is older than `critical_hours`; `agent_late` fires once it is older than `alert_hours`. A due backup the agent held back for the plan's conditions (not at home, on battery) is never missed while its report speaks for the PC's last contact (see Conditions below). A PC that is off keeps its state: the console shows how long it has been off, "catches up at start" or the next backup, and a neutral "Not seen for…" after `critical_hours`, with no notification. A btrfs folder fed by rynas-agent follows its agent the same way (`pcbackup.late`, warning; once open it stays until a snapshot arrives or the PC's backups are paused); a btrbk folder cannot tell a PC that is off, so it is never late and raises `pcbackup.quiet` (info) after its alert time instead. A folder that cannot be read (its volume locked, a disk missing) follows the same rules, counted from the last receive its record keeps.

**Conditions: only at home, not on battery** (`PcPlan.home_networks`, `skip_on_battery`,
`battery_min_pct`; both off by default, per PC, in the PC's settings for both methods; design
in `../research/pc-backup.md` §13): the agent checks them right before a scheduled backup
would start (due, not paused, inside the window), never for Back up now (its log notes when
it runs away from home or on battery). Home = a default gateway's MAC (IPv4 `/proc/net/route`
+ `/proc/net/arp`, IPv6 `/proc/net/ipv6_route` + `ip -6 neigh`) is in the list; when no
gateway MAC can be read, the NAS answering the last poll from an address that is a neighbour
of the PC (a MAC on the same link) reached straight out of that card (`ip route get`, no
`via`). Battery = no adapter online and a system battery
discharging (`/sys/class/power_supply`, peripherals with `scope` `Device` ignored). A start
held back is reported like a window skip (`PcRun.skipped` = `not_home` | `on_battery`, once a
day or once an interval when longer), recorded in the scheduler history ("Skipped: not on the
home network", not a failure) and kept as `Dev.held` until the next run report; the agent looks
again every minute, so the overdue backup starts soon after the PC is home. While `held`
speaks for the PC's last contact the PC is never missed/late (`held_now`), the console says
"Backup waiting for …: not on the home network" and, past the critical hours, "Not seen at
home for …" (also for a PC with home networks that is off); one warning
`pcbackup.agent_away` / `pcbackup.agent_on_battery` fires once the last good version is older
than `critical_hours` (files method; an alert already open stays as it is; a btrfs folder's `pcbackup.late` follows the same missed rule: it does not open, and one already open stays). The UI adds the PC's current
network in one click from `PcDevice.gateways`; older agents ignore the conditions (the form
says so).

### Agent

| Method | Path | Auth | Body | Response |
|---|---|---|---|---|
| POST | `/api/v1/pcbackup/agent/pair` | pairing code in the body | `PairRequest` {code, hostname, machine_id, os, arch, agent_version, root_btrfs? (the PC's `/` is btrfs, also kept from every report as `PcDevice.root_btrfs`)} | `PairResponse` {device, group, token, repo_password, nas_name, plan `AgentPlan`, trust? `AgentTrust`}; 401 `invalid_credentials` |
| GET | `/api/v1/pcbackup/agent/trust` | device token | — | `AgentTrust` {nas_id (32 hex), cas (PEM: the local CA, plus the next one ahead of a rotation), addresses (`https://<name or IP>:<web TLS port>`, names first)}; 404 without a local CA (dry systems); 401 unknown or revoked token. What the agent pins instead of the certificate (`docs/research/pc-backup.md` §4.2) |
| GET | `/api/v1/pcbackup/agent/plan?rev=&wait=` | device token | — | `AgentPlan` {rev, plan, command?, method files\|btrfs, trigger `Interval {hours, after_boot_min}` or `Calendar {on_calendar}` (S6; the plan's two old fields stay for older agents), tz_posix, tz (the NAS's zone, the window's)}; `plan.paused` also while Pause all is on (revision with bit 62 set); with `wait` (≤ 55 s) it answers when `rev` changes or at the deadline; 401 once revoked |
| POST | `/api/v1/pcbackup/agent/status` | device token | `AgentStatus` {run_id, phase preparing\|snapshot\|uploading\|finishing, bytes_done, bytes_total, files_done, files_total, message? (English, for older UIs), btrfs? `BtrfsStep` {subvolume, snapshot, parent? (none: full), error_code?, error?}} | 204 |
| POST | `/api/v1/pcbackup/agent/report` | device token | `AgentReport` {`PcRun` fields (each `Capture` with note? in English and btrfs? `BtrfsStep`; error codes: `snapshot`, `transport`, `cancelled` or the NAS' code), manifest?, agent_version, root_btrfs?} | 204 |
| GET | `/api/v1/pcbackup/agent/btrfs/snapshots` | device token, method btrfs | — | `AgentBtrfsListing` {snapshots: [{name, received_uuid?, complete}] newest first, receiving}; 409 when the PC uses the files method, its folder is fed by btrbk, or the folder is not the one the PC was bound to (removed and made again: choose the btrfs method again) |
| POST | `/api/v1/pcbackup/agent/btrfs/receive?snapshot=<name.YYYYMMDDTHHMM[_N]>&parent=<name\|none>` | device token, method btrfs | `btrfs send --proto 1` stream (v1 only), zstd with a window ≤ 8 MiB, chunked (`Content-Type: application/zstd`), no size limit | `AgentBtrfsReceived` {name, received_uuid, bytes}; 400 `invalid_value` (`snapshot`, `parent`: btrbk `long` names, not more than a day ahead, parent of the same subvolume); 409 `busy` (a receive or a retention pass holds the folder's lock, or 2 PCs are being received already), `already_exists`, `snapshot_backdated` (`snapshot`: dated more than a day before the newest complete one of its subvolume, the PC's clock is wrong), `parent_missing` (parent not complete on the NAS: send in full), `conflict` (folder not bound to this PC); 413 (free space below max(1 GiB, 2 %) before the receive); 422 (the stream is not the announced one or not allowed by the guard, would cross the reserve, runs below 64 KiB/s on average after 15 min, the receive failed, or it left anything but the announced subvolume: all of it is deleted). See `../research/pc-backup.md` §11.9 |
| POST | `/api/v1/pcbackup/agent/restore/login` | restore code in the body | `RestoreLogin` {code} | `RestoreSession` {token, expires_ms, devices: [`RestoreDevice` {device, group (empty: no file backups), description, hostname, repo_password (empty without a group), btrfs (the PC has a folder of btrfs snapshots: agent or btrbk over SSH)}]} |
| POST | `/api/v1/pcbackup/agent/restore-requests` | none (allowed addresses: `restore_request_sources`, default private/LAN, Tailscale, loopback; plain HTTP only with `restore_requests_over_http`; body ≤ 4 KiB; rate-limited) | `RestoreRequestCreate` {pc, fingerprint (required over TLS, the NAS' own), commit} | 201 `RestoreRequestCreated` {id, poll_token, nonce, sid, expires_ms}; 403, 409 `certificate_mismatch`, 429 `rate_limited` |
| POST | `/api/v1/pcbackup/agent/restore-requests/{id}/reveal` | poll token (bearer) | `RestoreRequestReveal` {secret} | 204: shown to administrators now; 400 not the committed secret (request dropped), 409 revealed |
| GET | `/api/v1/pcbackup/agent/restore-requests/{id}?wait=<s ≤ 25>` | poll token (bearer) | — | `RestoreRequestPoll` {state pending\|approved\|denied\|expired\|canceled, expires_ms, approval? {code, device, expires_ms}}; 404 unknown id or wrong token (counted like a wrong code) |
| DELETE | `/api/v1/pcbackup/agent/restore-requests/{id}` | poll token (bearer) | — | 204: withdrawn (an approved one's unused code is revoked) |
| POST | `/api/v1/pcbackup/agent/restore/report` | restore session | `RestoreReport` {device, version, ok, message, log (≤ 64 KiB)} | 204; ends the session. A btrbk folder has no PC record: the report goes to the audit log and the log file only |
| GET | `/api/v1/pcbackup/agent/restore/btrfs/{device}/snapshots` | restore session covering `device` | — | `RestoreBtrfsListing` {device, agent, snapshots [`ReceivedSnapshot`, with group and size when known] newest first, runs [`PcRun` of `pcbackup`], manifest_snapshot?}; 401 without a session, 403 for another PC's folder |
| GET | `/api/v1/pcbackup/agent/restore/btrfs/{device}/manifest?snapshot=` | restore session | — | `/.rynas/manifest.json` of that snapshot as the PC wrote it (`application/json`, ≤ 1 MiB, format 1; B1's descriptor-walk reader); 404 when the snapshot is not complete here or has no manifest; 400 for a name that is not a snapshot name; 422 when it does not parse |
| GET | `/api/v1/pcbackup/agent/restore/btrfs/{device}/legacy?snapshot=` | restore session | — | `RestoreLegacy` {snapshot, fstab?, os_release?, partition_dumps [{name, text}] (`sfdisk --dump` GPT text files of `/.bootbackup/`, by content), boot_backups (folders of `/.bootbackup/` ending in `_post`)}: what an older restore script left in a root snapshot without manifest (no symlink followed, each file ≤ 64 KiB) |
| GET | `/api/v1/pcbackup/agent/restore/btrfs/{device}/send?snapshot=` | restore session | — | `btrfs send [--proto 1]` (full) compressed with zstd (`application/zstd`, window 2 MiB), streamed; only complete read-only received snapshots directly in the folder; the folder locked **shared** (no receive or retention pass meanwhile), the send in a read-only transient unit `rynas-pcsend-<device>-<random>`; one stream per PC and 2 on the NAS (409 `busy`), 409 `busy` also while a receive or a retention pass holds the folder; a client that goes away, takes nothing for 10 minutes, or whose session ends stops the unit; a send that fails after the head breaks the body off; the session stays alive while it runs; audited. See `../research/pc-backup.md` §11.10 |
| HEAD, GET | `/api/v1/pcbackup/repo/{group}/config` | token or session | — | the repository config |
| GET | `/api/v1/pcbackup/repo/{group}/{type}/` | token or session | — | list; `[{name, size}]` with `Accept: application/vnd.x.restic.rest.v2`, names otherwise |
| HEAD, GET | `/api/v1/pcbackup/repo/{group}/{type}/{name}` | token or session | — | the file; `Range: bytes=a-b` answers 206 |
| POST | `/api/v1/pcbackup/repo/{group}/{type}/{name}` | device token | the file | 200; the name must be the SHA-256 of the body (400 otherwise), an existing name is never overwritten (200 when it is the same file, checked by size and SHA-256; a damaged stored file is replaced by the verified upload; 403 when the name is not a file); `config` and `keys` 403; over the quota or 1 GiB 413 (parallel uploads reserve their Content-Length against the quota); 423 `busy` while the NAS maintains the repository |
| DELETE | `/api/v1/pcbackup/repo/{group}/locks/{name}` | device token | — | 200; any other DELETE 403 |
| POST | `/api/v1/pcbackup/repo/{group}/?create=true` | — | — | 403 (the NAS creates repositories) |

Types are `data`, `keys`, `locks`, `snapshots`, `index`; on disk the restic local layout
(`data/<2 hex>/<name>`), so stock restic and the worker open the folder directly. Device
tokens work only on their own group's path; restore sessions only read, only their PCs'
groups. A token is accepted as `Authorization: Bearer <token>` or as the password of HTTP
Basic (user = device), which is what restic's `rest:` URLs send. Tested with stock restic
0.18.1 as the client (backup, snapshots; forget and key add refused; a restore session only
reads) and with `rynas-agent`.

**Layout manifest** (`/.rynas/manifest.json`, `rynas_api_types::pcagent::Manifest`, one schema
for both methods): `format` 1, `written_at_ms`, `agent_version`, `hostname`, `machine_id`,
`arch`, `os_release`, `boot` {uefi, loader grub\|systemd_boot\|refind\|unknown, shim, uki,
esp?, efi_id?, initramfs, cmdline, kernel_cmdline?, grub_cmdline?, kernels}, `disks` [{name,
model, serial, wwn, size_bytes, logical_sector, table? {kind, disk_guid, partitions [{number,
start_lba, size_lba, type_guid, part_guid, name, attrs, dev}]}}], `filesystems` [{device,
source partition\|luks\|lvm\|md\|disk, fstype, uuid, label, mounts [{path, subvol?,
options}], size_bytes, used_bytes, capture?, features, subvolumes, default_subvol?}], `luks`
(parameters only), `swap`, `lvm_report?`, `md`, `fstab`, `crypttab?`, and for the btrfs
method `btrbk` {snapshot_dir, subvolumes [{name, path, mount}], boot_copies? [{mount, dir,
bytes, files, signature, skipped?, stale?, error?}], agent? (sent by rynas-agent over HTTPS)}
(written before every btrfs-method run by the agent, or by `rynas-agent manifest` from `btrbk.conf` on
btrbk PCs; `captured` of each btrfs subvolume = sent). A reader refuses an unknown `format`.

## API v1: mobile devices (M1, D-DEVICES)
Design and protocol: `../phase2/mobile-devices.md` (pairing by QR code, device keys, tokens).
Types in `rynas_api_types::devices`. Times are Unix ms (`*_ms`); `ts` in signed messages is
Unix seconds.

| Method | Path | Auth | Body | Response |
|---|---|---|---|---|
| GET | `/api/v1/ping` | none | — | `Ping` {sid, name, version, api: 1} |
| POST | `/api/v1/devices/pairing/claim` | none (device limiter) | `ClaimRequest` {v, sid, code, public_key, device, ts, sig} | `ClaimResponse` {claim_token, compare_code, poll_after_ms, expires_ms}; 400 `pairing_invalid` / `clock_skew` |
| POST | `/api/v1/devices/pairing/poll` | none (device limiter) | `PollRequest` {claim_token} | 202 `PollPending` (after at most 25 s), 200 `PollApproved` (once), 403 `pairing_rejected`, 410 `pairing_expired`, 400 `pairing_invalid` |
| POST | `/api/v1/auth/device/refresh` | none (device limiter) | `RefreshRequest` {device_id, refresh_token, ts, sig} | `RefreshResponse` {access_token, access_expires_in, refresh_token}; 401 `device_revoked` / `refresh_invalid`, 400 `clock_skew` |
| POST | `/api/v1/auth/reauth` | session | `ReauthRequest` {password, totp?} | 204; the login's errors |
| POST | `/api/v1/devices/pairing` | session (recent check) | `{}` | `PairingCreated` {pairing_id, expires_ms, qr}; 403 `reauth_required` / `devices_system_accounts_only`, 409 `conflict` (3 open) |
| GET / DELETE | `/api/v1/devices/pairing/{id}` | session (owner) | — | `PairingStatus` {state, expires_ms, claim?} / 204 |
| POST | `/api/v1/devices/pairing/{id}/approve` | session (owner) | `PairingApprove` {name?} | `Device`; 403 `devices_system_accounts_only`, 409 `conflict` unless claimed |
| POST | `/api/v1/devices/pairing/{id}/reject` | session (owner) | — | 204 |
| GET | `/api/v1/devices` | session | — | `Vec<Device>` (own; administrators everyone's) |
| GET | `/api/v1/devices/android-app` | session | — | `AndroidApp`: `{state: "available", version, size, sha256, signer_sha256, url}` or `{state: "unavailable"}` (never an error; read by rynasd from the `android` release's `android.json`, kept 6 h, a failure 10 min) |
| PATCH / DELETE | `/api/v1/devices/{id}` | session (owner or administrator) | `DeviceRename` {name} | `Device` / 204 (revoked at once) |
| GET / PATCH / DELETE | `/api/v1/devices/self` | bearer | `DeviceRename` | `DeviceSelf` (device + `tls_pins` + `endpoints`) / `Device` / 204 |
| PUT / DELETE | `/api/v1/devices/self/push` | bearer | `PushRegistration` {endpoint, p256dh, auth, lang?} | `Device` (`push: true`) / 204; makes / removes the device's `device` notification target and its rules (warning and above; the owner's file transfers); `lang` `en`/`it`/`ru` (else `en`) sets the target's language on creation and changes it later, without `lang` an existing target keeps its language |

Every other route accepts `Authorization: Bearer <access token>` in place of the cookie, with
no CSRF, as the device's user and role (`require_session`; no excluded route in v1, list
`NOT_FOR_DEVICES`). Writes of a device are logged to `rynas::audit` with the device's id and
name. Internal rynasd routes (`/v1/devices/…`): `crates/rynasd/src/devices.rs`.

The public routes have their own limiter (`AuthService::device_limiter`: per client address,
the sign-in's delays, apart from the sign-in's tables) and log only guesses (unknown claim
code or token, bad signature, unknown device) as `device authentication failure from IP`
for the fail2ban filter `packaging/fail2ban/filter.d/rynas-devices.conf`; details in
`../phase2/mobile-devices.md` §3.

`device_revoked` answers carry `reason` (`self`, `user`, `unclaimed`, `account_replaced`,
`account_removed`, `account_disabled`, `refresh_reuse`, `inactive`) while rynasd keeps the
device's tombstone (30 days); an unknown id gets none. `ApiError::reason` is optional and
absent on every other error.

## API v1: Wake-on-LAN
Module `rynasd::wol` (`send`: magic packet, interface choice, sockets; `probe`: status
checks), types in `rynas_api_types::wol` (agent side `rynas_api_types::pcagent`), design and
research in `../research/wake-on-lan.md`. The devices are the config key `wol` (`WolConfig`):
the routes write it **directly** (`Config::apply_update`, one revision per change, rollback
and export like every domain; no pending change). Administrators manage devices, discover
and enable; other users see, wake and put to sleep only the devices that list them in
`users` (an unknown or hidden device is 404 for them). rynas-web forwards `GET /wol`,
`…/wake` and `…/sleep` for every signed-in user (rynasd authorizes per device), the rest
behind `require_admin`. Runtime state (status, last address, history ≤ 20 per device) in
`<state>/wol/state.json`. No new error code.

| Method | Path | Body | Response |
|---|---|---|---|
| GET | `/api/v1/wol` | — | `WolOverview` {devices: [`WolDeviceView` {device `WolDevice`, status online\|offline\|waking\|unknown, probe? agent\|port\|ping\|neighbor, since_ms?, ip?, send_iface? (none: all), waking? (UPID), waking_since_ms?, wake_step? (`WolWakeStep`, the running wake's latest step: {kind starting, name, macs}\|{kind sent, ifaces}\|{kind not_sent, failed [{iface, error}]}\|{kind no_interface, iface?}\|{kind sent_again, ifaces, secs}\|{kind already_on}\|{kind unconfirmed}\|{kind wait_agent, secs}\|{kind agent_timeout, secs}\|{kind online, secs}\|{kind timeout, secs}, an unknown kind reads as `unknown` (a newer rynas: clients show the task's line); clients translate it instead of the task's English log line), history [`WolWake` {at_ms, by {kind user, name}\|{kind backup}, end online\|already_on\|timeout\|send_failed\|unconfirmed, secs?, ifaces, upid?, step? (the wake's last step: the detail of a failed send)}], agent? `WolAgent` {agent_version, nics [`AgentNic`], sleep [suspend\|hibernate\|poweroff] (empty below 0.8.26), busy, pending? (suspend\|hibernate\|poweroff\|enable_wol)}, warnings [wireless\|unsupported\|disabled\|no_route\|random_mac], can_manage}], ifaces [`WolIface` {name, ipv4, up}] (administrators only)}; reading it checks every 5 s for 30 s |
| POST | `/api/v1/wol/devices` | `WolDevice` {id? (made from the name when empty), name (1–64), kind desktop\|laptop\|server\|media\|other, macs (1–8, normalized, unicast, not the NAS's, not another device's), host? (IPv4 or name), iface?, port (9), secureon? (`aa:bb:cc:dd:ee:ff` or `a.b.c.d`), ports (≤ 16 TCP), wake_timeout_s (30–900, 180), pc_device? (a paired PC, one device per PC), users (existing users), notes (≤ 1000)} | 200 the stored `WolDevice`; 400 `invalid_value` with `field`; 409 `already_exists` for a taken id; 403 `forbidden` |
| PUT | `/api/v1/wol/devices/{id}` | `WolDevice` (the id of the path wins) | 200 the stored `WolDevice`; 404 |
| DELETE | `/api/v1/wol/devices/{id}` | — | 204; 404 |
| POST | `/api/v1/wol/devices/{id}/wake` | — | 200 `WolWakeStarted` {upid, joined (a wake of the device was already running: its task)}. Task `wol.wake`: lines "Sent on eth0 (3×)", "Network up after 14 s, waiting for the agent", "Online after 23 s"; an already-on device ends at once (already_on); no address and no agent: unconfirmed; timeout and send failure fail the task |
| POST | `/api/v1/wol/devices/{id}/sleep` | `WolSleepRequest` {mode suspend\|hibernate\|poweroff} | 202 (a command in the agent's plan); 409 `conflict` without a paired agent, an agent below 0.8.26 or a mode it did not report; 409 `busy` while a backup runs |
| POST | `/api/v1/wol/devices/{id}/enable` | — | 202 (`EnableWol` with the PC's wired cards that support magic packets); 409 `conflict` as for sleep or without such a card; administrators |
| GET | `/api/v1/wol/discover` | — | `[WolCandidate]` {mac, ip?, name? (agent host name or reverse DNS), iface?, source agent\|network, pc_device?, nic?, known? (the device holding the MAC)}: every paired agent's cards, then the neighbor table; never the NAS's own MACs; administrators |
| POST | `/api/v1/pcbackup/agent/facts` | `AgentFacts` {agent_version, root_btrfs?, nics [`AgentNic` {name, mac, ipv4, wireless, up, wol_supported?, wol_enabled?, wol_kept}] (≤ 32), sleep, gateways (the MACs of the PC's default gateways now, agents ≥ 0.9.86; ≤ 8, shown as `PcDevice.gateways`)} (device token) | 204; stored with the PC (`Dev.facts`, also its version and root filesystem); 401 unknown token |

Sending: on the fixed interface, else the up interface whose IPv4 subnet holds the device's
address (the agent's card first, then `host`, the neighbor table by MAC, the last one seen),
else every up, broadcast-capable interface but loopback, bond and bridge ports (their master
is used), `tailscale*`, `docker*`, `br-*`, `veth*` and tunnels: per interface a raw frame
(EtherType `0x0842`, to `ff:ff:ff:ff:ff:ff`) and a UDP datagram to the subnet broadcast on the
device's port (`SO_BINDTODEVICE`; the interface address whose subnet holds the device's IP), to every MAC, three times a second apart; again after 30 s
and 60 s while nothing answers. A wake always sends, also to a device that looks on (it may
have just gone to sleep), and then ends already_on when its agent's requests or its own
answer say so. `--dry-system` only logs packets. Address: the neighbor table by the device's
MAC first, then the agent's card, `host` (resolved, cached 60 s), the last confirmed address
(forgotten after 7 days). Status: the agent's requests (every one noted in memory; within
90 s = on, a long poll lasts up to 55 s), any TCP port of `ports` (500 ms), `ping -c1 -W1`,
a `REACHABLE` neighbor entry; a port or ping answer from an address on a NAS subnet counts
only when the neighbor entry it leaves holds one of the device's MACs (an old address now
used by another host is not the device). Every 60 s, every 5 s while a caller who sees a
device watches, every second during a wake (the wake ends Online on the agent's first
request after it started, or on the device's own answer for a device without agent). A
cancelled wake is recorded as timeout and never notified. Users who are not administrators
get each device without `secureon`, `users` and `notes`, and other users' names in the
history empty (`{kind user, name ""}`: "another user"). Power commands (`Sleep`,
`EnableWol`) go only to agents that reported facts with a version ≥ 0.8.26 (unknown sleep
modes are dropped from the facts and refused); the PC backup page's `command` shows only
Run now and Cancel; a command taken at an earlier contact leaves the plan.

**Wake for backups** (`PcPlan.wake_for_backup`, a linked device): every minute, a PC whose
scheduled backup is due now inside its allowed window (as its agent counts it), not paused,
revoked or running, and off (checked status not online and no agent request for 90 s) is woken
at most once a calendar day and 30 min after its previous wake for a backup (a failed wake is
tried again the next day; task by `rynas`, history `{kind backup}`); its plan carries `woken_ms` until the
next run report or for 2 h. A failed wake for a backup raises `wol.wake_failed` (backup,
warning); the next good wake of the device, its removal or turning wake for backups off
resolves it (`wol.wake_resumed`).

**Downgrade**: rynasd before 0.8.26 cannot read a PC registry (`<state>/pc-agent/registry.json`)
that holds a `Sleep` or `EnableWol` command (an unknown variant): wait until the PCs have taken
their commands, or remove the `command` of those PCs, before going back.

## API v1: Syncthing adoption (S1a)
Module `rynasd::syncthing` (`config`: `config.xml` with roxmltree, minimal rewrite by byte
ranges, volume table and share mapping, the `.stfolder` marker rule, `.stignore` cleaning),
types in `rynas_api_types::syncthing`, design in `../phase2/syncthing.md` §3. Administrators
only; rynas-web forwards both routes. The share set of the catalogue entry is
`PUT /api/v1/apps/installed/{stack}/share-set` (`../phase2/docker-apps.md` §5.2, §6.2). No new
error code. The API key, the GUI password and the keys of a home never appear in an answer or
a log; device ids only as their first 7 characters.

| Method | Path | Body | Response |
|---|---|---|---|
| POST | `/api/v1/syncthing/adopt/preview` | optional `SyncthingAdoptPreviewRequest` {source? `AdoptSourceRef` {kind app\|container\|service\|path, id?, path?}, volumes [{container, host}], run_as? (a NAS user, or `@apps` for the apps' account)} | `SyncthingAdoptPreview` {candidates [`AdoptCandidate` {source, name, home?, running, detail}], source?, home?, files {cert, key, config, https_cert, database none\|v2\|v1}, gui_address?, devices [{id_short, name}], folders [`AdoptFolder` {id, label, path, folder_type, devices, paused, marker_name, host_path?, share?, new_path?, unmapped? no_volume\|no_share\|bad_path, marker verified\|unverified\|missing\|unknown, will_pause, stignore? {before, after, removed, added, kept}}], volumes, owners? {uid, gid, others, user?}, run_as?, shares, grants [`PlannedShareGrant`, only add/raise], compose? {project, working_dir?}, gui_tls_off, listen_addresses, installed?, ok, problems [`AdoptProblem` {code, blocking, fields {name: value}, message (English)}]}. `problems`: what blocks the adoption (`blocking`) or is good to know, as codes the interface translates with their fields (`older_layout_installed` {stack}, `no_home`, `copied_home_source`, `process_uses_home` {pid}, `temporary_home` {home}, `identity_missing`, `database_v1`, `no_database`, `config_invalid` {error}, `config_missing`, `duplicate_folder_ids` {ids}, `run_as_older_layout`, `older_layout_apps_account`, `run_as_invalid` {user, error}, `uid_not_nas_user` {uid}, `no_folders_yet`, `installed_user_differs` {stack, user? (none: the apps' account)}, `owner_differs` {owner or uid, user}, `source_runs`, `no_unit`, `stack_is_source_project` {stack}; a code unknown to a client reads `unknown` and shows `message`). `kept`: lines of other systems' patterns left in because the folder holds folders of that name (a walk of at most 20 000 folders); `grants`: share permission entries the adoption adds for the app's user (they also open the share to that user over SMB and NFS); `compose`: the container's `com.docker.compose.project` labels; `gui_tls_off`: the copy sets `<gui tls="false">` (the rynas proxy serves HTTPS); `listen_addresses`: sync listen addresses other than `default`, relays or port 22000. Candidates, in order: the catalogue app below 2.0.0 (one share at `/data`), other containers whose image or command names Syncthing (home from the mounts: `/var/syncthing` → `<src>/config` when it holds `config.xml`, `/config`, or a mount with `config.xml` + `cert.pem`; volume table = the mounts), users' homes `~/.local/state/syncthing` or `~/.config/syncthing` (unit `syncthing@<user>` or a user unit; running = a `syncthing` process of that uid). A `path` source uses the request's volume table only. 404 for an unknown source; 400 `invalid_value` on `source.path` |
| POST | `/api/v1/syncthing/adopt` | `SyncthingAdoptRequest` {source, volumes, stop_source, apply_stignore, stack?, run_as?, reset_listen} | 202 (`syncthing.adopt`, one at a time: `busy` while another runs). 409 `conflict` when the preview is not `ok` (first problem), the source runs without `stop_source` (field `stop_source`), custom listen addresses without `reset_listen` (field `reset_listen`; with it they become one `default`), or another Syncthing stack than the target is installed; `busy` for the stack. The target never has the name of a container source's compose project (compose would take a container that project's tool recreates for the app's own): the default `syncthing` becomes `syncthing-2` (then `-3`…), a `stack` asked for with that name is 400 `invalid_value` on `stack`, an installed app with that name is a blocking problem (`stack_is_source_project`). The task plans again and runs every check that can fail (config rewrite, share set, render, home not inside the destination) before it touches the old instance. Older catalogue layout: update to 2.0.0 in place; the update moves the folders (below). Other sources: turned off for good whether running or not (container: `docker update --restart=no` when it has a policy, `docker stop` when running; unit: `systemctl disable`, `--now` when active, user units through `--user --machine=<user>@.host`); a `path` source cannot be stopped by rynas: the preview always warns, and a `syncthing` process naming that home (`--home`/`--config`/`--data`, `STHOMEDIR`…, or its user's default home) blocks. Then install the app with the mapped shares and `start: false` (or, when 2.x is installed, stop it; its share set items stay as they are, new shares are added), `.stignore` proposals written when asked (mapped folders with a verified marker only, atomically, never through a symlink), copy `cert.pem`, `key.pem`, `https-*.pem`, `index-v2` / `index-v0.14.0.db` and the rewritten `config.xml` into `<config folder>/config` (a home there is kept as `config.before-adopt-<ms>`; owner the app's PUID:PGID, keys 0600), `up` (or the share set task), rescan every mapped folder left running. cert.pem and key.pem must be regular files of the home (a symlink only when its target is inside the home). The home may belong to another user: it is opened once, every component of its real path from `/` with `O_NOFOLLOW` (a folder above it swapped for a link is refused, never followed to another home), and every file and folder of it is opened through that descriptor and its parents' with `O_NOFOLLOW` (a key file that is a link inside the home along its target, from the home's descriptor) and checked on the open descriptor (links and special files stay behind), so a file swapped for a link during the copy is never read through it. A failure after the source was turned off stops the app and, only when the stop succeeded and no container of the stack runs, removes the stack the adoption installed (a new stack: its folder with the copied home, the folders, share permission entries and route it added, as an uninstall with `delete_data` and `remove_grants`; never a folder that existed before) or puts the installed app's previous home back, puts the `.stignore` files it wrote back and turns the source on again as it was (policy, unit, running), each step logged; otherwise the adopted home stays, the source stays off and the error says so (two instances with one device id must never run). After a success: a container source is removed (`docker rm`, never its volumes); one from a compose project is logged and notified (`syncthing.compose_leftover`); the old home, the device id's first 7 characters and the SHA-256 of the certificate are kept in `<state>/syncthing/state.json` (`adopted`; forgotten only once the stack's folder is surely gone, `ENOENT` in a stacks folder that could be read, never because one listing came back empty), and every detection pass stops any other running container (the app's own are found by their compose working directory being the rynas stack folder, never by the project name alone) that mounts that home (or a folder inside or holding it) or whose Syncthing home holds that certificate, and any host process (host mount namespace) using that home (`docker update --restart=no` + `docker stop`; the process's systemd unit disabled with `--now`, else `SIGTERM`), notified as `syncthing.duplicate_stopped`. The old home is never changed |

Mapping: a folder path goes through the volume table (longest container prefix; `~/` = the
old user's home), then to the share whose path holds it (longest), at `/shares/<share>/<rest>`.
Folders outside the table or every share keep their path in the copy and are paused. The
marker is `<folder>/<markerName>/syncthing-folder-<first 3 bytes of sha256(id), hex>.txt`
(Syncthing `lib/config/folderconfiguration.go`); a marker folder without that file (older
Syncthing) counts as unverified: such folders are paused, never "fixed". The app runs as a NAS
user (the entry's `run_as`, `../phase2/docker-apps.md` §6.2): `run_as` is the request's choice,
else the NAS user owning most synchronized files (`owners.user`); a uid no NAS user has is a
problem (the ownership remap of Users & Groups gives it one). The copied home belongs to that
user (keys 0600) and the shares are granted to them. An installed app keeps its user: it is
the proposal (`@apps` for the apps' account), a different `run_as` is a problem (uninstall and
install again); the older catalogue layout keeps the apps' account. `@apps` names the apps'
account explicitly in the request and in the preview.

Update from the older layout (`apps.update` from entry 1.x to 2.x, also inside an adoption):
once the container answers, every Syncthing folder below `/data` gets
`PATCH /rest/config/folders/{id}` with its path below `/shares/<item>` (and `paused` when its
marker is not verified on the host), then the moved folders are rescanned. A failure is a
warning line: the update stays done and those folders stay paused or in error, never deleted.
This is the only per-app step of `update_task`.

## API v1: Syncthing state (S1b)
Modules `rynasd::syncthing::live` (detection, REST client, event loop, alerts, crypt hooks,
routes) and `rynasd::syncthing::model` (pure state and alerts), types in
`rynas_api_types::syncthing`, page `crates/rynas-ui/src/pages/syncthing/` (sidebar entry
`syncthing` after `services`, shown to administrators while Docker is present), design in
`../phase2/syncthing.md` §4. Administrators only; rynas-web forwards every route. No new error
code; the API key never leaves rynasd, device ids only as their first 7 characters.

Detection: the installed stacks of the catalogue entry `syncthing` (any stack name; the first
by name is the default, `?stack=` picks another), whether a container of the stack runs, base
URL `http://127.0.0.1:<WEB_PORT>` and key `ST_API_KEY` from the stack's `.env`, the binds from
`SYNC_SHARES` (`/shares/<item>`) and the older `SYNC_SHARE` (`/data`); again on every Docker
change hint (debounced 2 s) and every minute. One event loop per running instance: position
(`/rest/events?since=0&limit=1`), full read (system status and version, config folders and
devices, connections, device and folder stats, `/metrics` conflict counters when reachable,
then `db/status`, `folder/errors` and `db/completion` per folder and device), then the long
poll `/rest/events?since=&timeout=60&events=<fixed mask>`. A full read again on an id gap, a
smaller id, any connection error (Syncthing restarted) and after `ConfigSaved` (then
`db/status` only for new folders); device stats every 10 minutes. Conflict copies: names with
`.sync-conflict-` in `ItemFinished` (not deletions, not failed items), the last 50 per folder in
memory, forgotten when the file is gone at the next read; count = Syncthing's counter at the
last full read + copies seen since. A changed `startTime` of `/rest/system/status` (compared
every 30 s) is a restart too. A Docker error in detection keeps the previous running set; a
stacks folder that cannot be read (no Docker volume yet, the volume not mounted or failing)
keeps the stacks found last, and before a first good listing nothing counts as gone. A stack
runs when a running container belongs to it by its compose working directory (the rynas stack
folder), never by the project name alone. State file `<state>/syncthing/state.json` (0600):
settings, the folders paused by rynas, the adopted sources and the notified alert conditions
(folder errors, unseen devices, down), per stack, so resolutions are sent after a restart of
rynasd; a stack that goes away has its open alerts resolved quietly, and
`device_unseen_days` at 0 resolves the unseen devices. The file is written off the runtime
thread by one writer at a time, with the newest state (changes close together make one
write).

| Method | Path | Body | Response |
|---|---|---|---|
| GET | `/api/v1/syncthing[?stack=]` | — | `SyncthingState` {installed? {stack, version, running}, other_stacks, reachable, unreachable? stopped\|settings\|not_answered\|error, error? (the technical detail of `settings` and `error`: the missing `.env` value, the REST error), device? {id_short, name, version}, folders [`SyncthingFolder` {id, label, path, share?, sub_path?, folder_type, state, paused, paused_by_rynas, locked, error?, errors (first 20 {path, error}), error_count, need_bytes, global_bytes, in_sync_bytes, completion [{id_short, name, completion, need_bytes, connected}], last_scan_ms?, last_file?, conflicts, conflict_files}], devices [{id_short, name, connected, paused, address?, connection_type?, last_seen_ms?, folders}], shares [{share, snapshots_scheduled}], settings, read_ms?}. Not installed: `installed` absent; stopped or silent: `reachable` false with `unreachable` (and `error`) |
| POST | `/api/v1/syncthing/folders/{id}/pause\|resume\|rescan[?stack=]` | — | 204. `PATCH /rest/config/folders/{id}` `{paused}` or `POST /rest/db/scan`. 409 `conflict` when the app does not run, or on resume while the folder's encrypted share is locked; 404 unknown folder or action; 503 `backend_unavailable` when Syncthing refuses or does not answer. A resume forgets "paused by rynas" |
| GET | `/api/v1/syncthing/settings` | — | `SyncthingSettings` {device_unseen_days (default 7, 0 = off), conflicts_alert (default true)} |
| PUT | `/api/v1/syncthing/settings` | `SyncthingSettings` | the settings; 400 `invalid_value` (`device_unseen_days` above 365) |
