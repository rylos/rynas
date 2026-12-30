//! Endpoints passed through to `rynasd` unchanged: configuration, tasks, users and shares,
//! the storage views rynas-web has nothing to add to, and the routes of the hardware modules
//! (`/modules/<id>/…`, forwarded by prefix: rynas-web knows no module; rynasd has the routes
//! only where the module is detected and answers 404 elsewhere).
//!
//! The session and CSRF checks have already run ([`crate::auth::require_session`]); the
//! request goes on through [`RynasdClient::send`](crate::rynasd_client::RynasdClient::send)
//! with the session user, and the answer comes back as is (status, JSON or text body, task
//! log headers). SSE streams end with their session, like the metrics stream.

use axum::body::{Body, to_bytes};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderName, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post, put};
use axum::{Extension, Router};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use rynas_api_types::{TASK_LOG_COMPLETE, TASK_LOG_NEXT_OFFSET, error_codes};

use crate::app::AppState;
use crate::auth::CurrentSession;
use crate::conn::{Client, LocalAddr};
use crate::error::Error;
use crate::rynasd_client::PAM_REALM;
use rynas_auth::ipc::{AUTH_FRESH_HEADER, CLIENT_ADDR_HEADER, HOST_HEADER, LOCAL_ADDR_HEADER, REALM_HEADER};
use rynas_auth::session::SessionData;

/// Largest request body forwarded (guidelines M3).
const MAX_BODY: usize = 1 << 20;

/// The forwarded routes (relative to `/api/v1`). Listed one by one so that unknown paths
/// keep the 401/404 behaviour of the rest of the API.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/config/pending", get(forward))
        .route("/config/apply", post(forward))
        .route("/config/discard", post(forward))
        .route("/config/revisions", get(forward))
        .route("/config/revisions/{n}", get(forward))
        .route("/config/revisions/{n}/restore", post(forward))
        .route("/config/drift", get(forward))
        .route("/config/drift/{key}/import", post(forward))
        .route("/config/drift/{key}/overwrite", post(forward))
        .route("/system/hostname", get(forward).put(forward))
        .route("/system/model-name", get(forward).put(forward))
        // HTTPS certificate of the web interface (W0): details, local CA download, import,
        // back to the local certificate; the served pair is reloaded right after a change
        .route("/system/tls", get(forward))
        .route("/system/tls/ca", get(forward))
        .route("/system/tls/import", post(forward_tls))
        .route("/system/tls/local", post(forward_tls))
        .route("/tasks", get(forward))
        .route("/tasks/stream", get(forward))
        .route("/tasks/{id}", get(forward))
        .route("/tasks/{id}/log", get(forward))
        .route("/tasks/{id}/cancel", post(forward))
        // storage views and plans (disks are enriched with bays: crate::storage_api)
        .route("/storage/arrays", get(forward))
        .route("/storage/filesystems", get(forward))
        .route("/storage/tree", get(forward))
        .route("/storage/places", get(forward))
        .route("/storage/plan/volume", post(forward))
        .route("/storage/plan/grow", post(forward))
        .route("/storage/plan/replace", post(forward))
        .route("/storage/plan/complete", post(forward))
        .route("/storage/plan/scrub", post(forward))
        // storage write side: plans executed as tasks, LUKS, subvolumes, settings
        .route("/storage/volumes", post(forward))
        .route("/storage/volumes/{name}/grow", post(forward))
        .route("/storage/volumes/{name}/replace", post(forward))
        .route("/storage/volumes/{name}/complete", post(forward))
        .route("/storage/volumes/{name}/scrub", post(forward))
        .route("/storage/volumes/{name}/unlock", post(forward))
        .route("/storage/volumes/{name}/lock", post(forward))
        .route("/storage/volumes/{name}/reveal-recovery-key", post(forward))
        .route("/storage/volumes/{name}/new-recovery-key", post(forward))
        .route("/storage/imports", get(forward).post(forward))
        .route("/storage/imports/{name}", put(forward).delete(forward))
        .route("/storage/imports/{name}/mount", post(forward))
        .route("/storage/imports/{name}/folders", get(forward))
        .route("/storage/imports/arrays/{uuid}/open", post(forward))
        .route("/storage/unfinished", get(forward))
        .route("/storage/unfinished/{name}/clean", post(forward))
        .route(
            "/storage/volumes/{name}/luks-header",
            get(forward).delete(forward),
        )
        .route(
            "/storage/volumes/{name}/settings",
            get(forward).put(forward),
        )
        .route(
            "/storage/volumes/{name}/subvolumes",
            get(forward).post(forward),
        )
        .route(
            "/storage/volumes/{name}/subvolumes/{sub}",
            put(forward).delete(forward),
        )
        .route("/storage/disks/{name}/settings", get(forward).put(forward))
        // a btrfs filesystem missing a device: repairs, degraded mount, its setting
        .route("/storage/btrfs/{uuid}/replace", post(forward))
        .route("/storage/btrfs/{uuid}/remove-missing", post(forward))
        .route("/storage/btrfs/{uuid}/convert", post(forward))
        .route("/storage/btrfs/{uuid}/mount-degraded", post(forward))
        .route("/storage/btrfs/{uuid}/settings", get(forward).put(forward))
        .route("/storage/btrfs/{uuid}/reset-errors", post(forward))
        // SMART warnings marked as seen (counts read by rynasd, never sent by the client)
        .route(
            "/storage/disks/{name}/health-ack",
            post(forward).delete(forward),
        )
        // deduplication of shared folders (D-DEDUP; administrators, checked in rynasd)
        .route("/storage/dedup", get(forward))
        .route("/storage/dedup/install", post(forward))
        .route("/storage/dedup/jobs/{key}", put(forward).delete(forward))
        .route("/storage/dedup/jobs/{key}/estimate", post(forward))
        .route("/storage/dedup/jobs/{key}/run", post(forward))
        .route("/storage/dedup/jobs/{key}/stop", post(forward))
        .route("/storage/dedup/jobs/{key}/history", get(forward))
        .route("/storage/dedup/jobs/{key}/reset", post(forward))
        // users, groups, shares, SMB and NFS (step 8)
        .route("/users", get(forward).post(forward))
        .route("/users/{name}", get(forward).put(forward).delete(forward))
        .route("/users/{name}/password", post(forward_password))
        // remembered browsers: an administrator's view of a user's (crate::auth)
        .route("/users/{name}/trusted-browsers", get(crate::auth::user_trusted_browsers))
        .route("/users/{name}/trusted-browsers/{id}", delete(crate::auth::user_trusted_browser_revoke))
        .route("/users/{name}/trusted-browsers/revoke-all", post(crate::auth::user_trusted_browsers_revoke_all))
        // how long a sign-in may remember a browser (config key auth.trust)
        .route("/auth/trust-settings", get(forward).put(forward))
        .route("/users/adopt", post(forward))
        .route("/groups", get(forward).post(forward))
        .route("/groups/adopt", post(forward))
        // UID/GID changes and ownership remap (dry run, task)
        .route("/ids/plan", post(forward))
        .route("/ids/remap", post(forward))
        .route("/groups/{name}", get(forward).put(forward).delete(forward))
        .route("/services/smb", get(forward).put(forward))
        .route("/services/smb/recycle-cleanup", post(forward))
        .route("/services/nfs", get(forward).put(forward))
        // rsync service: settings, modules, accounts; rsync passwords (immediate, audited)
        .route("/services/rsync", get(forward).put(forward))
        .route("/services/rsync/password/{user}", post(forward))
        .route("/services/rsync/password/{user}/remove", post(forward))
        // SSH service: settings with a confirmed trial, keys, logins of the last day
        .route("/services/ssh", get(forward).put(forward))
        .route("/services/ssh/confirm", post(forward))
        .route("/services/ssh/rollback", post(forward))
        .route("/services/ssh/logins", get(forward))
        .route("/services/ssh/keys/{user}", get(forward).post(forward))
        .route("/services/ssh/keys/{user}/remove", post(forward))
        // the firewall: the client's and the local address, for the lockout guard
        .route("/network/firewall", get(forward_client).put(forward_client))
        .route("/network/firewall/confirm", post(forward_client))
        .route("/network/firewall/rollback", post(forward_client))
        // user homes: setting, home moves (plan, task, confirm, undo)
        .route("/services/homes", get(forward).put(forward))
        .route("/services/homes/move/plan", post(forward))
        .route("/services/homes/move", post(forward))
        .route("/services/homes/move/{name}/finish", post(forward))
        .route("/services/homes/move/{name}/undo", post(forward))
        .route("/shares", get(forward).post(forward))
        .route("/shares/{name}", get(forward).put(forward).delete(forward))
        .route("/shares/{name}/effective", get(forward))
        .route("/shares/{name}/nocow", post(forward))
        // encrypted folders (D-CRYPT E1)
        .route("/shares/{name}/unlock", post(forward))
        .route("/shares/{name}/lock", post(forward))
        .route("/shares/{name}/crypt/password", post(forward))
        .route("/shares/{name}/crypt/auto-unlock", put(forward))
        .route("/crypt", get(forward))
        .route("/crypt/install", post(forward))
        .route("/crypt/folders", post(forward))
        .route("/crypt/folders/{volume}/{name}/reveal-recovery-key", post(forward_fresh))
        .route("/crypt/folders/{volume}/{name}/recovery-key", post(forward))
        .route("/crypt/folders/{volume}/{name}/recovery-key-saved", post(forward))
        .route("/crypt/recovery-pending", get(forward))
        .route("/shares/plan/delete", post(forward))
        // each share's own size (answered at once from rynasd's cache)
        .route("/share-sizes", get(forward))
        // Storage > Space: what takes room, previews and deletions as tasks, pins, guardrails
        .route("/space", get(forward))
        .route("/space/scan", post(forward))
        .route("/space/plan", get(forward))
        .route("/space/preview", post(forward))
        .route("/space/previews/{id}", get(forward))
        .route("/space/delete", post(forward))
        .route("/space/actions/{kind}", post(forward))
        .route("/space/review/delete", post(forward))
        .route("/space/pins", get(forward))
        .route("/space/pin", post(forward))
        .route("/space/unpin", post(forward))
        .route("/space/settings", get(forward).put(forward))
        .route("/folders", get(forward))
        .route("/folders/plan/delete", post(forward))
        .route("/folders/{volume}/{name}", delete(forward))
        // notifications (P3): list, ack, silences, targets, rules; live changes come on
        // /events as `notification`
        .route("/notifications", get(forward))
        .route("/notifications/ack-all", post(forward))
        .route("/notifications/silence", post(forward))
        .route("/notifications/silences", get(forward))
        .route("/notifications/silences/{id}", delete(forward))
        .route("/notifications/targets", get(forward).post(forward))
        .route(
            "/notifications/targets/{id}",
            get(forward).put(forward).delete(forward),
        )
        .route("/notifications/targets/{id}/test", post(forward))
        .route("/notifications/rules", get(forward).post(forward))
        .route(
            "/notifications/rules/{id}",
            get(forward).put(forward).delete(forward),
        )
        .route("/notifications/{id}/ack", post(forward))
        // task scheduler and snapshots (P3)
        .route("/scheduler/tasks", get(forward).post(forward))
        .route("/scheduler/tasks/preview-calendar", post(forward))
        .route("/scheduler/preview", post(forward))
        .route(
            "/scheduler/tasks/{id}",
            get(forward).put(forward).delete(forward),
        )
        .route("/scheduler/tasks/{id}/run", post(forward))
        .route("/scheduler/tasks/{id}/conflicts", get(forward))
        .route("/scheduler/queue", get(forward))
        .route("/scheduler/tasks/{id}/enable", post(forward))
        .route("/scheduler/tasks/{id}/disable", post(forward))
        .route("/scheduler/tasks/{id}/history", get(forward))
        .route("/scheduler/tasks/{id}/history/{n}", get(forward))
        // pauses of the scheduled starts (the scheduling gate skips them)
        .route("/scheduler/tasks/{id}/pause", post(forward))
        .route("/scheduler/tasks/{id}/resume", post(forward))
        .route("/scheduler/pause", get(forward).post(forward))
        .route("/scheduler/resume", post(forward))
        // live output of the running invocation: SSE, counted like /events (crate::streams)
        .route("/scheduler/tasks/{id}/live", get(forward))
        .route("/scheduler/system-timers", get(forward))
        .route("/scheduler/cron-entries", get(forward))
        // the global Schedule page (S5)
        .route("/scheduler/overview", get(forward))
        .route("/scheduler/runs", get(forward))
        .route("/scheduler/maintenance-window", get(forward).put(forward))
        .route("/snapshots", get(forward))
        .route("/snapshots/system", get(forward).put(forward))
        .route("/snapshots/jobs", get(forward).post(forward))
        .route("/snapshots/jobs/preview-retention", post(forward))
        .route(
            "/snapshots/jobs/{name}",
            get(forward).put(forward).delete(forward),
        )
        // snapshot replication to other NAS (btrbk targets): administrators only, reads
        // included (key material, remote addresses: auth::admin_read)
        .route("/snapshots/replication", get(forward).post(forward))
        .route("/snapshots/replication/ssh-key", get(forward).post(forward))
        .route("/snapshots/replication/host-keys", post(forward))
        .route(
            "/snapshots/replication/{job}/{id}",
            get(forward).put(forward).delete(forward),
        )
        .route("/snapshots/replication/{job}/{id}/run", post(forward))
        .route("/snapshots/replication/{job}/{id}/snapshots", get(forward))
        .route(
            "/snapshots/replication/{job}/{id}/snapshots/{name}/browse",
            get(forward),
        )
        .route(
            "/snapshots/replication/{job}/{id}/snapshots/{name}/restore",
            post(forward),
        )
        .route(
            "/snapshots/replication/{job}/{id}/snapshots/{name}/promote",
            post(forward),
        )
        .route("/snapshots/{id}", delete(forward))
        .route("/snapshots/{id}/browse", get(forward))
        .route("/snapshots/{id}/restore", post(forward))
        .route("/snapshots/{id}/rollback", post(forward))
        .route("/snapshots/{id}/preview-rollback", get(forward))
        // hardware modules: every route of a module, by prefix; the provider-neutral bay
        // identify; the power schedule (P4)
        .route("/modules/{id}/{*rest}", any(forward))
        .route("/hardware/bays/{n}/identify", post(forward))
        .route("/power/schedule", get(forward).put(forward))
        .route("/power/next", get(forward))
        // manual restart and shut down: warnings, the action (a task), cancel of a delayed one
        .route("/system/power", get(forward).post(forward))
        .route("/system/power/cancel", post(forward))
        .route("/system/zram", get(forward).post(forward))
        // optional plugins installed from the interface
        .route("/plugin-store", get(forward))
        .route("/plugin-store/{id}/install", post(forward))
        .route("/plugin-store/{id}/remove", post(forward))
        // processes (D-PROCESSES; administrators, reads included, checked in rynasd)
        .route("/processes", get(forward))
        .route("/processes/{pid}", get(forward))
        .route("/processes/{pid}/signal", post(forward))
        .route("/processes/{pid}/priority", post(forward))
        .route("/processes/{pid}/restart-service", post(forward))
        // date, time and time zone (D-TIME): state and settings, zones, manual time, sync now
        .route("/system/time", get(forward).post(forward))
        .route("/system/time/zones", get(forward))
        .route("/system/time/set", post(forward))
        .route("/system/time/sync-now", post(forward))
        // PC backup, receive side: btrbk targets of the PCs (D-PCBACKUP phase 2)
        .route("/pc-backups/setup", get(forward))
        .route("/pc-backups/plan/adopt", post(forward))
        .route("/pc-backups/targets", get(forward).post(forward))
        .route("/pc-backups/targets/{device}", get(forward).put(forward).delete(forward))
        .route("/pc-backups/targets/{device}/usage", post(forward))
        .route("/pc-backups/targets/{device}/browse", get(forward))
        .route("/pc-backups/targets/{device}/copy-out", post(forward))
        .route("/pc-backups/plan/retention", post(forward))
        .route("/pc-backups/targets/{device}/prune", post(forward))
        .route("/pc-backups/targets/{device}/sizes", post(forward))
        .route("/pc-backups/targets/{device}/snapshots/{name}", delete(forward))
        // UPS (P6): the shutdown policy and the battery test; the status itself is
        // read from upsd by rynas-web (`/ups`, `ups.status` events)
        .route("/ups/settings", get(forward).put(forward))
        .route("/ups/test", post(forward))
        .route("/ups/install", post(forward))
        .route("/ups/update-nut", post(forward))
        // UPS setup wizard: state, USB detection task, drivers, plan of an apply
        .route("/ups/device", get(forward).put(forward))
        .route("/ups/detect", post(forward))
        .route("/ups/drivers", get(forward))
        .route("/ups/plan/device", post(forward))
        .route("/ups/netserver", get(forward).put(forward))
        .route("/ups/plan/netserver", post(forward))
        // system updates (P6): apt list and tasks, automatic updates, kernel / DOM
        .route("/updates", get(forward))
        .route("/updates/check", post(forward))
        .route("/updates/install", post(forward))
        .route("/updates/autoremove", post(forward))
        .route("/updates/packages/{name}/changelog", post(forward))
        .route("/updates/auto", get(forward).put(forward))
        .route("/updates/kernel", get(forward))
        .route("/updates/kernel/channel", get(forward))
        .route("/updates/kernel/policy", get(forward).put(forward))
        .route("/updates/kernel/install", post(forward))
        .route("/updates/kernel/series", post(forward))
        .route("/updates/backports", get(forward).put(forward))
        // software repositories (D-REPOS): apt sources, checks, writes as tasks
        .route("/repositories", get(forward))
        .route("/repositories/entries/toggle", post(forward))
        .route("/repositories/official", put(forward))
        .route("/repositories/third-party", post(forward))
        .route("/repositories/third-party/{file}", delete(forward))
        .route("/repositories/key-preview", post(forward))
        .route("/repositories/check", post(forward))
        .route("/repositories/mirror-test", post(forward))
        .route("/repositories/modernize", post(forward))
        // removable drives: state, actions as tasks, settings; changes come on /events
        // as `removable.state`
        .route("/removable", get(forward))
        .route("/removable/refresh", post(forward))
        .route("/removable/mounts", get(forward))
        .route("/removable/settings", get(forward).put(forward))
        .route("/removable/mount-all", post(forward))
        .route("/removable/remove-all", post(forward))
        .route("/removable/volumes/{name}/mount", post(forward))
        .route("/removable/volumes/{name}/unmount", post(forward))
        .route("/removable/volumes/{name}/unlock", post(forward))
        .route("/removable/volumes/{name}/lock", post(forward))
        .route("/removable/volumes/{name}/holders", get(forward))
        .route("/removable/drives/{name}/remove", post(forward))
        // Docker (phase 2, D1): engine status, install and settings, listings, actions as
        // tasks, logs (JSON and SSE), stacks on disk, snapshots, update check; live samples
        // and change hints come on /events as `docker.stats` / `docker.changed`
        .route("/docker/status", get(forward))
        .route("/docker/settings", get(forward).put(forward))
        .route("/docker/plan/engine", post(forward))
        .route("/docker/install", post(forward))
        .route("/docker/engine/migrate", post(forward))
        .route("/docker/containers", get(forward))
        .route("/docker/containers/{id}/logs", get(forward))
        .route("/docker/containers/{id}/logs/stream", get(forward))
        .route("/docker/containers/{id}/{action}", post(forward))
        .route("/docker/stacks", get(forward).post(forward))
        .route("/docker/stacks/validate", post(forward))
        .route("/docker/convert-run", post(forward))
        .route("/docker/images/search", get(forward))
        .route("/docker/images/tags", get(forward))
        .route("/docker/images/compose", post(forward))
        // adoption (§5.7): preview GET, adopt POST; import and its preview
        .route("/docker/stacks/import", post(forward))
        .route("/docker/stacks/import/preview", post(forward))
        .route("/docker/stacks/{name}/adopt", get(forward).post(forward))
        .route("/docker/stacks/{name}", get(forward))
        .route("/docker/stacks/{name}/files", get(forward).put(forward))
        .route("/docker/stacks/{name}/snapshots", get(forward).post(forward))
        .route("/docker/stacks/{name}/snapshots/{id}", delete(forward))
        .route("/docker/stacks/{name}/{action}", post(forward))
        .route("/docker/images", get(forward))
        .route("/docker/images/prune", post(forward))
        .route("/docker/volumes", get(forward))
        .route("/docker/networks", get(forward))
        .route("/docker/df", get(forward))
        .route("/docker/stats", get(forward))
        .route("/docker/updates", get(forward))
        .route("/docker/updates/check", post(forward))
        // app catalogue (phase 2, A2): cards, entry detail and images, install plan and
        // install, installed apps, update plan, update, rollback, convert, uninstall
        .route("/apps/catalog", get(forward))
        .route("/apps/catalog/{id}", get(forward))
        .route("/apps/catalog/{id}/icon", get(forward))
        .route("/apps/catalog/{id}/screenshots/{file}", get(forward))
        .route("/apps/catalog/{id}/plan", post(forward))
        .route("/apps/catalog/{id}/install", post(forward))
        // signed online catalogue: its state and "Check now"
        .route("/apps/catalog-source", get(forward))
        .route("/apps/catalog-source/check", post(forward))
        .route("/apps/repos", get(forward).post(forward))
        .route("/apps/repos/{id}", delete(forward))
        .route("/apps/repos/{id}/check", post(forward))
        .route("/apps/installed", get(forward))
        .route("/apps/update-many", post(forward))
        .route("/apps/installed/{stack}", get(forward))
        .route("/apps/installed/{stack}/update", get(forward).post(forward))
        .route("/apps/installed/{stack}/share-set", put(forward))
        .route("/apps/installed/{stack}/share-set/plan", post(forward))
        .route("/apps/installed/{stack}/photos", get(forward))
        .route("/apps/installed/{stack}/photos/sync", post(forward))
        .route("/apps/installed/{stack}/photos/key", post(forward))
        .route("/apps/installed/{stack}/photos/users/{user}", post(forward))
        // the Photos plugin's libraries, administrators only (docs/photos/01-architecture.md §2)
        .route("/photos/libraries", get(forward))
        .route("/photos/libraries/shared", put(forward))
        .route("/photos/sync", post(forward))
        .route("/photos/map", get(forward).post(forward).delete(forward))
        .route("/photos/faces", get(forward).post(forward).delete(forward))
        // the Surveillance plugin's credentials, test before save and discovery, administrators
        // only (docs/surveillance/01-architecture.md "V1 API")
        .route("/surveillance/cameras/{id}/secret", get(forward).put(forward).delete(forward))
        .route("/surveillance/cameras/test", post(forward))
        .route("/surveillance/discovery", post(forward))
        .route("/surveillance/sync", post(forward))
        // V2: the recordings location (rynasd, administrators)
        .route("/surveillance/storage", get(forward).put(forward))
        // the recordings folders on several volumes, with their margin and cap (2026-12-15)
        .route("/surveillance/storage/folders", post(forward))
        .route("/surveillance/storage/folders/{id}", put(forward).delete(forward))
        // V5: the MQTT broker's password (rynasd seals it, administrators)
        .route("/surveillance/mqtt/secret", get(forward).put(forward).delete(forward))
        .route("/apps/installed/{stack}/{action}", post(forward))
        // Syncthing adoption (docs/phase2/syncthing.md §3)
        .route("/syncthing/adopt/preview", post(forward))
        .route("/syncthing/adopt", post(forward))
        // the installed app: state, folder actions, settings (§4)
        .route("/syncthing", get(forward))
        .route("/syncthing/folders/{id}/{action}", post(forward))
        .route("/syncthing/settings", get(forward).put(forward))
        // web access (phase 2, W1): state and staging of the `web_access` key, the engine
        // configuration an apply would load, anti-drift now, route diagnostics, and the
        // timed confirmation of the interface's own route (with the Host and the local
        // address: rynasd accepts it only through the proxy on a new name)
        .route("/web-access", get(forward).put(forward))
        .route("/web-access/plan", post(forward))
        .route("/web-access/sync", post(forward))
        .route("/web-access/confirm", post(forward_host))
        .route("/web-access/routes/{id}/test", post(forward))
        // W2: domains, certificate dashboard, providers
        .route("/web-access/domains/{id}/test", post(forward))
        .route("/web-access/domains/{id}/records", post(forward))
        .route("/web-access/certificates", get(forward))
        .route("/web-access/providers", get(forward))
        .route("/web-access/ddns", get(forward))
        .route("/web-access/ddns/check", post(forward))
        // imported certificates (§5.5)
        .route("/web-access/imports", get(forward).post(forward))
        .route("/web-access/imports/inspect", post(forward))
        .route("/web-access/imports/{id}/check", post(forward))
        .route("/web-access/imports/{id}/accept", post(forward))
        .route("/web-access/imports/{id}", delete(forward))
        // Tailscale (remote access): status, install/uninstall, login/logout, options with
        // their timed confirmation; with the local address of the connection (rynasd tells
        // whether the session itself comes over the tailnet)
        // backups to another NAS, a disk or the cloud (D-BACKUP)
        .route("/backup/restic/jobs", get(forward).post(forward))
        .route(
            "/backup/restic/jobs/{name}",
            get(forward).put(forward).delete(forward),
        )
        .route("/backup/restic/test", post(forward))
        .route("/backup/restic/ssh-key", post(forward))
        .route("/backup/restic/jobs/{name}/run", post(forward))
        .route("/backup/restic/jobs/{name}/check", post(forward))
        .route("/backup/restic/jobs/{name}/snapshots", get(forward))
        .route("/backup/restic/jobs/{name}/browse", get(forward))
        .route("/backup/restic/jobs/{name}/restore", post(forward))
        .route("/backup/restic/jobs/{name}/download", get(forward))
        // B1: retention plan, protected / labelled versions, restore-only, runs, change
        // lists, global defaults
        .route("/backup/restic/plan/retention", post(forward))
        .route("/backup/restic/jobs/{name}/snapshots/{id}/tags", post(forward))
        .route("/backup/restic/jobs/{name}/acknowledge", post(forward))
        .route("/backup/restic/jobs/{name}/runs", get(forward))
        .route("/backup/restic/jobs/{name}/diff", get(forward))
        .route("/backup/restic/defaults", get(forward).put(forward))
        // the SMB share "Backup versions" (docs/backup/plan.md "Browsing backups (File and SMB)")
        .route("/backup/restic/versions-share", get(forward).put(forward))
        // B2 (docs/backup/plan.md "B2 API"): apps (candidates, preset test, versions,
        // manifest, restore plan and restore), the configuration of a version restored by
        // setting group, `.rynasbak` export (with secrets: a recent sign-in) and import (the
        // file streamed up, then imported by setting group)
        .route("/backup/apps", get(forward))
        .route("/backup/apps/{stack}/test", post(forward))
        .route("/backup/restic/jobs/{name}/apps", get(forward))
        .route("/backup/restic/jobs/{name}/apps/{stack}/manifest", get(forward))
        .route("/backup/restic/jobs/{name}/apps/{stack}/plan", post(forward))
        .route("/backup/restic/jobs/{name}/apps/{stack}/restore", post(forward))
        .route("/backup/restic/jobs/{name}/config/inspect", post(forward))
        .route("/backup/restic/jobs/{name}/config/restore", post(forward))
        .route("/backup/config/export", post(forward_fresh))
        .route("/backup/config/import", post(forward_upload))
        .route("/backup/config/import/{id}", post(forward).delete(forward))
        // B3 (docs/backup/plan.md "B3 API"): cloud-drive sign-in through the browser, the
        // destination's free space, existing repositories (browse, restore, re-attach)
        .route("/backup/cloud/providers", get(forward))
        .route("/backup/cloud/signin", post(forward))
        .route("/backup/cloud/signin/{id}", get(forward).delete(forward))
        .route("/backup/cloud/signin/{id}/redirect", post(forward))
        .route("/backup/cloud/signin/{id}/answer", post(forward))
        .route("/backup/restic/jobs/{name}/space", get(forward).post(forward))
        .route("/backup/restic/jobs/{name}/confirm", post(forward))
        .route("/backup/restic/repositories", get(forward).post(forward))
        .route("/backup/restic/repositories/discover", get(forward))
        .route("/backup/restic/repositories/{id}", delete(forward))
        .route("/backup/restic/repositories/{id}/scan", post(forward))
        .route("/backup/restic/repositories/{id}/scan/{task}", get(forward))
        .route("/backup/restic/repositories/{id}/snapshots", get(forward))
        .route("/backup/restic/repositories/{id}/browse", get(forward))
        .route("/backup/restic/repositories/{id}/download", get(forward))
        .route("/backup/restic/repositories/{id}/restore", post(forward))
        .route("/backup/restic/repositories/{id}/adopt/plan", post(forward))
        .route("/backup/restic/repositories/{id}/adopt", post(forward))
        // B6 part 1 (docs/backup/plan.md "B6 (part 1) API"): a job's recovery kit, its
        // repository's keys; what shows a password needs a recent sign-in
        .route("/backup/restic/jobs/{name}/recovery-kit", post(forward_fresh))
        .route("/backup/restic/jobs/{name}/keys", get(forward).post(forward_fresh))
        .route("/backup/restic/jobs/{name}/keys/rotate", post(forward_fresh))
        .route("/backup/restic/jobs/{name}/keys/{id}", delete(forward))
        // B6 part 2 (docs/backup/plan.md "B6 (part 2) API"): streamed zips of a version's
        // files and folders, search by name across versions, the restore folder picker
        .route("/backup/restic/jobs/{name}/zip", get(forward))
        .route("/backup/restic/jobs/{name}/find", get(forward))
        .route("/backup/restic/repositories/{id}/zip", get(forward))
        .route("/backup/restic/repositories/{id}/find", get(forward))
        .route("/backup/restic/find/cancel", post(forward))
        .route("/backup/restic/folders", get(forward))
        // B6 (part 3): the restore test now
        .route("/backup/restic/jobs/{name}/restore-test", post(forward))
        // issue #114: the drives a job can bind, the folders on one
        .route("/backup/restic/removable", get(forward))
        .route("/backup/restic/removable/{volume}/folders", get(forward))
        // PC backup, file method (D-PCBACKUP): groups, PCs, pairing codes, versions,
        // browse, streamed downloads and zips, recovery kits, restore codes; the agents'
        // own routes are in crate::pc_agent
        .route("/pcbackup", get(forward))
        .route("/pcbackup/settings", put(forward))
        .route("/pcbackup/pairings", post(forward))
        .route("/pcbackup/pairings/{id}", delete(forward))
        .route("/pcbackup/groups/{group}", put(forward).delete(forward))
        .route("/pcbackup/groups/{group}/maintenance", post(forward))
        .route("/pcbackup/groups/{group}/recovery-kit", post(forward_fresh))
        .route(
            "/pcbackup/devices/{device}",
            get(forward).put(forward).delete(forward),
        )
        .route("/pcbackup/devices/{device}/backup-now", post(forward))
        .route("/pcbackup/devices/{device}/cancel", post(forward))
        .route("/pcbackup/devices/{device}/versions", get(forward))
        .route("/pcbackup/devices/{device}/browse", get(forward))
        .route("/pcbackup/devices/{device}/download", get(forward))
        .route("/pcbackup/devices/{device}/zip", get(forward))
        .route("/pcbackup/devices/{device}/restore-code", post(forward))
        // the PCs a restore may read, and the restores waiting for an approval (web
        // interface or a paired phone's device token)
        .route("/pcbackup/devices", get(forward))
        .route("/pcbackup/restore-requests", get(forward))
        .route("/pcbackup/restore-requests/{id}/approve", post(forward))
        .route("/pcbackup/restore-requests/{id}/deny", post(forward))
        // Wake-on-LAN, administrators' part (devices, discovery, enable on a PC); the part
        // every user may use on the devices that list them is in `wol_user_routes`
        .route("/wol/devices", post(forward))
        .route("/wol/devices/{id}", put(forward).delete(forward))
        .route("/wol/devices/{id}/enable", post(forward))
        .route("/wol/discover", get(forward))
        .route("/tailscale", get(forward_client))
        .route("/tailscale/install", post(forward_client))
        .route("/tailscale/uninstall", post(forward_client))
        .route("/tailscale/login", post(forward_client))
        .route("/tailscale/logout", post(forward_client))
        .route("/tailscale/options", put(forward_client))
        .route("/tailscale/options/confirm", post(forward_client))
        // network (P4): with the local address of the session's connection
        .route("/network/interfaces", get(forward_net))
        .route("/network/interfaces/{name}", put(forward_net).delete(forward_net))
        .route("/network/state", get(forward_net))
        .route("/network/discard", post(forward_net))
        .route("/network/apply", post(forward_net))
        .route("/network/confirm", post(forward_net))
        .route("/network/rollback", post(forward_net))
        .route("/network/rescue", get(forward_net).put(forward_net))
        .route("/network/adopt", post(forward_net))
        .route("/network/revisions", get(forward_net))
        .route("/network/revisions/{n}/restore", post(forward_net))
        .route("/network/diagnostics/{tool}", post(forward_net))
}

/// Headers of rynasd's answer that reach the client.
fn passed_headers() -> [HeaderName; 9] {
    debug_assert!(TASK_LOG_NEXT_OFFSET.eq_ignore_ascii_case("x-rynas-next-offset"));
    debug_assert!(TASK_LOG_COMPLETE.eq_ignore_ascii_case("x-rynas-log-complete"));
    [
        header::CONTENT_TYPE,
        // downloads (the LUKS header backup)
        header::CONTENT_DISPOSITION,
        header::RETRY_AFTER,
        header::LOCATION,
        // conditional reads (`/config/pending`)
        header::ETAG,
        // rynasd's own policy wins over the app-wide defaults (those layers are
        // `if_not_present`): the sandboxing CSP and cache lifetime of app icons and
        // screenshots (docs/phase2/docker-apps.md §5.2)
        header::CONTENT_SECURITY_POLICY,
        header::CACHE_CONTROL,
        HeaderName::from_static("x-rynas-next-offset"),
        HeaderName::from_static("x-rynas-log-complete"),
    ]
}

/// The signed-in user's own preferences of the interface (the sidebar layout): every user,
/// whatever the role, for themselves (rynasd keys them by the forwarded user).
pub fn own_routes() -> Router<AppState> {
    Router::new()
        .route("/prefs/sidebar", get(forward_own).put(forward_own).delete(forward_own))
        .route("/prefs/news", get(forward_own).put(forward_own))
}

/// Wake-on-LAN for every signed-in user: the overview, wake and sleep. rynasd shows a user
/// who is not an administrator only the devices that list them, and refuses the others.
pub fn wol_user_routes() -> Router<AppState> {
    Router::new()
        .route("/wol", get(forward))
        .route("/wol/devices/{id}/wake", post(forward))
        .route("/wol/devices/{id}/sleep", post(forward))
}

/// The user's own preferences: forwarded with the session's realm too, so rynasd can key
/// them by realm and name (only rynas-web names the identity, never the client).
async fn forward_own(
    State(st): State<AppState>,
    Extension(CurrentSession(session)): Extension<CurrentSession>,
    req: Request,
) -> Response {
    let extra = vec![(REALM_HEADER, session.user.realm.clone())];
    forward_with(st, session, req, extra).await
}

async fn forward(
    State(st): State<AppState>,
    Extension(CurrentSession(session)): Extension<CurrentSession>,
    req: Request,
) -> Response {
    forward_with(st, session, req, Vec::new()).await
}

/// A route that shows a secret again: rynasd also learns whether the session signed in within
/// the re-authentication window ([`AUTH_FRESH_HEADER`]).
async fn forward_fresh(
    State(st): State<AppState>,
    Extension(CurrentSession(session)): Extension<CurrentSession>,
    req: Request,
) -> Response {
    let now = st.auth.pairings().now_ms();
    let fresh = now.saturating_sub(session.auth_ms) <= rynas_api_types::devices::REAUTH_WINDOW_S * 1000;
    let extra = if fresh { vec![(AUTH_FRESH_HEADER, "1".to_string())] } else { Vec::new() };
    forward_with(st, session, req, extra).await
}

/// A user's password changed through rynas: their other web sessions end, as rynasd forgets
/// their remembered browsers (someone who had the old password is signed out; paired devices
/// stay, they are revoked on their own).
async fn forward_password(
    State(st): State<AppState>,
    Extension(CurrentSession(session)): Extension<CurrentSession>,
    Path(name): Path<String>,
    req: Request,
) -> Response {
    let (auth, own) = (st.auth.clone(), session.id);
    let resp = forward_with(st, session, req, Vec::new()).await;
    if resp.status().is_success() {
        auth.sessions().remove_user_except(&name, PAM_REALM, Some(&own));
    }
    resp
}

/// A `.rynasbak` upload (B2, `POST /backup/config/import`): the body streams on to rynasd
/// as it arrives, up to [`CONFIG_UPLOAD_MAX`](rynas_api_types::backup::CONFIG_UPLOAD_MAX)
/// instead of the 1 MiB of the other routes; a longer body ends the stream with an error.
/// The call has an upload's deadline
/// ([`CONFIG_UPLOAD_DEADLINE`](crate::rynasd_client::CONFIG_UPLOAD_DEADLINE)), not the
/// backup reads' one.
async fn forward_upload(
    State(st): State<AppState>,
    Extension(CurrentSession(session)): Extension<CurrentSession>,
    req: Request,
) -> Response {
    use http_body_util::{BodyExt, Limited};
    const MAX: u64 = rynas_api_types::backup::CONFIG_UPLOAD_MAX;
    let (parts, body) = req.into_parts();
    let declared = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > MAX) {
        return Error::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            error_codes::PAYLOAD_TOO_LARGE,
            format!("request body over {MAX} bytes"),
        )
        .into_response();
    }
    let target = format!("/v1{}", parts.uri.path());
    let headers: Vec<_> = [header::CONTENT_TYPE, header::CONTENT_LENGTH]
        .into_iter()
        .filter_map(|n| parts.headers.get(&n).cloned().map(|v| (n, v)))
        .collect();
    let body = Body::new(Limited::new(body, MAX as usize).map_err(axum::Error::new));
    let resp = match st
        .rynasd
        .send_stream(parts.method, &target, &session.user.username, &headers, body)
        .await
    {
        Ok(r) => r,
        Err(e) => return Error::from(e).into_response(),
    };
    let (rparts, incoming) = resp.into_parts();
    let mut out = Response::new(Body::new(incoming));
    *out.status_mut() = rparts.status;
    for name in passed_headers() {
        if let Some(v) = rparts.headers.get(&name) {
            out.headers_mut().insert(name, v.clone());
        }
    }
    out
}

/// A certificate change: forwarded, then the published pair is loaded at once instead of at
/// the next file check.
async fn forward_tls(
    State(st): State<AppState>,
    Extension(CurrentSession(session)): Extension<CurrentSession>,
    req: Request,
) -> Response {
    let tls = st.tls.clone();
    let r = forward_with(st, session, req, Vec::new()).await;
    if r.status().is_success()
        && let Some(t) = tls
    {
        match tokio::task::spawn_blocking(move || t.reload_now()).await {
            Ok(Ok(_)) => tracing::info!("https: certificate reloaded after a change"),
            Ok(Err(e)) => tracing::warn!("https: certificate not reloaded: {e}"),
            Err(e) => tracing::warn!("https: {e}"),
        }
    }
    r
}

/// The network endpoints also get the local address of the connection: rynasd derives the
/// management interface from it and checks where a confirmation arrived.
async fn forward_net(
    State(st): State<AppState>,
    Extension(CurrentSession(session)): Extension<CurrentSession>,
    local: Option<Extension<LocalAddr>>,
    req: Request,
) -> Response {
    let extra = local
        .map(|Extension(LocalAddr(a))| vec![(LOCAL_ADDR_HEADER, a.to_string())])
        .unwrap_or_default();
    forward_with(st, session, req, extra).await
}

/// The Tailscale endpoints: the local address of the connection and the client's address
/// (behind rynas-caddy the local address is loopback, the client the forwarded one), so
/// rynasd knows whether the session came over the tailnet.
async fn forward_client(
    State(st): State<AppState>,
    Extension(CurrentSession(session)): Extension<CurrentSession>,
    local: Option<Extension<LocalAddr>>,
    client: Option<Extension<Client>>,
    req: Request,
) -> Response {
    let mut extra = local
        .map(|Extension(LocalAddr(a))| vec![(LOCAL_ADDR_HEADER, a.to_string())])
        .unwrap_or_default();
    if let Some(Extension(c)) = client {
        extra.push((CLIENT_ADDR_HEADER, c.ip.to_string()));
    }
    forward_with(st, session, req, extra).await
}

/// The web access confirmation: the local address of the connection (rynas-web's loopback
/// port when the request came through the proxy) and the `Host` the browser asked for.
async fn forward_host(
    State(st): State<AppState>,
    Extension(CurrentSession(session)): Extension<CurrentSession>,
    local: Option<Extension<LocalAddr>>,
    req: Request,
) -> Response {
    let mut extra = local
        .map(|Extension(LocalAddr(a))| vec![(LOCAL_ADDR_HEADER, a.to_string())])
        .unwrap_or_default();
    if let Some(h) = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()) {
        extra.push((HOST_HEADER, h.to_string()));
    }
    forward_with(st, session, req, extra).await
}

async fn forward_with(
    st: AppState,
    session: SessionData,
    req: Request,
    mut extra: Vec<(&'static str, String)>,
) -> Response {
    let (parts, body) = req.into_parts();
    // conditional reads: rynasd answers 304 when the entity tag still matches
    if let Some(v) = parts
        .headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
    {
        extra.push(("if-none-match", v.to_string()));
    }
    // inside the /api/v1 nest the path is relative: /config/pending -> /v1/config/pending
    let target = match parts.uri.query() {
        Some(q) => format!("/v1{}?{q}", parts.uri.path()),
        None => format!("/v1{}", parts.uri.path()),
    };
    let body = match to_bytes(body, MAX_BODY).await {
        Ok(b) => b,
        Err(_) => {
            return Error::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                error_codes::PAYLOAD_TOO_LARGE,
                format!("request body over {MAX_BODY} bytes"),
            )
            .into_response();
        }
    };
    let content_type = parts.headers.get(header::CONTENT_TYPE).cloned();
    let resp = match st
        .rynasd
        .send_with_headers(
            parts.method,
            &target,
            Some(&session.user.username),
            content_type,
            body,
            &extra,
        )
        .await
    {
        Ok(r) => r,
        Err(e) => return Error::from(e).into_response(),
    };
    let (rparts, incoming) = resp.into_parts();
    let is_sse = rparts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/event-stream"));
    let body = if is_sse {
        let auth = st.auth.clone();
        let id = session.id;
        let data = incoming
            .into_data_stream()
            .take_while(move |_| std::future::ready(auth.sessions().is_valid(&id)));
        // counted like /events (crate::streams); over the global cap the upstream is dropped
        let proxied = parts.extensions.get::<Client>().is_some_and(|c| c.proxied);
        match st.streams.limit(id, proxied, data) {
            Ok(limited) => Body::from_stream(limited),
            Err(full) => return full.into_response(),
        }
    } else {
        Body::new(incoming)
    };
    let mut out = Response::new(body);
    *out.status_mut() = rparts.status;
    for name in passed_headers() {
        if let Some(v) = rparts.headers.get(&name) {
            out.headers_mut().insert(name, v.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rynasd_csp_and_cache_control_reach_the_client() {
        let h = passed_headers();
        assert!(h.contains(&header::CONTENT_SECURITY_POLICY));
        assert!(h.contains(&header::CACHE_CONTROL));
    }
}
