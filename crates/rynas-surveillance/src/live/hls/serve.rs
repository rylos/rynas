//! The LL-HLS routes: `GET cameras/{id}/hls/{stream}/{file}` (right `live`), `file` =
//! `index.m3u8` (blocking reload with `_HLS_msn`/`_HLS_part`), `init-{gen}.mp4`,
//! `s{msn}.m4s` (a complete segment) or `p{msn}.{part}.m4s` (a part; the hinted one blocks
//! until it exists). Status codes follow draft-pantos-hls-rfc8216bis §6.2.5.2 and §6.2.6:
//! 400 for a reload too far ahead or `_HLS_part` without `_HLS_msn`, 503 when a blocking
//! request is not answered within 3 target durations, 404 for an unknown or expired file and
//! for a disabled camera (message "the camera is disabled": players stop instead of retrying).

use std::time::Duration;

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use bytes::Bytes;
use rynas_api_types::error_codes;
use rynas_api_types::surveillance::{LIVE_HLS, StreamRole};

use super::registry::Muxer;
use crate::api::path;
use crate::live;
use crate::server::{Ctx, Fail, user_of};

/// How long the first playlist of a stream waits for its first part (the session may be
/// starting: connect, then up to one GOP).
pub const START_WAIT: Duration = Duration::from_secs(10);
const PLAYLIST: &str = "application/vnd.apple.mpegurl";
const MEDIA: &str = "video/mp4";

/// A file below `hls/{stream}/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum File {
    Playlist,
    Init(u32),
    Segment(u64),
    Part(u64, usize),
}

impl File {
    pub fn parse(s: &str) -> Option<Self> {
        if s == "index.m3u8" {
            return Some(Self::Playlist);
        }
        if let Some(g) = s.strip_prefix("init-").and_then(|r| r.strip_suffix(".mp4")) {
            return number(g).map(Self::Init);
        }
        let r = s.strip_suffix(".m4s")?;
        if let Some(m) = r.strip_prefix('s') {
            return number(m).map(Self::Segment);
        }
        let (m, p) = r.strip_prefix('p')?.split_once('.')?;
        Some(Self::Part(number(m)?, number(p)?))
    }
}

/// Digits only (no sign, no spaces).
fn number<T: std::str::FromStr>(s: &str) -> Option<T> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// A playlist request's blocking reload.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Reload {
    pub msn: Option<u64>,
    pub part: Option<usize>,
}

impl Reload {
    /// From the query string; unreadable values and `_HLS_part` without `_HLS_msn` are
    /// refused (400, §6.2.5.2). Other keys are ignored.
    pub fn of(uri: &Uri) -> Result<Self, String> {
        let mut r = Self::default();
        for (k, v) in uri.query().unwrap_or("").split('&').filter_map(|kv| kv.split_once('=')) {
            match k {
                "_HLS_msn" => r.msn = Some(number(v).ok_or("_HLS_msn is not a number")?),
                "_HLS_part" => r.part = Some(number(v).ok_or("_HLS_part is not a number")?),
                _ => {}
            }
        }
        if r.part.is_some() && r.msn.is_none() {
            return Err("_HLS_part needs _HLS_msn".into());
        }
        Ok(r)
    }
}

fn not_found(what: &str) -> Fail {
    Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, format!("no such {what}"))
}

fn unavailable(what: &str) -> Fail {
    Fail(StatusCode::SERVICE_UNAVAILABLE, error_codes::BACKEND_UNAVAILABLE, format!("{what} is not available yet"))
}

fn answer(content_type: &'static str, cache: &'static str, body: Bytes) -> Response {
    ([(header::CONTENT_TYPE, content_type), (header::CACHE_CONTROL, cache)], body).into_response()
}

/// The longest a blocking request waits: 3 target durations (§6.2.5.2), [`START_WAIT`]
/// before the durations are known.
fn block_time(m: &Muxer) -> Duration {
    m.state().seg.timing.map_or(START_WAIT, |t| Duration::from_secs(3 * t.target_s))
}

async fn get_file(State(ctx): State<Ctx>, h: HeaderMap, uri: Uri, Path((id, stream, file)): Path<(u64, String, String)>) -> Result<Response, Fail> {
    let user = user_of(&h)?;
    let camera = live::may_watch(&ctx, &user, id)?;
    let role = match stream.as_str() {
        "main" => StreamRole::Main,
        "sub" => StreamRole::Sub,
        _ => return Err(not_found("stream")),
    };
    let file = File::parse(&file).ok_or_else(|| not_found("file"))?;
    let reload = match file {
        File::Playlist => Reload::of(&uri).map_err(|e| Fail(StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, e))?,
        _ => Reload::default(),
    };
    // a player retries a 409 or a 503 for ever; a 404 ends its playback, with the reason
    if !camera.enabled {
        return Err(Fail(StatusCode::NOT_FOUND, error_codes::NOT_FOUND, "the camera is disabled".into()));
    }
    if !live::has_stream(&camera, role) {
        return Err(not_found("stream"));
    }
    let m = ctx.live.hls.muxers.touch(&ctx, &camera, role, &user);
    let wait = block_time(&m);
    match file {
        File::Playlist => {
            let pl = match reload.msn {
                Some(msn) => {
                    if m.state().seg.too_far(msn, reload.part) {
                        return Err(Fail(StatusCode::BAD_REQUEST, error_codes::BAD_REQUEST, "_HLS_msn is too far ahead".into()));
                    }
                    m.wait(wait, |st| if st.seg.satisfies(msn, reload.part) { st.seg.playlist() } else { None }).await
                }
                None => m.wait(wait, |st| st.seg.playlist()).await,
            };
            let pl = pl.ok_or_else(|| unavailable("the stream"))?;
            Ok(answer(PLAYLIST, "no-cache", Bytes::from(pl)))
        }
        File::Init(generation) => {
            let b = m.state().seg.init(generation).ok_or_else(|| not_found("init segment"))?;
            Ok(answer(MEDIA, "max-age=60", b))
        }
        File::Segment(msn) => {
            let b = m.state().seg.segment(msn).ok_or_else(|| not_found("segment"))?;
            Ok(answer(MEDIA, "max-age=60", b))
        }
        File::Part(msn, idx) => {
            // the hinted part blocks until it exists (§6.2.6); a hint withdrawn (the segment
            // was cut before it) or any other missing part is a 404
            let got = m
                .wait(wait, |st| match st.seg.part(msn, idx) {
                    Some(b) => Some(Some(b)),
                    None if st.seg.hint() == (msn, idx) => None,
                    None => Some(None),
                })
                .await;
            match got {
                Some(Some(b)) => Ok(answer(MEDIA, "max-age=60", b)),
                Some(None) => Err(not_found("part")),
                None => Err(unavailable("the part")),
            }
        }
    }
}

/// The LL-HLS route.
pub(crate) fn routes() -> Router<Ctx> {
    Router::new().route(&path(&format!("{LIVE_HLS}/{{file}}")), get(get_file))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::hls::registry::tests::{ctx, push};
    use crate::server::{PeerChecked, USER_HEADER, allowed_uids, serve};
    use http_body_util::BodyExt;
    use tokio::net::{UnixListener, UnixStream};

    #[test]
    fn file_names_and_reloads_are_read() {
        assert_eq!(File::parse("index.m3u8"), Some(File::Playlist));
        assert_eq!(File::parse("init-3.mp4"), Some(File::Init(3)));
        assert_eq!(File::parse("s12.m4s"), Some(File::Segment(12)));
        assert_eq!(File::parse("p12.4.m4s"), Some(File::Part(12, 4)));
        for bad in ["index.m3u", "init-.mp4", "init--1.mp4", "s.m4s", "s+1.m4s", "p1.m4s", "p1..m4s", "x1.m4s", "s1.mp4", "../s1.m4s"] {
            assert_eq!(File::parse(bad), None, "{bad}");
        }
        let r = |q: &str| Reload::of(&format!("/x/index.m3u8{q}").parse().unwrap());
        assert_eq!(r(""), Ok(Reload::default()));
        assert_eq!(r("?_HLS_msn=5&_HLS_part=2&x=1"), Ok(Reload { msn: Some(5), part: Some(2) }));
        assert_eq!(r("?_HLS_msn=5"), Ok(Reload { msn: Some(5), part: None }));
        assert!(r("?_HLS_part=2").is_err() && r("?_HLS_msn=-1").is_err() && r("?_HLS_msn=a").is_err());
    }

    async fn get(sock: &std::path::Path, path: &str, user: &str) -> (StatusCode, HeaderMap, Bytes) {
        let s = UnixStream::connect(sock).await.unwrap();
        let (mut tx, conn) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(s)).await.unwrap();
        tokio::spawn(conn);
        let req = axum::http::Request::builder().method("GET").uri(path).header("host", "surveillance").header(USER_HEADER, user);
        let r = tx.send_request(req.body(http_body_util::Empty::<Bytes>::new()).unwrap()).await.unwrap();
        let (status, headers) = (r.status(), r.headers().clone());
        (status, headers, r.into_body().collect().await.unwrap().to_bytes())
    }

    /// Through the plugin socket: rights, the playlist and its files, blocking reloads, the
    /// 400/404 cases.
    #[tokio::test]
    async fn serves_the_playlist_and_its_files_over_http() {
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("surveillance.sock");
        let ctx = ctx(d.path());
        let listener = PeerChecked { listener: UnixListener::bind(&sock).unwrap(), allowed: allowed_uids() };
        let server = tokio::spawn(serve(listener, ctx.clone(), Duration::from_secs(60)));
        let s = sock.as_path();
        let b = "/v1/plugins/surveillance/cameras";

        // rights before anything else
        assert_eq!(get(s, &format!("{b}/1/hls/sub/index.m3u8"), "bob").await.0, StatusCode::NOT_FOUND);
        assert_eq!(get(s, &format!("{b}/1/hls/sub/index.m3u8"), "carol").await.0, StatusCode::FORBIDDEN);
        assert_eq!(get(s, &format!("{b}/9/hls/sub/index.m3u8"), "alice").await.0, StatusCode::NOT_FOUND);
        for p in ["1/hls/main/index.m3u8", "1/hls/both/index.m3u8", "1/hls/sub/other.txt"] {
            assert_eq!(get(s, &format!("{b}/{p}"), "alice").await.0, StatusCode::NOT_FOUND, "{p}");
        }
        assert_eq!(get(s, &format!("{b}/1/hls/sub/index.m3u8?_HLS_part=1"), "alice").await.0, StatusCode::BAD_REQUEST);
        assert_eq!(ctx.live.hls.muxers.count(), 0, "refused requests start nothing");

        // the first playlist waits for the first parts
        let first = {
            let p = format!("{b}/1/hls/sub/index.m3u8");
            let s = sock.clone();
            tokio::spawn(async move { get(&s, &p, "alice").await })
        };
        // the muxer subscribed (from then on nothing pushed is missed)
        while ctx.live.hls.muxers.get(1, StreamRole::Sub).is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        push(&ctx, 0, 101);
        let (st, h, body) = first.await.unwrap();
        assert_eq!(st, StatusCode::OK);
        assert_eq!((h[header::CONTENT_TYPE].to_str().unwrap(), h[header::CACHE_CONTROL].to_str().unwrap()), (PLAYLIST, "no-cache"));
        let pl = String::from_utf8(body.to_vec()).unwrap();
        assert!(pl.starts_with("#EXTM3U\n#EXT-X-VERSION:9\n") && pl.contains("#EXT-X-PART:DURATION=0.48000,URI=\"p0.0.m4s\",INDEPENDENT=YES\n"), "{pl}");
        assert_eq!(crate::live::ingest(&ctx).viewers(1), 1, "an HLS user counts as a viewer");
        // wait until every frame went through the muxer
        let m = ctx.live.hls.muxers.get(1, StreamRole::Sub).unwrap();
        m.wait(Duration::from_secs(5), |st| (st.seg.hint() == (2, 0)).then_some(())).await.unwrap();

        // the files the playlist names
        let (st, h, init) = get(s, &format!("{b}/1/hls/sub/init-0.mp4"), "alice").await;
        assert_eq!((st, h[header::CONTENT_TYPE].to_str().unwrap(), &init[4..8]), (StatusCode::OK, MEDIA, &b"ftyp"[..]));
        let (st, h, seg) = get(s, &format!("{b}/1/hls/sub/s0.m4s"), "alice").await;
        assert_eq!((st, h[header::CACHE_CONTROL].to_str().unwrap()), (StatusCode::OK, "max-age=60"));
        let (st, _, part) = get(s, &format!("{b}/1/hls/sub/p0.0.m4s"), "alice").await;
        assert!(st == StatusCode::OK && seg.starts_with(&part) && &part[4..8] == b"moof");
        for p in ["init-7.mp4", "s2.m4s", "s99.m4s", "p0.9.m4s", "p5.0.m4s"] {
            assert_eq!(get(s, &format!("{b}/1/hls/sub/{p}"), "alice").await.0, StatusCode::NOT_FOUND, "{p}");
        }

        // blocking reload: answered when part 2.1 exists
        assert_eq!(get(s, &format!("{b}/1/hls/sub/index.m3u8?_HLS_msn=9"), "alice").await.0, StatusCode::BAD_REQUEST);
        let blocked = {
            let p = format!("{b}/1/hls/sub/index.m3u8?_HLS_msn=2&_HLS_part=1");
            let s = sock.clone();
            tokio::spawn(async move { get(&s, &p, "alice").await })
        };
        let hinted = {
            let p = format!("{b}/1/hls/sub/p2.0.m4s");
            let s = sock.clone();
            tokio::spawn(async move { get(&s, &p, "alice").await })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!blocked.is_finished() && !hinted.is_finished());
        push(&ctx, 101, 130);
        let (st, _, part) = hinted.await.unwrap();
        assert!(st == StatusCode::OK && &part[4..8] == b"moof");
        let (st, _, body) = blocked.await.unwrap();
        let pl = String::from_utf8(body.to_vec()).unwrap();
        assert!(st == StatusCode::OK && pl.contains("URI=\"p2.1.m4s\"") && pl.contains("#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"p2.2.m4s\""), "{pl}");

        // a disabled camera: 404 with the reason (players stop instead of retrying)
        let mut e = ctx.registry.get(1).unwrap();
        e.camera.enabled = false;
        ctx.registry.put(e);
        let (st, _, body) = get(s, &format!("{b}/1/hls/sub/index.m3u8"), "alice").await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        assert!(String::from_utf8_lossy(&body).contains("the camera is disabled"), "{body:?}");
        server.abort();
    }

    /// Optional: `ffprobe` (when the machine has it) reads a written-out playlist and its
    /// files (a test-only temporary directory; the live view itself never writes).
    #[test]
    fn ffprobe_reads_the_playlist() {
        use crate::live::hls::muxer::Segmenter;
        use crate::live::hls::muxer::tests::{feed, h264_params};
        let Ok(out) = std::process::Command::new("ffprobe").arg("-version").output() else { return };
        if !out.status.success() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let p = h264_params();
        let mut s = Segmenter::new(Some(180_000));
        feed(&mut s, &p, 0, 301);
        // a finished list: ffprobe would wait for a live one to grow
        let pl = s.playlist().unwrap() + "#EXT-X-ENDLIST\n";
        std::fs::write(d.path().join("index.m3u8"), &pl).unwrap();
        std::fs::write(d.path().join("init-0.mp4"), s.init(0).unwrap()).unwrap();
        for msn in 0..6 {
            std::fs::write(d.path().join(format!("s{msn}.m4s")), s.segment(msn).unwrap()).unwrap();
        }
        let out = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-allowed_extensions", "ALL", "-show_entries", "stream=codec_name,width,height", "-of", "csv=p=0"])
            .arg(d.path().join("index.m3u8"))
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("h264,64,64"), "{text} {}", String::from_utf8_lossy(&out.stderr));
    }
}
