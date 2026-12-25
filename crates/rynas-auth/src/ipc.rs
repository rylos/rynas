//! Internal HTTP/1.1 protocol between `rynas-web` and `rynasd` over a Unix socket.
//!
//! Not a public API: `rynasd` trusts its peer (checked with `SO_PEERCRED`), the session and
//! CSRF checks happen in `rynas-web`. Errors use [`rynas_api_types::ApiError`] bodies with the
//! codes of [`rynas_api_types::error_codes`] plus "bad_request" and "internal".
//!
//! | Method | Path | Body | Answer |
//! |---|---|---|---|
//! | GET  | `/v1/health` | | `{"version": ..}` |
//! | POST | `/v1/authenticate` | [`AuthenticateRequest`] | [`crate::Identity`] or 401 |
//! | GET  | `/v1/users/{user}/groups` | | `Vec<String>` or 404 |
//! | GET  | `/v1/accounts/{user}/state` | | [`AccountState`] |
//! | GET  | `/v1/totp/{user}` | | [`crate::TotpStatus`] |
//! | POST | `/v1/totp/{user}/enroll` | [`EnrollRequest`] | `TotpEnrollment` |
//! | POST | `/v1/totp/{user}/confirm` | `TotpCode` | `TotpConfirmed` |
//! | POST | `/v1/totp/{user}/disable` | `TotpCode` | 204 |
//! | POST | `/v1/totp/{user}/verify` | `TotpCode` | 204 |
//! | POST | `/v1/totp/{user}/trust` | [`TrustRequest`] | `Option<crate::trusted::TrustGranted>` |
//! | POST | `/v1/totp/{user}/trusted/check` | [`TrustCheck`] | [`TrustChecked`] |
//! | GET  | `/v1/totp/{user}/trusted?days=N` | | `Vec<crate::trusted::TrustedRecord>` |
//! | POST | `/v1/totp/{user}/trusted/revoke` | [`TrustRevoke`] | `rynas_api_types::TrustRevoked` |
//! | GET  | `/v1/auth/trust-settings` | | `rynas_api_types::TrustSettings` (also public, `PUT` too) |
//!
//! Configuration and tasks: the same paths as the public API (`/api/v1/...` becomes
//! `/v1/...`, see `docs/phase1/plan.md`), proxied by `rynas-web` with the session user in
//! the [`USER_HEADER`] header: `config/pending`, `config/apply`, `config/discard`,
//! `config/revisions[/{n}[/restore]]`, `config/drift[/{key}/import|overwrite]`,
//! `system/hostname`, `tasks[/stream|/{id}[/log|/cancel]]`.
//! | GET  | `/v1/storage/disks` | | `Vec<storage::DiskSummary>` |
//! | GET  | `/v1/storage/disks/{name}` | | `storage::DiskDetail` or 404 |
//! | GET  | `/v1/storage/arrays` | | `Vec<storage::MdArray>` |
//! | GET  | `/v1/storage/filesystems` | | `Vec<storage::BtrfsFilesystem>` |
//! | GET  | `/v1/storage/tree` | | `storage::StorageTree` |
//! | POST | `/v1/storage/plan/{volume,grow,replace,scrub}` | `storage::*PlanRequest` | `storage::StoragePlan` |
//!
//! Storage types live in `rynas_api_types::storage`; the plans have no side effects.

use serde::{Deserialize, Serialize};

pub const DEFAULT_SOCKET: &str = "/run/rynas/rynasd.sock";

/// Header with the name of the logged-in user on proxied configuration and task requests.
pub const USER_HEADER: &str = "x-rynas-user";

/// Header with the realm of the logged-in user (`pam`, `rynas`…), added by `rynas-web` next to
/// [`USER_HEADER`] on the user's own preferences (`/v1/prefs/…`): two realms may have a user
/// of the same name, and domain names (`DOMAIN\user`, `user@realm`) are not system names.
pub const REALM_HEADER: &str = "x-rynas-realm";

/// Header with the local address (`ip:port`) the session's TCP connection arrived on, added
/// by `rynas-web` to the network endpoints: rynasd derives the management interface from it
/// and checks that a network confirmation came over the new path.
pub const LOCAL_ADDR_HEADER: &str = "x-rynas-local-addr";

/// Header with the address of the session's client, added by `rynas-web` to the Tailscale
/// endpoints: the TCP peer, or the address the local reverse proxy (rynas-caddy) forwarded
/// in `X-Forwarded-For` (honoured only from a loopback peer). rynasd tells from it whether
/// the request came over the tailnet when it arrived through the proxy.
pub const CLIENT_ADDR_HEADER: &str = "x-rynas-client-addr";

/// Header with the `Host` the browser asked for, added by `rynas-web` to the web access
/// confirmation: rynasd checks that it arrived through the proxy on one of the new names.
pub const HOST_HEADER: &str = "x-rynas-host";

/// Header `1` added by `rynas-web` when the session signed in (or re-authenticated with
/// `POST /api/v1/auth/reauth`) within the re-authentication window, on the routes that show a
/// secret again (a kept recovery key). Never taken from a client: rynas-web builds the
/// request to rynasd itself.
pub const AUTH_FRESH_HEADER: &str = "x-rynas-auth-fresh";

/// Header `1` added by `rynas-web` to the PC agents' routes when the client's connection
/// is TLS (rynas-web's own HTTPS listener); absent over plain HTTP, also behind the local
/// reverse proxy. Never taken from a client.
pub const CLIENT_TLS_HEADER: &str = "x-rynas-client-tls";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthenticateRequest {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollRequest {
    /// Account label in the otpauth URI, e.g. "alice@nas".
    pub account: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Health {
    pub version: String,
}

/// What a signed-in account is now (`/v1/accounts/{user}/state`): rynas-web ends the web
/// sessions of an account that is gone, disabled or no longer an administrator. Only definite
/// answers: a check that failed leaves both fields out, and the sessions stay.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountState {
    /// The account is gone, locked or expired.
    #[serde(default)]
    pub closed: bool,
    /// The groups of an account in order, `None` when they could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub groups: Option<Vec<String>>,
}

/// Remember a browser of the user (`/v1/totp/{user}/trust`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrustRequest {
    pub client: crate::trusted::TrustClient,
    pub days: u32,
    /// The browser's previous token, dropped when it is one of this user's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace: Option<String>,
}

/// Whether a token is a remembered browser of the user (`/v1/totp/{user}/trusted/check`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrustCheck {
    pub token: String,
    pub client: crate::trusted::TrustClient,
    pub days: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrustChecked {
    /// The browser's id when the token is good.
    pub id: Option<String>,
}

/// Forget one remembered browser (`Some(id)`) or all (`/v1/totp/{user}/trusted/revoke`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TrustRevoke {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}
