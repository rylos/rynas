//! WebSocket handshakes through the plugin proxy (`docs/surveillance/01-architecture.md` §10),
//! over the real listeners: the session cookie with the interface's own `Origin`, a device's
//! bearer without one, refusals (no session, another origin), a plugin answer that is not
//! `101` passed on as it is, the cap per user, and the HTTPS port (ALPN `http/1.1`). The
//! plugin is a stub on a Unix socket that answers `101`, sends one frame naming the user and
//! the path it was given, then echoes every byte.

mod common;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use common::{Creds, FakeAuth, TestApp, build_with_rynasd, plugins_dir};
use rynas_api_types::{Role, UserInfo};
use rynas_auth::session::DeviceRef;
use rynas_web::hardware::NoProvider;
use rynas_web::listen::{Plain, PlainListen};
use rynas_web::plugins::MAX_UPGRADES_PER_USER;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UnixListener, UnixStream};

/// Reads an HTTP head (up to the blank line) one byte at a time, so nothing after it is
/// consumed; `None` at end of stream.
async fn read_head<S: AsyncRead + Unpin>(s: &mut S) -> Option<String> {
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if s.read(&mut b).await.ok()? == 0 {
            return None;
        }
        head.push(b[0]);
    }
    Some(String::from_utf8_lossy(&head).into_owned())
}

/// The value of header `name` in `head`.
fn header(head: &str, name: &str) -> Option<String> {
    head.lines()
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim().to_string())
}

/// An unmasked text frame (server to client), payload under 126 bytes.
fn server_frame(text: &str) -> Vec<u8> {
    let mut f = vec![0x81, text.len() as u8];
    f.extend_from_slice(text.as_bytes());
    f
}

/// A masked text frame (client to server), payload under 126 bytes.
fn client_frame(text: &str) -> Vec<u8> {
    let mask = [0x12u8, 0x34, 0x56, 0x78];
    let mut f = vec![0x81, 0x80 | text.len() as u8];
    f.extend_from_slice(&mask);
    f.extend(text.bytes().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    f
}

/// The text of one unmasked frame.
async fn read_frame<S: AsyncRead + Unpin>(s: &mut S) -> String {
    let mut h = [0u8; 2];
    s.read_exact(&mut h).await.unwrap();
    assert_eq!(h[0], 0x81);
    let mut p = vec![0u8; usize::from(h[1] & 0x7f)];
    s.read_exact(&mut p).await.unwrap();
    String::from_utf8(p).unwrap()
}

/// One connection of the stub plugin.
async fn plugin_conn(mut s: UnixStream) {
    let Some(head) = read_head(&mut s).await else { return };
    let path = head.split(' ').nth(1).unwrap_or("").to_string();
    let user = header(&head, "x-rynas-user").unwrap_or_default();
    let upgrade = header(&head, "upgrade").is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
        && header(&head, "connection").is_some_and(|v| v.to_ascii_lowercase().contains("upgrade"));
    if path.ends_with("/ws/echo") && upgrade {
        let key = header(&head, "sec-websocket-key").unwrap_or_default();
        let proto = header(&head, "sec-websocket-protocol").unwrap_or_default();
        let answer = format!(
            "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: accept-{key}\r\n\r\n"
        );
        s.write_all(answer.as_bytes()).await.unwrap();
        s.write_all(&server_frame(&format!("{user} {path} {proto}"))).await.unwrap();
        let (mut r, mut w) = s.split();
        let _ = tokio::io::copy(&mut r, &mut w).await;
    } else {
        let body = format!(r#"{{"code":"no_websocket_here","message":"{path}"}}"#);
        let answer = format!(
            "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = s.write_all(answer.as_bytes()).await;
    }
}

/// The app with the stub plugin `cams` on its socket.
fn rig(dir: &Path) -> TestApp {
    let socket = dir.join("rynasd.sock");
    let plugins = plugins_dir(&socket);
    std::fs::create_dir_all(plugins.join("run")).unwrap();
    let listener = UnixListener::bind(plugins.join("run/cams.sock")).unwrap();
    tokio::spawn(async move {
        loop {
            let (s, _) = listener.accept().await.unwrap();
            tokio::spawn(plugin_conn(s));
        }
    });
    build_with_rynasd(Arc::new(NoProvider), Arc::new(FakeAuth), socket)
}

/// The real plain listener on a loopback port.
async fn serve_plain(app: &TestApp, dir: &Path) -> SocketAddr {
    let p = Plain {
        mode: PlainListen::Fixed("127.0.0.1:0".parse().unwrap()),
        app: app.router.clone(),
        proxy_state: dir.join("no-proxy-state"),
        https_ready: Arc::new(|| false),
        check: Duration::from_secs(60),
    };
    let (addr, serve) = p.bind(std::future::pending(), Duration::ZERO).await.unwrap();
    tokio::spawn(serve);
    addr
}

/// How a handshake authenticates.
enum Auth<'a> {
    None,
    Cookie(&'a Creds),
    Bearer(&'a str),
}

/// Sends a WebSocket handshake for `path` and returns the answer's head.
async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, host: &str, path: &str, origin: Option<&str>, auth: Auth<'_>) -> String {
    let mut req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: keep-alive, Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: live\r\n"
    );
    if let Some(o) = origin {
        req.push_str(&format!("Origin: {o}\r\n"));
    }
    match auth {
        Auth::None => {}
        Auth::Cookie(c) => req.push_str(&format!("Cookie: rynas_session={}\r\n", c.cookie.as_deref().unwrap())),
        Auth::Bearer(t) => req.push_str(&format!("Authorization: Bearer {t}\r\n")),
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), read_head(s)).await.expect("an answer").expect("a head")
}

/// After a `101`: the plugin's first frame, then one frame echoed.
async fn check_echo<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, user: &str) {
    let hello = read_frame(s).await;
    assert_eq!(hello, format!("{user} /v1/plugins/cams/ws/echo live"));
    let frame = client_frame("hello through the proxy");
    s.write_all(&frame).await.unwrap();
    let mut back = vec![0u8; frame.len()];
    tokio::time::timeout(Duration::from_secs(10), s.read_exact(&mut back)).await.unwrap().unwrap();
    assert_eq!(back, frame);
}

const ECHO: &str = "/api/v1/plugins/cams/ws/echo";

#[tokio::test]
async fn session_websocket_through_the_plain_listener() {
    let dir = tempfile::tempdir().unwrap();
    let app = rig(dir.path());
    let addr = serve_plain(&app, dir.path()).await;
    let host = format!("127.0.0.1:{}", addr.port());
    let origin = format!("http://{host}");
    let creds = app.login().await;

    // the session cookie and the interface's own origin: 101, the plugin's handshake
    // headers, the session user, then bytes both ways
    let mut s = TcpStream::connect(addr).await.unwrap();
    let head = handshake(&mut s, &host, ECHO, Some(&origin), Auth::Cookie(&creds)).await;
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    assert_eq!(header(&head, "sec-websocket-accept").as_deref(), Some("accept-dGhlIHNhbXBsZSBub25jZQ=="));
    assert_eq!(header(&head, "upgrade").as_deref(), Some("websocket"));
    check_echo(&mut s, "admin").await;
    // a second message on the same connection
    let frame = client_frame("again");
    s.write_all(&frame).await.unwrap();
    let mut back = vec![0u8; frame.len()];
    s.read_exact(&mut back).await.unwrap();
    assert_eq!(back, frame);
    drop(s);

    // the default port of the scheme may be spelled out
    let mut s = TcpStream::connect(addr).await.unwrap();
    let head = handshake(&mut s, "nas.example.lan", ECHO, Some("http://NAS.example.lan:80"), Auth::Cookie(&creds)).await;
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");

    // without a session: 401, the plugin never sees it
    let mut s = TcpStream::connect(addr).await.unwrap();
    let head = handshake(&mut s, &host, ECHO, Some(&origin), Auth::None).await;
    assert!(head.starts_with("HTTP/1.1 401"), "{head}");

    // cross-site WebSocket hijacking: the cookie from another origin, no origin, `null`,
    // another port, another scheme's default port
    for bad in [Some("http://evil.example"), None, Some("null"), Some("http://127.0.0.1:1"), Some("https://127.0.0.1")] {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let h = if bad == Some("https://127.0.0.1") { "127.0.0.1:80" } else { host.as_str() };
        let head = handshake(&mut s, h, ECHO, bad, Auth::Cookie(&creds)).await;
        assert!(head.starts_with("HTTP/1.1 403"), "{bad:?}: {head}");
        let mut rest = vec![0u8; header(&head, "content-length").unwrap().parse().unwrap()];
        s.read_exact(&mut rest).await.unwrap();
        assert!(String::from_utf8_lossy(&rest).contains("\"csrf\""), "{}", String::from_utf8_lossy(&rest));
    }

    // a plugin that does not switch protocols: its answer as it is
    let mut s = TcpStream::connect(addr).await.unwrap();
    let head = handshake(&mut s, &host, "/api/v1/plugins/cams/ws/nothing", Some(&origin), Auth::Cookie(&creds)).await;
    assert!(head.starts_with("HTTP/1.1 403"), "{head}");
    let mut rest = vec![0u8; header(&head, "content-length").unwrap().parse().unwrap()];
    s.read_exact(&mut rest).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&rest), r#"{"code":"no_websocket_here","message":"/v1/plugins/cams/ws/nothing"}"#);

    // a plugin that is not installed
    let mut s = TcpStream::connect(addr).await.unwrap();
    let head = handshake(&mut s, &host, "/api/v1/plugins/other/ws/echo", Some(&origin), Auth::Cookie(&creds)).await;
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
}

#[tokio::test]
async fn device_bearer_websocket_needs_no_origin() {
    let dir = tempfile::tempdir().unwrap();
    let app = rig(dir.path());
    let addr = serve_plain(&app, dir.path()).await;
    let host = format!("127.0.0.1:{}", addr.port());
    let user = UserInfo { username: "admin".into(), realm: "pam".into(), role: Role::Admin };
    let (token, _) = app.auth.sessions().create_device(user, DeviceRef { id: "phone1".into(), name: "Phone".into() });

    // a native app: the bearer, no Origin
    let mut s = TcpStream::connect(addr).await.unwrap();
    let head = handshake(&mut s, &host, ECHO, None, Auth::Bearer(&token)).await;
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    check_echo(&mut s, "admin").await;

    // a bearer that is not a session
    let mut s = TcpStream::connect(addr).await.unwrap();
    let head = handshake(&mut s, &host, ECHO, None, Auth::Bearer("not-a-token")).await;
    assert!(head.starts_with("HTTP/1.1 401"), "{head}");
}

#[tokio::test]
async fn upgraded_connections_are_capped_per_user() {
    let dir = tempfile::tempdir().unwrap();
    let app = rig(dir.path());
    let addr = serve_plain(&app, dir.path()).await;
    let host = format!("127.0.0.1:{}", addr.port());
    let origin = format!("http://{host}");
    let creds = app.login().await;

    let mut open = Vec::new();
    for _ in 0..MAX_UPGRADES_PER_USER {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let head = handshake(&mut s, &host, ECHO, Some(&origin), Auth::Cookie(&creds)).await;
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        open.push(s);
    }
    let mut s = TcpStream::connect(addr).await.unwrap();
    let head = handshake(&mut s, &host, ECHO, Some(&origin), Auth::Cookie(&creds)).await;
    assert!(head.starts_with("HTTP/1.1 429"), "{head}");
    assert_eq!(header(&head, "retry-after").as_deref(), Some("5"));

    // another user has places of their own
    let other = UserInfo { username: "other".into(), realm: "pam".into(), role: Role::Admin };
    let (token, _) = app.auth.sessions().create_device(other, DeviceRef { id: "phone2".into(), name: "Phone".into() });
    let mut s = TcpStream::connect(addr).await.unwrap();
    let head = handshake(&mut s, &host, ECHO, None, Auth::Bearer(&token)).await;
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    check_echo(&mut s, "other").await;
    // the same user's paired phone shares the user's places
    let me = UserInfo { username: "admin".into(), realm: "pam".into(), role: Role::Admin };
    let (token, _) = app.auth.sessions().create_device(me, DeviceRef { id: "phone3".into(), name: "Phone".into() });
    let mut s = TcpStream::connect(addr).await.unwrap();
    let head = handshake(&mut s, &host, ECHO, None, Auth::Bearer(&token)).await;
    assert!(head.starts_with("HTTP/1.1 429"), "{head}");

    // one closed: its place comes back once both ends have seen the close
    drop(open.pop());
    let mut freed = false;
    for _ in 0..100 {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let head = handshake(&mut s, &host, ECHO, Some(&origin), Auth::Cookie(&creds)).await;
        if head.starts_with("HTTP/1.1 101") {
            check_echo(&mut s, "admin").await;
            freed = true;
            break;
        }
        assert!(head.starts_with("HTTP/1.1 429"), "{head}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(freed, "the closed connection gave its place back");
}

#[tokio::test]
async fn websocket_over_the_https_port() {
    use rustls::RootCertStore;
    use rustls_pki_types::pem::PemObject;
    use rustls_pki_types::{CertificateDer, ServerName};
    use rynas_web::tls::CertReloader;

    let dir = tempfile::tempdir().unwrap();
    let app = rig(dir.path());
    let now = rynas_tls::now();
    let ca = rynas_tls::generate_ca("testnas", now).unwrap();
    let leaf = rynas_tls::issue_leaf(&ca, &rynas_tls::names("testnas", &[]), now).unwrap();
    std::fs::write(dir.path().join("ui.key"), &leaf.key).unwrap();
    std::fs::write(dir.path().join("ui.crt"), &leaf.chain).unwrap();
    let reloader = CertReloader::new(dir.path().join("ui.crt"), dir.path().join("ui.key"));
    assert!(reloader.reload().unwrap());
    let listener = rynas_web::tls::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(rynas_web::tls::serve(listener, app.router.clone(), reloader.server_config()));
    let creds = app.login().await;

    let mut roots = RootCertStore::empty();
    for c in CertificateDer::pem_slice_iter(ca.chain.as_bytes()) {
        roots.add(c.unwrap()).unwrap();
    }
    let mut cfg = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    // what a browser offers on a WebSocket connection
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut tls = tokio_rustls::TlsConnector::from(Arc::new(cfg))
        .connect(ServerName::try_from("testnas".to_string()).unwrap(), tcp)
        .await
        .unwrap();
    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(&b"http/1.1"[..]));
    let host = format!("testnas:{port}");
    let head = handshake(&mut tls, &host, ECHO, Some(&format!("https://{host}")), Auth::Cookie(&creds)).await;
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    check_echo(&mut tls, "admin").await;
}
