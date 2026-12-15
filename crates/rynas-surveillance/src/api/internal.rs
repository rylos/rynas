//! rynasd's routes on the plugin socket (root only, the layer in `super::routes`): access list
//! sync, credentials delivery, probe with credentials (test before save).
//!
//! **Owner: work package E.**
//!
//! - `internal/sync` → [`crate::access::AccessList::reload_default`], 202 (500 when the file
//!   cannot be read: the old list stays).
//! - `internal/secrets` → [`crate::secrets::SecretStore::apply`] with the registry as `known`,
//!   then the changed cameras' sources restarted (enabled, with credentials) or stopped
//!   (`crate::camera::supervisor`); answers the `SecretsAck`. A deleted camera's id is never
//!   reused (index migration 3), so rynasd's entry for it is answered unknown and pruned. A
//!   camera whose address changed (`creds_revoked`, the time) keeps from a full delivery only
//!   credentials sealed after the change (`CameraSecret::updated_ms`); a partial delivery (new
//!   credentials) or a newer entry clears the mark.
//! - `internal/probe` → [`crate::probe::probe`] with the body's credentials, dropped (wiped)
//!   after the call; an answer that would carry the password has it replaced (`scrub`).
//!
//! A body that does not read answers a fixed message: serde's own could quote a value.

use std::collections::HashMap;

use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use rynas_api_types::error_codes;
use rynas_api_types::surveillance::ProbeResult;
use rynas_api_types::surveillance::internal::{INTERNAL_PROBE, INTERNAL_SECRETS, INTERNAL_SYNC, ProbeRequest, SecretsAck, SecretsDelivery};
use zeroize::{Zeroize, Zeroizing};

use crate::camera::store;
use crate::drivers::{CameraTarget, Credentials};
use crate::server::{Ctx, Fail, with_db};

/// A uid besides root allowed on the internal routes: only the ui-audit bench sets it
/// (`--trust-uid`, its rynasd runs `--dry-system` as the same user, not root); the package's
/// unit passes no such flag.
static TRUSTED: std::sync::OnceLock<u32> = std::sync::OnceLock::new();

/// Lets `uid` call the internal routes too (the bench only, see [`TRUSTED`]).
pub fn trust_uid(uid: u32) {
    let _ = TRUSTED.set(uid);
    tracing::warn!("internal routes also open to uid {uid} (test bench)");
}

/// Whether a peer may call the internal routes: root, or the bench's trusted uid.
pub(crate) fn trusted(uid: u32) -> bool {
    uid == 0 || TRUSTED.get() == Some(&uid)
}

fn unreadable(what: &str) -> Fail {
    Fail(StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, format!("the {what} could not be read"))
}

async fn sync(State(ctx): State<Ctx>) -> Result<StatusCode, Fail> {
    // V2: the storage file too. A folder added or moved is recovered, then every recorder
    // restarts (a camera may record into it now); a change of margins or caps only runs the
    // cleanup.
    let pipeline = ctx.pipeline.clone();
    let moved = tokio::task::spawn_blocking(move || {
        let before: Vec<(u64, std::path::PathBuf)> = pipeline.storage.folders().into_iter().map(|f| (f.id, f.path)).collect();
        match pipeline.storage.reload() {
            Ok(true) => {
                let after: Vec<(u64, std::path::PathBuf)> = pipeline.storage.folders().into_iter().map(|f| (f.id, f.path)).collect();
                if after == before {
                    pipeline.recorder.cleanup();
                    return false;
                }
                if let Err(e) = pipeline.recorder.recover_new(&before) {
                    tracing::error!("recordings recovery: {e}");
                }
                true
            }
            Ok(false) => false,
            Err(e) => {
                tracing::warn!("recordings folder: {e}");
                false
            }
        }
    })
    .await
    .unwrap_or(false);
    if moved {
        let names: Vec<String> = ctx.pipeline.storage.folders().iter().map(|f| format!("{} {}", f.id, f.path.display())).collect();
        tracing::info!("recordings folders: {}", if names.is_empty() { "none".to_string() } else { names.join(", ") });
        for e in ctx.registry.list().into_iter().filter(|e| e.camera.enabled) {
            ctx.supervisor.start(e.camera.id);
        }
    }
    crate::camera::refresh_removed(&ctx).await;
    let access = ctx.access.clone();
    match tokio::task::spawn_blocking(move || access.reload_default()).await {
        Ok(Ok(_)) => Ok(StatusCode::ACCEPTED),
        _ => Err(Fail(StatusCode::INTERNAL_SERVER_ERROR, error_codes::INTERNAL, "the access list could not be read".into())),
    }
}

pub(crate) async fn secrets(State(ctx): State<Ctx>, body: Result<Json<SecretsDelivery>, JsonRejection>) -> Result<Json<SecretsAck>, Fail> {
    let Json(mut d) = body.map_err(|_| unreadable("credentials delivery"))?;
    let (full, n) = (d.full, d.secrets.len());
    // cameras whose address changed (`PUT cameras/{id}`), with when: a full delivery's entry
    // sealed before then was given for the old address and is not kept (nor reported unknown:
    // rynasd keeps it until the user sets new credentials); one sealed after (set again while
    // the plugin was not running) is kept, as is a partial delivery (a user's new credentials or
    // their removal); both clear the mark. An entry without a time (`updated_ms` 0) is old.
    let revoked: HashMap<u64, u64> = with_db(&ctx, store::creds_revoked).await?.into_iter().collect();
    let mut stale = Vec::new();
    let mut fresh: Vec<u64> = Vec::new();
    if full {
        d.secrets.retain_mut(|s| match revoked.get(&s.camera_id) {
            Some(at) if s.updated_ms <= *at => {
                s.password.zeroize();
                stale.push(s.camera_id);
                false
            }
            Some(_) => {
                fresh.push(s.camera_id);
                true
            }
            None => true,
        });
    } else {
        fresh = d.secrets.iter().map(|s| s.camera_id).chain(d.removed.iter().copied()).filter(|id| revoked.contains_key(id)).collect();
    }
    if !fresh.is_empty() {
        let clear = fresh.clone();
        with_db(&ctx, move |c| clear.iter().try_for_each(|id| store::set_creds_revoked(c, *id, 0))).await?;
    }
    let named = stale;
    let registry = ctx.registry.clone();
    let (ack, changed) = ctx.secrets.apply(d, &|id| registry.contains(id));
    for id in &changed {
        match ctx.registry.get(*id) {
            Some(e) if e.camera.enabled && ctx.secrets.has(*id) => ctx.supervisor.start(*id),
            _ => ctx.supervisor.stop(*id),
        }
    }
    tracing::info!(
        "credentials {}: {n} cameras, changed {:?}, unknown {:?}{}",
        if full { "delivered" } else { "changed" },
        changed,
        ack.unknown,
        if full && !named.is_empty() { format!(", set for an older address (not kept) {named:?}") } else { String::new() }
    );
    Ok(Json(ack))
}

/// `result` without `creds`' password (a driver that put it in an error message): the JSON
/// form of the password replaced by `***`. Passwords under 4 characters are left alone
/// (replacing them would mangle the answer, and they say little). A last guard as Frigate's
/// `clean_camera_user_pass` (frigate/util/builtin.py) masks URL userinfo and credential query
/// parameters in its log lines; the drivers redact URLs themselves (`drivers::http::redact_url`).
fn scrub(result: ProbeResult, creds: Option<&Credentials>) -> ProbeResult {
    let Some(c) = creds.filter(|c| c.password.len() >= 4) else { return result };
    let Ok(esc) = serde_json::to_string(c.password.as_str()).map(Zeroizing::new) else { return result };
    let needle = &esc[1..esc.len() - 1];
    let Ok(text) = serde_json::to_string(&result).map(Zeroizing::new) else { return result };
    if !text.contains(needle) {
        return result;
    }
    tracing::warn!("probe: a driver put the camera's password in its answer: replaced");
    serde_json::from_str(&text.replace(needle, "***")).unwrap_or_default()
}

async fn probe(State(ctx): State<Ctx>, body: Result<Json<ProbeRequest>, JsonRejection>) -> Result<Json<ProbeResult>, Fail> {
    let Json(r) = body.map_err(|_| unreadable("probe request"))?;
    let ProbeRequest { address, control, credentials, camera_id } = r;
    let credentials = credentials.map(|c| Credentials { username: c.username, password: Zeroizing::new(c.password) });
    // a saved camera's own settings (its pre-roll against the GOP), else the global ones
    let settings = camera_id.and_then(|id| ctx.registry.get(id)).map_or_else(|| ctx.registry.defaults(), |e| e.camera.effective);
    let target = CameraTarget { camera_id, address, credentials, clock_offset_ms: 0, tls_pin: None };
    let result = scrub(crate::probe::probe(&ctx.http, &target, control, &settings).await, target.credentials.as_ref());
    // the add wizard's test: kept for the camera it saves next (probe::RecentProbes)
    if camera_id.is_none() {
        ctx.recent_probes.keep(&target.address, &result, crate::drivers::now_ms());
    }
    Ok(Json(result))
}

pub(crate) fn routes() -> Router<Ctx> {
    Router::new().route(INTERNAL_SYNC, post(sync)).route(INTERNAL_SECRETS, post(secrets)).route(INTERNAL_PROBE, post(probe))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::extract::connect_info::Connected;
    use axum::serve::IncomingStream;
    use http_body_util::BodyExt;
    use rynas_api_types::surveillance::internal::{AccessFile, AccessUser};
    use rynas_api_types::surveillance::{Camera, CameraError, CameraErrorCode};
    use tokio::net::{UnixListener, UnixStream};

    use super::*;
    use crate::server::{Peer, USER_HEADER};

    const PW: &str = "Plugin-Test-Pass-5519";

    /// The plugin socket with every peer taken as root (rynasd).
    struct RootListener(UnixListener);

    impl axum::serve::Listener for RootListener {
        type Io = UnixStream;
        type Addr = Peer;

        async fn accept(&mut self) -> (Self::Io, Self::Addr) {
            loop {
                if let Ok((s, _)) = self.0.accept().await {
                    return (s, Peer { uid: 0 });
                }
            }
        }

        fn local_addr(&self) -> std::io::Result<Self::Addr> {
            Ok(Peer { uid: 0 })
        }
    }

    impl Connected<IncomingStream<'_, RootListener>> for Peer {
        fn connect_info(stream: IncomingStream<'_, RootListener>) -> Self {
            *stream.remote_addr()
        }
    }

    /// Everything the daemon logs while the test runs.
    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Logs {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
        type Writer = Logs;
        fn make_writer(&'a self) -> Logs {
            self.clone()
        }
    }

    async fn call(sock: &std::path::Path, method: &str, path: &str, user: Option<&str>, body: &str) -> (StatusCode, String) {
        let s = UnixStream::connect(sock).await.unwrap();
        let (mut tx, conn) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(s)).await.unwrap();
        tokio::spawn(conn);
        let mut req = axum::http::Request::builder().method(method).uri(path).header("host", "surveillance").header("content-type", "application/json");
        if let Some(u) = user {
            req = req.header(USER_HEADER, u);
        }
        let r = tx.send_request(req.body(http_body_util::Full::new(axum::body::Bytes::from(body.to_string()))).unwrap()).await.unwrap();
        let status = r.status();
        let body = r.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    #[test]
    fn scrub_takes_the_password_out_of_an_answer() {
        let creds = Credentials { username: "admin".into(), password: Zeroizing::new(PW.into()) };
        let leaky = ProbeResult { reachable: true, error: Some(CameraError { code: CameraErrorCode::BadCredentials, message: format!("GET /cgi?pwd={PW} refused"), at_ms: 1 }), ..Default::default() };
        let clean = scrub(leaky, Some(&creds));
        let text = serde_json::to_string(&clean).unwrap();
        assert!(!text.contains(PW) && text.contains("pwd=***") && clean.reachable, "{text}");
        // nothing to do: the same answer back
        let fine = ProbeResult { reachable: true, ..Default::default() };
        assert_eq!(scrub(fine.clone(), Some(&creds)), fine);
        assert_eq!(scrub(fine.clone(), None), fine);
    }

    /// rynasd's routes on the socket: delivery, probe, sync; then the password is nowhere in
    /// the index, the logs or the answers.
    #[tokio::test]
    async fn credentials_stay_in_ram_and_out_of_the_index_logs_and_answers() {
        let logs = Logs::default();
        let sub = tracing_subscriber::fmt().with_writer(logs.clone()).with_max_level(tracing::Level::TRACE).with_ansi(false).finish();
        // other tests call the delivery handler on their own threads without a subscriber: a
        // plain set_default lets them cache "never" for its log line (crate::testlog)
        let _log = crate::testlog::set_default(sub);

        let d = tempfile::tempdir().unwrap();
        let conn = crate::db::open(&d.path().join(crate::db::FILE)).unwrap();
        let ctx = Ctx::new(conn, "9.9.9").unwrap();
        ctx.registry.put(crate::camera::Entry { camera: Camera { id: 1, name: "Door".into(), enabled: true, ..Default::default() }, ..Default::default() });
        let access = d.path().join("access.json");
        ctx.access.set_path(access.clone());
        let sock = d.path().join("surveillance.sock");
        let listener = RootListener(UnixListener::bind(&sock).unwrap());
        let app = crate::server::router(ctx.clone()).into_make_service_with_connect_info::<Peer>();
        tokio::spawn(async move { axum::serve(listener, app).await });

        let base = "/v1/plugins/surveillance";
        let mut answers = Vec::new();
        let delivery = format!(r#"{{"full":true,"secrets":[{{"camera_id":1,"username":"admin","password":"{PW}"}},{{"camera_id":5,"username":"x","password":"{PW}"}}]}}"#);
        let (s, b) = call(&sock, "POST", &format!("{base}/internal/secrets"), None, &delivery).await;
        assert_eq!(s, StatusCode::OK, "{b}");
        assert_eq!(serde_json::from_str::<SecretsAck>(&b).unwrap().unknown, vec![5], "camera 5 does not exist");
        assert_eq!(&*ctx.secrets.get(1).unwrap().password, PW);
        assert!(!ctx.secrets.has(5));
        answers.push(b);

        // a body that does not read: a fixed message, not serde's (which could quote values)
        let bad = format!(r#"{{"full":true,"secrets":[{{"camera_id":"x","username":"u","password":"{PW}"}}]}}"#);
        let (s, b) = call(&sock, "POST", &format!("{base}/internal/secrets"), None, &bad).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
        assert!(ctx.secrets.has(1), "a refused delivery changes nothing");
        answers.push(b);

        // test before save: the credentials in the body, used once
        let probe = format!(r#"{{"address":{{"host":"192.0.2.10"}},"credentials":{{"camera_id":0,"username":"admin","password":"{PW}"}}}}"#);
        let (s, b) = call(&sock, "POST", &format!("{base}/internal/probe"), None, &probe).await;
        assert_eq!(s, StatusCode::OK, "{b}");
        serde_json::from_str::<ProbeResult>(&b).unwrap();
        answers.push(b);

        // the access list
        let (s, b) = call(&sock, "POST", &format!("{base}/internal/sync"), None, "").await;
        assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "no file yet: {b}");
        answers.push(b);
        let f = AccessFile { revision: 3, users: vec![AccessUser { name: "bob".into(), groups: vec!["family".into()], admin: false }] };
        std::fs::write(&access, serde_json::to_vec(&f).unwrap()).unwrap();
        let (s, b) = call(&sock, "POST", &format!("{base}/internal/sync"), None, "").await;
        assert_eq!(s, StatusCode::ACCEPTED, "{b}");
        assert_eq!((ctx.access.revision(), ctx.access.user("bob").map(|u| u.groups)), (3, Some(vec!["family".to_string()])));
        answers.push(b);

        // what users see
        for p in ["status", "cameras", "cameras/1", "cameras/1/status", "status/cameras", "settings"] {
            for u in ["admin", "bob"] {
                answers.push(call(&sock, "GET", &format!("{base}/{p}"), Some(u), "").await.1);
            }
        }

        // removed
        let (s, b) = call(&sock, "POST", &format!("{base}/internal/secrets"), None, r#"{"full":false,"removed":[1]}"#).await;
        assert_eq!(s, StatusCode::OK, "{b}");
        assert!(!ctx.secrets.has(1));
        answers.push(b);

        for a in &answers {
            assert!(!a.contains(PW), "an answer carries the password: {a}");
        }
        let logs = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
        assert!(logs.contains("credentials delivered"), "the delivery is logged: {logs}");
        assert!(!logs.contains(PW), "the logs carry the password: {logs}");
        if let Ok(c) = ctx.db.lock() {
            crate::db::tidy(&c);
        }
        for e in std::fs::read_dir(d.path()).unwrap() {
            let p = e.unwrap().path();
            if p.is_file() {
                let bytes = std::fs::read(&p).unwrap();
                assert!(!bytes.windows(PW.len()).any(|w| w == PW.as_bytes()), "{} carries the password", p.display());
            }
        }
    }
}
