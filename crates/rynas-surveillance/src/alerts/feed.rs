//! The feed rynasd reads (`GET internal/feed`, NDJSON [`FeedMsg`]): one reader at a time (a new
//! connection ends the older one), [`FeedMsg::Hello`] first, then the pending alerts up to
//! [`PENDING_MAX_MS`] old (older ones become `expired`), then new alerts as they fire. An
//! alert is `sent` once its line is handed to the connection. When the daemon stops the feed
//! ends with [`FeedMsg::Bye`]. The answer is a streaming body: only its head counts as the
//! daemon's activity, so an open feed never keeps the daemon from its idle exit.

use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::body::{Body, Bytes};
use axum::http::{HeaderValue, header};
use axum::response::Response;
use rynas_api_types::surveillance::internal::{AlertNotice, FeedMsg};
use tokio::sync::{mpsc, watch};

use super::store::{self, Row};
use crate::drivers::now_ms;
use crate::server::Ctx;

/// Pending alerts older than this are not sent any more (10 minutes).
pub const PENDING_MAX_MS: u64 = 10 * 60_000;
/// Alerts waiting for a slow reader.
const QUEUE: usize = 256;

/// The reader's live queue.
#[derive(Debug)]
pub struct Feed {
    cur: Mutex<Option<(u64, mpsc::Sender<AlertNotice>)>>,
    generation: AtomicU64,
    stop: watch::Sender<bool>,
}

impl Default for Feed {
    fn default() -> Self {
        Self { cur: Mutex::default(), generation: AtomicU64::new(0), stop: watch::channel(false).0 }
    }
}

/// An alert row as a notice.
pub fn notice(r: &Row, suppressed: u32) -> AlertNotice {
    let a = &r.rec;
    AlertNotice {
        alert_id: a.id,
        camera_id: a.camera_id,
        camera: a.camera.clone(),
        kind: a.kind,
        at_ms: a.at_ms,
        start_ms: a.start_ms,
        rule: a.rule.clone(),
        recipients: if r.push { r.recipients.clone() } else { Vec::new() },
        push: r.push,
        notify: r.notify,
        resend: false,
        suppressed: a.suppressed.max(suppressed),
        snapshot: a.snapshot,
        link: a.link.clone(),
        problem: a.problem,
    }
}

fn line(m: &FeedMsg) -> Bytes {
    let mut v = serde_json::to_vec(m).unwrap_or_default();
    v.push(b'\n');
    Bytes::from(v)
}

impl Feed {
    /// Whether a reader is connected.
    pub fn connected(&self) -> bool {
        self.cur.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|(_, tx)| !tx.is_closed())
    }

    /// Hands `n` to the reader; `false` when none is connected (the alert stays pending).
    pub fn push(&self, n: AlertNotice) -> bool {
        let g = self.cur.lock().unwrap_or_else(|e| e.into_inner());
        g.as_ref().is_some_and(|(_, tx)| tx.try_send(n).is_ok())
    }

    /// The daemon stops: the reader gets [`FeedMsg::Bye`] and its answer ends.
    pub fn stop(&self) {
        self.stop.send_replace(true);
    }

    /// A new reader: the answer, its writer spawned.
    pub fn connect(&self, ctx: Ctx) -> Response {
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let (live_tx, live_rx) = mpsc::channel(QUEUE);
        // the older reader's queue closes: its writer ends, its answer with it
        *self.cur.lock().unwrap_or_else(|e| e.into_inner()) = Some((generation, live_tx));
        let (out_tx, out_rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(1);
        let stop = self.stop.subscribe();
        tokio::spawn(write(ctx, live_rx, out_tx, stop));
        let body = Body::from_stream(futures_util::stream::unfold(out_rx, |mut rx| async move { rx.recv().await.map(|i| (i, rx)) }));
        let mut r = Response::new(body);
        r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/x-ndjson"));
        r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        r
    }
}

/// Marks alert `id` sent (with its folded events so far).
async fn sent(ctx: &Ctx, id: u64) {
    let suppressed = ctx.alerts.suppressed_of(id);
    let db = ctx.db.clone();
    let now = now_ms();
    let r = tokio::task::spawn_blocking(move || store::set_sent(&db.lock().unwrap_or_else(|e| e.into_inner()), id, now, suppressed)).await;
    if let Ok(Err(e)) | Err(e) = r.map_err(|e| e.to_string()) {
        tracing::error!("alert {id}: {e}");
    }
}

/// One reader's writer: hello, the pending alerts, then the live ones, until the reader goes,
/// a newer one replaces it or the daemon stops.
async fn write(ctx: Ctx, mut live: mpsc::Receiver<AlertNotice>, out: mpsc::Sender<Result<Bytes, std::io::Error>>, mut stop: watch::Receiver<bool>) {
    let send = |m: FeedMsg| {
        let out = out.clone();
        async move { out.send(Ok(line(&m))).await.is_ok() }
    };
    if !send(FeedMsg::Hello { version: ctx.version.to_string() }).await {
        return;
    }
    if *stop.borrow_and_update() {
        send(FeedMsg::Bye).await;
        return;
    }
    let db = ctx.db.clone();
    let since = now_ms().saturating_sub(PENDING_MAX_MS);
    let pending = tokio::task::spawn_blocking(move || store::pending(&db.lock().unwrap_or_else(|e| e.into_inner()), since)).await.map_err(|e| e.to_string()).and_then(|r| r);
    // alerts still taking their snapshot come on the live queue
    let inflight = ctx.alerts.inflight();
    let mut done = HashSet::new();
    match pending {
        Ok(rows) => {
            for r in rows.iter().filter(|r| !inflight.contains(&r.rec.id)) {
                let n = notice(r, ctx.alerts.suppressed_of(r.rec.id));
                if !send(FeedMsg::Alert(n)).await {
                    return;
                }
                sent(&ctx, r.rec.id).await;
                done.insert(r.rec.id);
            }
        }
        Err(e) => tracing::error!("alerts feed: the pending alerts could not be read: {e}"),
    }
    loop {
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    send(FeedMsg::Bye).await;
                    return;
                }
            }
            n = live.recv() => {
                let Some(n) = n else { return };
                // already sent from the pending ones (each comes at most once more)
                if !n.resend && done.remove(&n.alert_id) {
                    continue;
                }
                let id = n.alert_id;
                if !send(FeedMsg::Alert(n)).await {
                    return;
                }
                sent(&ctx, id).await;
            }
            _ = out.closed() => return,
        }
    }
}
