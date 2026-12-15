//! rynas-surveillance: the optional Surveillance plugin of rynas (`docs/surveillance/`).
//!
//! `rynas-surveillanced` is socket-activated on `/run/rynas/plugins/surveillance.sock`, runs as
//! the system user `rynas-surveillance` and keeps its index in
//! `/var/lib/rynas-surveillance/surv.db`. With no camera enabled it leaves after two idle
//! minutes (installed and unused, it takes no memory); with one it stays resident (D-SV-PKG).
//! rynas-web forwards `/api/v1/plugins/surveillance/…` to it with the session user
//! (`rynas_web::plugins`), WebSocket upgrades included.
//!
//! V0 (`docs/surveillance/02-roadmap.md`): the package, the index schema, the status route and
//! a WebSocket echo for the proxy's pass-through.
//!
//! V1 (cameras; owners per file in `docs/surveillance/v1-work-packages.md`): [`camera`]
//! (registry, store, rights, event-source supervisor), [`drivers`] (the probe and event-source
//! traits, the shared HTTP client, ONVIF, ISAPI, Foscam), [`discovery`] (WS-Discovery),
//! [`probe`] (capabilities across drivers), [`health`] (the health indicator), [`secrets`]
//! (credentials from rynasd, RAM only), [`access`] (rynasd's access list), [`api`] (the V1
//! routes).
//!
//! V2 (event recording; owners per file in `docs/surveillance/v2-work-packages.md`):
//! [`media`] (frames and their parameters), [`ingest`] (RTSP sessions, the stream hub and its
//! RAM prebuffer), [`record`] (state machine, writer and index threads, recovery, retention,
//! disk-full guard), [`storage`] (the recordings folder rynasd gives), [`pipeline`] (which
//! camera runs which stream and recorder), `api::recordings` (clips, download, manual
//! recording, storage).

pub mod access;
pub mod activation;
pub mod api;
pub mod camera;
pub mod db;
pub mod discovery;
pub mod drivers;
pub mod health;
pub mod ingest;
pub mod media;
pub mod pipeline;
pub mod probe;
pub mod record;
pub mod secrets;
pub mod server;
pub mod storage;
