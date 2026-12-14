# Surveillance V1 ("cameras"): work packages

Date: 2026-12-13. Milestone V1 of `02-roadmap.md`; API in `01-architecture.md` §4.4 "V1 API";
types in `crates/rynas-api-types/src/surveillance.rs`. The skeleton (contracts, stubs answering
501 `not_available` or `DriverError::NotImplemented`, `Todo (X)` notes in each file's doc
comment) compiles and is tested; each package fills its own files.

## Rules for every package

- **Own files only.** A file listed under "owns" is edited by that package alone. "May append"
  means: add new items (functions, routes, i18n keys, CSS rules, fixtures) at the end of the
  file or of the marked block, never change or reorder existing ones.
- **Frozen contracts**: `crates/rynas-api-types/src/surveillance.rs`, the traits and types of
  `crates/rynas-surveillance/src/drivers/mod.rs`, `crates/rynas-surveillance/src/api/mod.rs`,
  `crates/rynas-surveillance/src/server.rs` (`Ctx`, `Fail`, `user_of`, `with_db`),
  `crates/rynas-surveillance/Cargo.toml`. A change goes through the integrator (whoever merges
  the packages), additive only (new optional fields with `#[serde(default)]`).
- Dependencies are already there: `reqwest` 0.13 (native TLS, as rynasd), `quick-xml` 0.42,
  `md-5`, `sha1`, `sha2`, `base64`, `getrandom`, `zeroize`. Ask before adding any other.
- Code edits with serena; builds, tests and clippy only through `rbuild` (`rbuild cargo test -q
  -p rynas-surveillance`, `rbuild cargo clippy -q -p <crate> --all-targets -- -D warnings`).
- Never a password in a log, an error, a task log, an API answer, the index or a fixture
  (fixtures scrubbed: no MAC, serial, IP, credentials). URLs through `drivers::http::redact_url`.
- Test bench: `tools/ui-audit/fakecam.py` (`--selftest`; login `bench`/`bench-pass`;
  `FAKE_CAMS=1 tools/ui-audit/start.sh`). Fixtures in `crates/rynas-surveillance/tests/fixtures/<driver>/`.
- Do not touch `crates/rynas-mp4` (another agent).
- Certainty over guesses: for every protocol detail and camera quirk, read how mature projects do it in their sources (Frigate, go2rtc, Home Assistant's `onvif`, `hikvision`, `foscam` and `reolink` integrations and their libraries such as `onvif-zeep-async`, `pyhik`, `libpyfoscam`, Scrypted, Moonfire NVR) via `gh api`/raw GitHub files, and cite the file in a code comment where it shaped a decision. Reference only: no code copied from GPL projects.

## Packages

### A. Discovery + firewall reply hole

- Owns: `crates/rynas-surveillance/src/discovery.rs`, `crates/rynas-surveillance/src/api/discovery.rs`,
  `crates/rynasd/src/surveillance_plugin/discovery.rs`, `crates/rynas-surveillance/tests/fixtures/discovery/`.
- May append: `crates/rynasd/src/firewall.rs` (one function adding/removing a temporary UDP
  accept rule for a port, not persisted), `tools/ui-audit/fakecam.py` (discovery quirks only).
- Done when: multicast + unicast probes against fakecam return the cameras with ONVIF port and
  path; the reply hole exists only during the scan; configured cameras carry their id.

### B. ONVIF client (device, media, snapshot, PullPoint)

- Owns: `crates/rynas-surveillance/src/drivers/onvif.rs` (may split into
  `drivers/onvif/{mod,soap,events}.rs` — then it owns that folder), `tests/fixtures/onvif/`.
- Uses (does not edit): `drivers/http.rs` (C).
- Done when: `OnvifProbe` reads identity, profiles → main/sub streams (path and query only),
  snapshot, event topics; `PullPoint` delivers motion/tamper/IO from fakecam with renew,
  re-subscribe after a camera reboot and unsubscribe on stop (no leaked pull points);
  WS-UsernameToken works against fakecam's clock-offset fault.

### C. ISAPI alertStream + deviceInfo, shared HTTP client

- Owns: `crates/rynas-surveillance/src/drivers/isapi.rs`, `crates/rynas-surveillance/src/drivers/http.rs`,
  `tests/fixtures/isapi/`.
- Done when: Digest (MD5, SHA-256) and Basic fallback, pinning on first use, login back-off;
  `IsapiProbe` reads deviceInfo, channels, snapshot, triggers and the setup findings (motion off,
  empty schedule, notify center off); `AlertStream` delivers VMD and PIR (pulses without
  `inactive` included), heartbeats only feed liveness, reconnects alone; works with fakecam's
  multipart quirks. B and D get the client early: land `http.rs` first.

### D. Foscam CGI probe + polling

- Owns: `crates/rynas-surveillance/src/drivers/foscam.rs`, `tests/fixtures/foscam/`.
- Uses (does not edit): `drivers/http.rs` (C) with `AuthMode::InQuery`.
- Done when: `FoscamProbe` reads identity, streams (`/videoMain`, `/videoSub`), snapshot, motion
  config findings; `DevStatePoll` shows motion within ≤ 1.5 s on fakecam, edges both ways,
  back-off on -2; no `usr`/`pwd` value anywhere in logs or errors (test).

### E. rynasd secrets + access.json + delivery (and the plugin's receiving end)

- Owns: `crates/rynasd/src/surveillance_plugin.rs` (except the `discovery` submodule, A),
  `crates/rynas-surveillance/src/secrets.rs`, `crates/rynas-surveillance/src/access.rs`,
  `crates/rynas-surveillance/src/api/internal.rs`, a new `crates/rynasd/tests/surveillance.rs`.
- May append: `crates/rynasd/src/main.rs` (spawn/startup delivery and `config_changed` hook,
  next to the Photos lines), `crates/rynas-web/src/proxy.rs` and `crates/rynas-web/src/auth.rs`
  (only if a rynasd route is added; the V1 ones are already forwarded).
- Done when: secrets sealed in `<state>/surveillance/secrets.json` (0600), never returned (GET
  shows set + user name), delivered on change, at rynasd start, after a plugin restart and on
  sync, pruned by `SecretsAck`; test before save probes through `internal/probe` without storing;
  `access.json` rewritten on users/groups applies; `grep` finds no test password in the plugin's
  DB, logs or answers.

### F. Camera CRUD API + permissions + registry + health / event-source supervisor

- Owns: `crates/rynas-surveillance/src/camera/` (`mod.rs`, `store.rs`, `rights.rs`,
  `supervisor.rs`), `crates/rynas-surveillance/src/health.rs`, `crates/rynas-surveillance/src/probe.rs`,
  `crates/rynas-surveillance/src/api/cameras.rs`, `crates/rynas-surveillance/src/api/settings.rs`.
- May append: `crates/rynas-surveillance/src/db.rs` (migration 2 at the end of `MIGRATIONS`:
  `onvif_port`, `onvif_path`, global `event_source`, `quiet_warn_h`, the camera's chosen source;
  plus a test), `crates/rynas-surveillance/src/main.rs` (load the registry and access list,
  start the supervisor), `crates/rynas-surveillance/src/server.rs` tests module.
- Done when: CRUD with rights (404 for cameras without a right, 403 for missing `manage`/admin),
  settings and permissions round-trip, overrides resolved (`Settings::with`), the supervisor
  runs the picked source per enabled camera with credentials and restarts it on change, health
  shows connected / events arriving / last event / quiet too long / events lost since / errors,
  walk test lists raw events, probe merges drivers and recommends the source; `Activity`
  follows the enabled count.

### G. UI: cameras list, add wizard, camera page with health and walk test

- Owns (new files): `crates/rynas-surveillance-ui/src/cameras.rs` (list + health colours),
  `crates/rynas-surveillance-ui/src/wizard.rs` (discovery or address → test with password →
  choose streams and event source → save → credentials), `crates/rynas-surveillance-ui/src/camera_page.rs`
  (health indicator, findings, per-camera overrides of the global settings with "default"
  shown, walk test, permissions for administrators).
- May append: `crates/rynas-surveillance-ui/src/lib.rs` (module declarations and the Cameras
  section's view), `src/api.rs` (calls), `src/i18n.rs` (keys, en/it/ru/zh-CN, glossary of
  `docs/quality/guidelines.md` §2.3), `style/surveillance.css`.
- Rules: no horizontal scroll inside any element; times from the browser's locale and 12/24 h
  preference; tested in headless chromium with real clicks against fakecam
  (`FAKE_SURVEILLANCE=1 FAKE_CAMS=1 tools/ui-audit/start.sh`). Builds against the 501 stubs
  until E and F land (empty and error states first).

## Order and integration

C's `http.rs` first (B and D depend on it), then everything in parallel. F's registry and
supervisor call the drivers only through `drivers::probes()`/`drivers::event_source()`. The
integrator merges, runs `rbuild cargo test -q -p rynas-surveillance -p rynas-api-types -p rynasd
-p rynas-web` and clippy, then the V1 "done when" of `02-roadmap.md` on the home cameras.
