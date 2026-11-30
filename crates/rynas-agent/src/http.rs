//! A small HTTP/1.1 client for the NAS: TLS with the NAS certificate **pinned** by its
//! SHA-256 (no CA store: a live system may have none, and the NAS usually has its own local
//! CA), keep-alive connections reused, `Content-Length` and chunked answers. Plain HTTP only
//! when asked for (`--allow-http`, tests on a trusted link).
//!
//! The pin is checked on the end-entity certificate and the handshake signature is verified
//! against that certificate's key, so a copy of the certificate without its key gets nowhere.
//! A paired PC pins the NAS' local CA and identity instead ([`Trust::Ca`], `crate::trust`):
//! rustls' WebPKI verifier with only that CA as root and the identity as the server name.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};

const TIMEOUT: Duration = Duration::from_secs(120);
const MAX_HEADER: usize = 64 << 10;
/// A read on the socket waits at most this long before it looks at Cancel again.
const READ_SLICE: Duration = Duration::from_secs(1);

/// The flag a run that honours Cancel (SIGTERM) sets: a read waiting on the NAS (even the
/// hour-long wait for a receive's answer) stops within [`READ_SLICE`].
static CANCEL: std::sync::OnceLock<&'static std::sync::atomic::AtomicBool> = std::sync::OnceLock::new();

/// Makes every read of every client stop once `flag` is set.
pub fn cancel_on(flag: &'static std::sync::atomic::AtomicBool) {
    let _ = CANCEL.set(flag);
}

fn cancelled() -> bool {
    CANCEL.get().is_some_and(|f| f.load(std::sync::atomic::Ordering::SeqCst))
}

/// The TCP socket under TLS: a read waits in slices of [`READ_SLICE`] (Cancel is looked at
/// between them) for up to `limit` without data, as one `SO_RCVTIMEO` of `limit` would.
struct Patient {
    s: TcpStream,
    limit: Duration,
}

impl Read for Patient {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let start = std::time::Instant::now();
        loop {
            match self.s.read(b) {
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    if cancelled() {
                        return Err(io::Error::other("cancelled"));
                    }
                    if start.elapsed() >= self.limit {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "no answer from the NAS"));
                    }
                }
                r => return r,
            }
        }
    }
}

impl Write for Patient {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.s.write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.s.flush()
    }
}

/// `AA:BB:…` (upper case hex), as the NAS shows it.
pub fn fingerprint(der: &[u8]) -> String {
    Sha256::digest(der)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// A fingerprint typed by the user, normalized (`aa bb`, `AA:BB`, `aabb` all match).
pub fn normalize_fp(s: &str) -> String {
    let hex: String = s.chars().filter(|c| c.is_ascii_hexdigit()).collect::<String>().to_uppercase();
    hex.as_bytes()
        .chunks(2)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect::<Vec<_>>()
        .join(":")
}

/// A value for a query string (`?snapshot={}`): everything but the unreserved characters
/// (`A-Z a-z 0-9 - . _ ~`) as `%XX`. The NAS decodes queries as forms, where a bare `+` is a
/// space: btrbk's `long-iso` names carry a `+hhmm` offset, and `&`, `#` or `%` in a name would
/// cut or bend the query.
pub fn query_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Accepts the certificate whose SHA-256 is `pin`, remembering the one seen. An empty pin
/// accepts nothing, except in a probe ([`Client::probe`]: any certificate, only to show it
/// before it is compared and pinned; nothing secret goes over a probe).
#[derive(Debug)]
struct Pinned {
    pin: String,
    probe: bool,
    seen: Mutex<Option<String>>,
    algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let fp = fingerprint(end_entity.as_ref());
        if let Ok(mut s) = self.seen.lock() {
            *s = Some(fp.clone());
        }
        if self.probe || (!self.pin.is_empty() && self.pin == fp) {
            Ok(ServerCertVerified::assertion())
        } else if self.pin.is_empty() {
            // never "accept anything": a token or a code would go to whoever answers
            Err(rustls::Error::General(format!(
                "no certificate of the NAS is pinned (it shows {fp}): give its fingerprint, or pair this PC again over https"
            )))
        } else {
            Err(rustls::Error::General(format!(
                "the NAS certificate changed: expected {}, got {fp}",
                self.pin
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

/// Where the NAS is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub tls: bool,
    pub host: String,
    pub port: u16,
}

impl Endpoint {
    /// `https://nas:8443`, `nas:8443` (https), `http://…` (plain, only with `--allow-http`).
    /// Only a host (DNS name, IPv4, `[IPv6]`) and a port: no other scheme, user name, path,
    /// query, spaces or control characters.
    pub fn parse(url: &str) -> Result<Endpoint, String> {
        let url = url.trim().trim_end_matches('/');
        let shown: String = url.chars().filter(|c| !c.is_control()).take(200).collect();
        let bad = |why: &str| format!("{shown}: {why}; give the NAS address only, as https://nas:8443");
        if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(bad("spaces or control characters"));
        }
        let (tls, rest) = if let Some(r) = url.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = url.strip_prefix("http://") {
            (false, r)
        } else if url.contains("://") {
            return Err(bad("only https:// (or http://) addresses"));
        } else {
            (true, url)
        };
        if rest.is_empty() || rest.contains(['/', '?', '#', '@', '\\']) {
            return Err(bad("no path, query or user name"));
        }
        let (host, port) = if let Some(h) = rest.strip_prefix('[') {
            let (h, p) = h.split_once(']').ok_or_else(|| bad("bad IPv6 address"))?;
            if h.parse::<std::net::Ipv6Addr>().is_err() {
                return Err(bad("bad IPv6 address"));
            }
            let port = match p {
                "" => None,
                p => Some(p.strip_prefix(':').ok_or_else(|| bad("bad port"))?),
            };
            (h.to_string(), port)
        } else {
            let (h, p) = match rest.rsplit_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (rest, None),
            };
            let label_ok = |l: &str| {
                !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-')
                    && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            };
            if h.len() > 253 || !h.trim_end_matches('.').split('.').all(label_ok) {
                return Err(bad("bad host name"));
            }
            (h.to_ascii_lowercase(), p)
        };
        let port = match port {
            Some(p) => match p.parse::<u16>() {
                Ok(n) if n > 0 && p.bytes().all(|b| b.is_ascii_digit()) => n,
                _ => return Err(bad("bad port")),
            },
            None if tls => 443,
            None => 80,
        };
        Ok(Endpoint { tls, host, port })
    }

    pub fn url(&self) -> String {
        let h = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        format!("{}://{h}:{}", if self.tls { "https" } else { "http" }, self.port)
    }
}

/// The most an answer read whole may hold (pack files of the repository stay well below).
const MAX_BODY: u64 = 4 << 30;

/// One line of an answer, never more than [`MAX_HEADER`] of it: a line without an end is an
/// error, not memory that grows for as long as the other side sends.
fn read_line_capped<R: BufRead>(conn: &mut R, line: &mut String) -> io::Result<usize> {
    let n = conn.take(MAX_HEADER as u64 + 1).read_line(line)?;
    if n > MAX_HEADER {
        return Err(io::Error::other("answer line too long"));
    }
    Ok(n)
}

/// The next `n` bytes of a body, added to `out`. The memory grows with what arrives, not
/// with the length the answer announces (a wrong one would take it all at once).
fn read_body_part<R: Read>(conn: &mut R, n: u64, out: &mut Vec<u8>) -> io::Result<()> {
    if n > MAX_BODY || out.len() as u64 > MAX_BODY - n {
        return Err(io::Error::other("answer too long"));
    }
    out.reserve(n.min(64 << 20) as usize);
    if conn.take(n).read_to_end(out)? as u64 != n {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the answer was cut off"));
    }
    Ok(())
}

/// The request never got an answer because the connection was already closed (an idle one
/// the server dropped): the write failed, or the answer ended before its first byte. A wait
/// that timed out or an answer cut half way say nothing of what the server did.
fn closed_before_answer(e: &io::Error) -> bool {
    use io::ErrorKind as K;
    matches!(e.kind(), K::ConnectionAborted | K::ConnectionReset | K::BrokenPipe | K::NotConnected)
}

trait Stream: Read + Write + Send {}
impl<T: Read + Write + Send> Stream for T {}

type Conn = BufReader<Box<dyn Stream>>;

/// What a client trusts of the NAS.
#[derive(Clone, Debug)]
pub enum Trust {
    /// The certificate whose SHA-256 is this (`AA:BB…`); empty: none is accepted over https
    /// (only [`Client::probe`] accepts any). Agents paired before the NAS' local CA was
    /// pinned, and the restore.
    Leaf(String),
    /// The NAS' local certificate authority: the chain must lead to one of `roots` (validity
    /// periods of the leaf checked by rustls; WebPKI does not look at a root's own validity,
    /// so `crate::trust::check` leaves expired CAs out of `roots`) and the certificate must be
    /// issued for `name`, the NAS identity ([`rynas_api_types::pcagent::agent_tls_name`]),
    /// which is also the name asked for (SNI). Whatever host name or address the NAS has now.
    Ca { name: String, roots: Arc<rustls::RootCertStore> },
}

pub struct Client {
    /// Where the NAS may answer, tried in order from the one that worked last.
    eps: Vec<Endpoint>,
    cur: std::sync::atomic::AtomicUsize,
    /// Pinned fingerprint (empty: accept none, or any in a probe).
    verifier: Arc<Pinned>,
    tls: Arc<rustls::ClientConfig>,
    /// The name asked for and checked ([`Trust::Ca`]); `None`: the endpoint's host.
    sni: Option<String>,
    auth: Option<String>,
    idle: Mutex<Vec<Conn>>,
}

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}


/// A body read as it arrives ([`Client::get_stream`]).
pub struct BodyStream {
    conn: Conn,
    chunked: bool,
    /// Bytes left in the current chunk (chunked) or in the body.
    left: u64,
    /// No length and not chunked: the body ends with the connection.
    to_eof: bool,
    done: bool,
}

impl Read for BodyStream {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.done || out.is_empty() {
            return Ok(0);
        }
        if self.chunked && self.left == 0 {
            let mut sz = String::new();
            if read_line_capped(&mut self.conn, &mut sz)? == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the answer was cut off"));
            }
            let n = u64::from_str_radix(sz.trim().split(';').next().unwrap_or(""), 16).map_err(|_| io::Error::other("bad chunk size"))?;
            if n == 0 {
                // the trailer, up to its empty line
                loop {
                    let mut t = String::new();
                    if read_line_capped(&mut self.conn, &mut t)? == 0 {
                        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the answer was cut off"));
                    }
                    if t.trim().is_empty() {
                        break;
                    }
                }
                self.done = true;
                return Ok(0);
            }
            self.left = n;
        }
        if !self.chunked && !self.to_eof && self.left == 0 {
            self.done = true;
            return Ok(0);
        }
        let want = (out.len() as u64).min(self.left) as usize;
        let n = self.conn.read(&mut out[..want])?;
        if n == 0 {
            if self.to_eof {
                self.done = true;
                return Ok(0);
            }
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the answer was cut off"));
        }
        if !self.to_eof {
            self.left -= n as u64;
        }
        if self.chunked && self.left == 0 {
            let mut crlf = [0u8; 2];
            self.conn.read_exact(&mut crlf)?;
            if crlf != *b"\r\n" {
                return Err(io::Error::other("bad chunk end (the answer is garbled)"));
            }
        }
        Ok(n)
    }
}

impl Response {
    #[allow(dead_code)]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// The API error text of a failed answer.
    /// The machine-readable `code` of an error answer (`busy`, `already_exists`…).
    pub fn error_code(&self) -> Option<String> {
        serde_json::from_slice::<serde_json::Value>(&self.body).ok()?.get("code")?.as_str().map(str::to_string)
    }

    pub fn error_text(&self) -> String {
        let msg = serde_json::from_slice::<serde_json::Value>(&self.body)
            .ok()
            .and_then(|v| v.get("message").and_then(|m| m.as_str()).map(str::to_string))
            .unwrap_or_else(|| String::from_utf8_lossy(&self.body).chars().take(300).collect());
        format!("HTTP {}: {msg}", self.status)
    }
}

impl Client {
    /// A client for `ep` with the certificate `pin` (`AA:BB…`). Over https an empty pin
    /// accepts no certificate.
    pub fn new(ep: Endpoint, pin: &str) -> Client {
        Client::with_trust(vec![ep], Trust::Leaf(pin.to_string()))
    }

    /// A client that accepts any certificate, only to read it ([`Client::seen_fingerprint`])
    /// before the user compares it: never with a token, a code or a password.
    pub fn probe(ep: Endpoint) -> Client {
        Client::build(vec![ep], Trust::Leaf(String::new()), true)
    }

    /// A client for the NAS at `eps` (tried in order; at least one), trusting `trust`.
    pub fn with_trust(eps: Vec<Endpoint>, trust: Trust) -> Client {
        Client::build(eps, trust, false)
    }

    fn build(eps: Vec<Endpoint>, trust: Trust, probe: bool) -> Client {
        let p = provider();
        let verifier = Arc::new(Pinned {
            pin: match &trust {
                Trust::Leaf(pin) => normalize_fp(pin),
                Trust::Ca { .. } => String::new(),
            },
            probe,
            seen: Mutex::new(None),
            algs: p.signature_verification_algorithms,
        });
        let builder = rustls::ClientConfig::builder_with_provider(p)
            .with_safe_default_protocol_versions()
            .expect("TLS versions");
        let (cfg, sni) = match trust {
            Trust::Leaf(_) => (
                builder
                    .dangerous()
                    .with_custom_certificate_verifier(verifier.clone())
                    .with_no_client_auth(),
                None,
            ),
            // rustls' own WebPKI verifier with only the NAS' CA as root: chain, validity
            // periods, server-auth usage and the name, as for any public certificate
            Trust::Ca { name, roots } => (builder.with_root_certificates(roots).with_no_client_auth(), Some(name)),
        };
        Client {
            eps,
            cur: std::sync::atomic::AtomicUsize::new(0),
            verifier,
            tls: Arc::new(cfg),
            sni,
            auth: None,
            idle: Mutex::new(Vec::new()),
        }
    }

    /// The NAS address in use (the last one that answered).
    pub fn ep(&self) -> Endpoint {
        let i = self.cur.load(std::sync::atomic::Ordering::Relaxed);
        self.eps.get(i).or(self.eps.first()).cloned().unwrap_or(Endpoint { tls: true, host: String::new(), port: 443 })
    }

    /// Sends `Authorization: Bearer <token>` with every request.
    pub fn with_token(mut self, token: &str) -> Client {
        self.auth = Some(format!("Bearer {token}"));
        self
    }

    /// The certificate the last handshake saw.
    pub fn seen_fingerprint(&self) -> Option<String> {
        self.verifier.seen.lock().ok().and_then(|s| s.clone())
    }

    fn connect(&self) -> io::Result<Conn> {
        self.connect_with(TIMEOUT)
    }

    /// A new connection whose reads give up after `read` without a byte: to the address that
    /// answered last, else to the next ones in order (the first one that answers and passes
    /// the certificate check becomes the address in use).
    fn connect_with(&self, read: Duration) -> io::Result<Conn> {
        use std::sync::atomic::Ordering;
        let n = self.eps.len();
        let start = self.cur.load(Ordering::Relaxed);
        let mut first: Option<io::Error> = None;
        for k in 0..n {
            let i = (start + k) % n;
            // the address in use gets the patience of a slow link; the others answer at once
            // on a LAN or not at all
            let patience = Duration::from_secs(if k == 0 { 15 } else { 5 });
            match self.connect_ep(&self.eps[i], read, patience) {
                Ok(c) => {
                    self.cur.store(i, Ordering::Relaxed);
                    return Ok(c);
                }
                Err(e) if n > 1 => {
                    first.get_or_insert(io::Error::new(e.kind(), format!("{}: {e}", self.eps[i].url())));
                }
                Err(e) => return Err(e),
            }
        }
        Err(match first {
            Some(e) => io::Error::new(e.kind(), format!("{e} (and {} other addresses of the NAS failed)", n - 1)),
            None => io::Error::other("no NAS address"),
        })
    }

    /// A rustls certificate error of a [`Trust::Ca`] client in words: what likely happened and
    /// what to do. Other errors as they are.
    fn explain(&self, e: io::Error) -> io::Error {
        use rustls::CertificateError as C;
        let Some(rustls::Error::InvalidCertificate(c)) = e.get_ref().and_then(|i| i.downcast_ref::<rustls::Error>()) else {
            return e;
        };
        if self.sni.is_none() {
            return e;
        }
        let msg = match c {
            C::UnknownIssuer | C::BadSignature => {
                "the NAS certificate is not from the certificate authority this PC was paired with: another machine answers at this address, or the NAS was reinstalled or renewed its authority while this PC was away for over a year (pair this PC again)"
            }
            C::NotValidForName | C::NotValidForNameContext { .. } => {
                "the certificate is not the one of the NAS this PC was paired with: another NAS answers at this address, or the NAS runs a rynas version older than this pairing"
            }
            C::Expired | C::ExpiredContext { .. } | C::NotValidYet | C::NotValidYetContext { .. } => {
                "the NAS certificate is outside its validity period: check the clock of this PC and of the NAS"
            }
            _ => return e,
        };
        io::Error::new(io::ErrorKind::InvalidData, format!("{msg} ({c:?})"))
    }

    fn connect_ep(&self, ep: &Endpoint, read: Duration, patience: Duration) -> io::Result<Conn> {
        let addrs = (ep.host.as_str(), ep.port).to_socket_addrs()?;
        let mut last = io::Error::other(format!("{}: no address", ep.host));
        for a in addrs {
            match TcpStream::connect_timeout(&a, patience) {
                Ok(s) => {
                    s.set_read_timeout(Some(READ_SLICE.min(read)))?;
                    s.set_write_timeout(Some(TIMEOUT))?;
                    let _ = s.set_nodelay(true);
                    let s = Patient { s, limit: read };
                    let stream: Box<dyn Stream> = if !ep.tls {
                        Box::new(s)
                    } else {
                        let name = ServerName::try_from(self.sni.clone().unwrap_or_else(|| ep.host.clone()))
                            .map_err(|e| io::Error::other(e.to_string()))?;
                        let c = rustls::ClientConnection::new(self.tls.clone(), name)
                            .map_err(|e| io::Error::other(e.to_string()))?;
                        let mut t = rustls::StreamOwned::new(c, s);
                        // the handshake now, so a pin mismatch is the error
                        while t.conn.is_handshaking() {
                            t.conn.complete_io(&mut t.sock).map_err(|e| self.explain(e))?;
                        }
                        Box::new(t)
                    };
                    return Ok(BufReader::with_capacity(256 << 10, stream));
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// One request; the body is given as slices (written in order, never joined).
    pub fn request(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &[&[u8]]) -> io::Result<Response> {
        // a reused connection the server closed meanwhile: one retry on a fresh one
        for attempt in 0..2 {
            // the retry on a fresh one: the other idle connections are as old as the one
            // that just failed
            let reused = self.idle.lock().ok().and_then(|mut v| if attempt == 0 { v.pop() } else { v.clear(); None });
            let fresh = reused.is_none();
            let mut conn = match reused {
                Some(c) => c,
                None => self.connect()?,
            };
            match self.exchange(&mut conn, method, path, headers, body) {
                Ok((resp, keep)) => {
                    if keep && let Ok(mut v) = self.idle.lock() {
                        v.push(conn);
                    }
                    return Ok(resp);
                }
                // a POST the server may have carried out (a report counts a run) is not sent
                // twice: again only when the connection was closed before any answer
                Err(e) if !fresh && attempt == 0 && (method != "POST" || closed_before_answer(&e)) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::other("unreachable"))
    }

    fn exchange(
        &self,
        conn: &mut Conn,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[&[u8]],
    ) -> io::Result<(Response, bool)> {
        let len: usize = body.iter().map(|b| b.len()).sum();
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nUser-Agent: rynas-agent/{}\r\nConnection: keep-alive\r\n",
            self.ep().host,
            env!("CARGO_PKG_VERSION")
        );
        if let Some(a) = &self.auth {
            head.push_str(&format!("Authorization: {a}\r\n"));
        }
        for (k, v) in headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        if method != "GET" && method != "HEAD" || len > 0 {
            head.push_str(&format!("Content-Length: {len}\r\n"));
        }
        head.push_str("\r\n");
        {
            let w = conn.get_mut();
            w.write_all(head.as_bytes())?;
            for b in body {
                w.write_all(b)?;
            }
            w.flush()?;
        }
        Self::read_response(conn, method)
    }

    /// `POST path` with a body of unknown length read from `body` (`Transfer-Encoding:
    /// chunked`), on a fresh connection that is not reused. When `body` fails the upload
    /// stops without the last chunk (the server sees a broken body, never a short complete
    /// one) and the error is returned. When the server answers early (an error before the
    /// whole body) and the write fails, that answer is returned. Reads of the answer wait up
    /// to `answer_wait` (the server answers once it has finished with the body).
    pub fn upload(&self, path: &str, headers: &[(&str, &str)], body: &mut dyn Read, answer_wait: Duration) -> io::Result<Response> {
        let mut conn = self.connect_with(answer_wait)?;
        let mut head = format!(
            "POST {path} HTTP/1.1\r\nHost: {}\r\nUser-Agent: rynas-agent/{}\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n",
            self.ep().host,
            env!("CARGO_PKG_VERSION")
        );
        if let Some(a) = &self.auth {
            head.push_str(&format!("Authorization: {a}\r\n"));
        }
        for (k, v) in headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        let written = (|| -> io::Result<Result<(), io::Error>> {
            let w = conn.get_mut();
            w.write_all(head.as_bytes())?;
            let mut buf = vec![0u8; 256 << 10];
            loop {
                let n = match body.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    // the body failed: no last chunk
                    Err(e) => return Ok(Err(e)),
                };
                w.write_all(format!("{n:x}\r\n").as_bytes())?;
                w.write_all(&buf[..n])?;
                w.write_all(b"\r\n")?;
            }
            w.write_all(b"0\r\n\r\n")?;
            w.flush()?;
            Ok(Ok(()))
        })();
        match written {
            Ok(Ok(())) => Self::read_response(&mut conn, "POST").map(|(r, _)| r),
            Ok(Err(body_err)) => Err(body_err),
            // the server stopped reading: its answer says why, when there is one
            Err(write_err) => Self::read_response(&mut conn, "POST").map(|(r, _)| r).map_err(|_| write_err),
        }
    }

    /// The status line and headers of an answer.
    fn read_head(conn: &mut Conn) -> io::Result<(u16, Vec<(String, String)>)> {
        let mut line = String::new();
        let mut total = 0;
        let mut read_line = |conn: &mut Conn, line: &mut String| -> io::Result<()> {
            line.clear();
            let n = read_line_capped(conn, line)?;
            total += n;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "connection closed"));
            }
            if total > MAX_HEADER {
                return Err(io::Error::other("answer headers too long"));
            }
            Ok(())
        };
        // no byte of an answer: the connection was closed (an idle one, by the server)
        if let Err(e) = read_line(conn, &mut line) {
            return Err(if e.kind() == io::ErrorKind::UnexpectedEof { io::Error::new(io::ErrorKind::ConnectionAborted, e.to_string()) } else { e });
        }
        let status: u16 = line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| io::Error::other(format!("bad status line {line:?}")))?;
        let mut hdrs = Vec::new();
        loop {
            read_line(conn, &mut line)?;
            let l = line.trim_end();
            if l.is_empty() {
                break;
            }
            if let Some((k, v)) = l.split_once(':') {
                hdrs.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        Ok((status, hdrs))
    }

    /// `GET path` whose body is read as it arrives, on a fresh connection that is closed
    /// afterwards; reads wait up to `read_wait` without a byte (Cancel is honoured). The
    /// reader ends at the body's end and fails when the body is cut (a chunked body without
    /// its last chunk, a short `Content-Length` body). An error answer is read whole and
    /// returned as `Err(answer)`.
    pub fn get_stream(&self, path: &str, headers: &[(&str, &str)], read_wait: Duration) -> io::Result<Result<BodyStream, Response>> {
        let mut conn = self.connect_with(read_wait)?;
        let mut head = format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nUser-Agent: rynas-agent/{}\r\nConnection: close\r\n",
            self.ep().host,
            env!("CARGO_PKG_VERSION")
        );
        if let Some(a) = &self.auth {
            head.push_str(&format!("Authorization: {a}\r\n"));
        }
        for (k, v) in headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        {
            let w = conn.get_mut();
            w.write_all(head.as_bytes())?;
            w.flush()?;
        }
        let (status, hdrs) = Self::read_head(&mut conn)?;
        let get = |n: &str| hdrs.iter().find(|(k, _)| k.eq_ignore_ascii_case(n)).map(|(_, v)| v.clone());
        let chunked = get("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
        let length = get("content-length").and_then(|v| v.parse::<u64>().ok());
        let mut body = BodyStream { conn, chunked, left: if chunked { 0 } else { length.unwrap_or(u64::MAX) }, to_eof: !chunked && length.is_none(), done: false };
        if !(200..300).contains(&status) {
            let mut b = Vec::new();
            (&mut body).take(1 << 20).read_to_end(&mut b)?;
            return Ok(Err(Response { status, headers: hdrs, body: b }));
        }
        Ok(Ok(body))
    }

    /// The status line, headers and body of an answer; `true` when the connection can be
    /// reused.
    fn read_response(conn: &mut Conn, method: &str) -> io::Result<(Response, bool)> {
        let (status, hdrs) = Self::read_head(conn)?;
        let get = |n: &str| hdrs.iter().find(|(k, _)| k.eq_ignore_ascii_case(n)).map(|(_, v)| v.clone());
        let close = get("connection").is_some_and(|v| v.eq_ignore_ascii_case("close"));
        let mut body_out = Vec::new();
        let no_body = method == "HEAD" || status == 204 || status == 304 || (100..200).contains(&status);
        if !no_body {
            if get("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
                loop {
                    let mut sz = String::new();
                    read_line_capped(conn, &mut sz)?;
                    let n = u64::from_str_radix(sz.trim().split(';').next().unwrap_or("0"), 16)
                        .map_err(|_| io::Error::other("bad chunk size"))?;
                    if n == 0 {
                        // trailers until the empty line
                        loop {
                            let mut t = String::new();
                            read_line_capped(conn, &mut t)?;
                            if t.trim().is_empty() {
                                break;
                            }
                        }
                        break;
                    }
                    read_body_part(conn, n, &mut body_out)?;
                    let mut crlf = [0u8; 2];
                    conn.read_exact(&mut crlf)?;
                }
            } else if let Some(n) = get("content-length").and_then(|v| v.parse::<u64>().ok()) {
                read_body_part(conn, n, &mut body_out)?;
            } else {
                conn.read_to_end(&mut body_out)?;
                return Ok((
                    Response {
                        status,
                        headers: hdrs,
                        body: body_out,
                    },
                    false,
                ));
            }
        }
        Ok((
            Response {
                status,
                headers: hdrs,
                body: body_out,
            },
            !close,
        ))
    }

    pub fn get_json<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T, String> {
        let r = self
            .request("GET", path, &[("Accept", "application/json")], &[])
            .map_err(|e| format!("{}: {e}", self.ep().url()))?;
        if !r.ok() {
            return Err(r.error_text());
        }
        serde_json::from_slice(&r.body).map_err(|e| format!("bad answer from the NAS: {e}"))
    }

    pub fn post_json<B: serde::Serialize, T: serde::de::DeserializeOwned>(&self, path: &str, body: &B) -> Result<T, String> {
        let b = serde_json::to_vec(body).map_err(|e| e.to_string())?;
        let r = self
            .request("POST", path, &[("Content-Type", "application/json"), ("Accept", "application/json")], &[&b])
            .map_err(|e| format!("{}: {e}", self.ep().url()))?;
        if !r.ok() {
            return Err(r.error_text());
        }
        if r.body.is_empty() {
            return serde_json::from_slice(b"null").map_err(|e| e.to_string());
        }
        serde_json::from_slice(&r.body).map_err(|e| format!("bad answer from the NAS: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints() {
        assert_eq!(
            Endpoint::parse("https://nas.lan:8443/").unwrap(),
            Endpoint { tls: true, host: "nas.lan".into(), port: 8443 }
        );
        assert_eq!(Endpoint::parse("nas").unwrap().port, 443);
        assert!(!Endpoint::parse("http://10.0.2.2:18650").unwrap().tls);
        assert_eq!(Endpoint::parse("https://[fd00::1]:8443").unwrap().host, "fd00::1");
        assert_eq!(Endpoint::parse("https://[fd00::1]").unwrap().port, 443);
        assert!(Endpoint::parse("https://nas/api").is_err());
        assert_eq!(Endpoint::parse("https://[fd00::1]:8443").unwrap().url(), "https://[fd00::1]:8443");
        assert_eq!(Endpoint::parse(" https://NAS.Lan:8443 ").unwrap().host, "nas.lan");
        for bad in [
            "ftp://nas:21",
            "file:///etc/passwd",
            "https://user@nas:8443",
            "https://user:pw@nas",
            "https://nas:8443\r\nX-Evil: 1",
            "https://nas\n:8443",
            "https://na s:8443",
            "https://nas:8443?x=1",
            "https://nas:8443#f",
            "https://:8443",
            "https://nas:0",
            "https://nas:65536",
            "https://nas:+80",
            "https://nas:",
            "https://-nas:8443",
            "https://na$s:8443",
            "https://fd00::1:8443",
            "https://[fd00::zz]:8443",
            "https://[fd00::1]8443",
            "https://nas..lan",
            "",
        ] {
            assert!(Endpoint::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn fingerprints() {
        assert_eq!(normalize_fp("aa bb:cc"), "AA:BB:CC");
        assert_eq!(fingerprint(b"").len(), 95);
    }

    #[test]
    fn query_values_survive_form_decoding() {
        // how the NAS reads a query value (application/x-www-form-urlencoded): `+` is a
        // space, `%XX` a byte
        fn form_decode(s: &str) -> String {
            let b = s.as_bytes();
            let mut out = Vec::new();
            let mut i = 0;
            while i < b.len() {
                match b[i] {
                    b'+' => out.push(b' '),
                    b'%' if i + 2 < b.len() => {
                        out.push(u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap(), 16).unwrap());
                        i += 2;
                    }
                    c => out.push(c),
                }
                i += 1;
            }
            String::from_utf8(out).unwrap()
        }
        assert_eq!(query_value("@.20261112T030512+0100"), "%40.20261112T030512%2B0100");
        assert_eq!(query_value("@home.20261112T0300_1"), "%40home.20261112T0300_1");
        for name in ["@.20261112T030512+0100", "@home.20261112T030512-0500", "a b&c=d#e%f", "@root.20261111", "née"] {
            let q = query_value(name);
            assert!(q.bytes().all(|c| c.is_ascii_alphanumeric() || b"-._~%".contains(&c)), "{q}");
            assert_eq!(form_decode(&q), name);
        }
    }

    #[test]
    fn chunked_and_keepalive() {
        use std::net::TcpListener;
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            for _ in 0..2 {
                let mut line = String::new();
                let mut len = 0;
                loop {
                    line.clear();
                    r.read_line(&mut line).unwrap();
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    if line.trim().is_empty() {
                        break;
                    }
                }
                let mut b = vec![0; len];
                r.read_exact(&mut b).unwrap();
                s.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n").unwrap();
            }
        });
        let c = Client::new(Endpoint::parse(&format!("http://127.0.0.1:{port}")).unwrap(), "");
        let r = c.request("POST", "/x", &[], &[b"12", b"345"]).unwrap();
        assert_eq!(r.body, b"abcde");
        let r = c.request("GET", "/y", &[], &[]).unwrap();
        assert_eq!((r.status, r.body.as_slice()), (200, b"abcde".as_slice()));
    }

    /// A length the answer only announces takes no memory; a line without an end is refused.
    #[test]
    fn announced_lengths_and_endless_lines() {
        let mut out = Vec::new();
        let e = read_body_part(&mut &b"abc"[..], u64::MAX, &mut out).unwrap_err();
        assert!(e.to_string().contains("too long"));
        let e = read_body_part(&mut &b"abc"[..], 1 << 30, &mut out).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
        let mut out = b"x".to_vec();
        read_body_part(&mut &b"abcd"[..], 3, &mut out).unwrap();
        assert_eq!(out, b"xabc");
        let long = vec![b'a'; MAX_HEADER + 10];
        assert!(read_line_capped(&mut long.as_slice(), &mut String::new()).is_err());
        let mut line = String::new();
        assert_eq!(read_line_capped(&mut &b"3\r\nabc"[..], &mut line).unwrap(), 3);
        assert_eq!(line, "3\r\n");
        // a POST goes again only on a connection closed before any answer
        assert!(closed_before_answer(&io::Error::new(io::ErrorKind::ConnectionAborted, "connection closed")));
        assert!(closed_before_answer(&io::Error::from(io::ErrorKind::BrokenPipe)));
        assert!(!closed_before_answer(&io::Error::new(io::ErrorKind::TimedOut, "no answer from the NAS")));
        assert!(!closed_before_answer(&io::Error::new(io::ErrorKind::UnexpectedEof, "the answer was cut off")));
    }

    /// A chunked upload arrives whole; a body that fails never sends the last chunk.
    #[test]
    fn chunked_upload() {
        use std::net::TcpListener;
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for _ in 0..2 {
                let (mut s, _) = l.accept().unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                let mut chunked = false;
                loop {
                    line.clear();
                    r.read_line(&mut line).unwrap();
                    chunked |= line.to_ascii_lowercase().starts_with("transfer-encoding: chunked");
                    if line.trim().is_empty() {
                        break;
                    }
                }
                assert!(chunked);
                let mut body = Vec::new();
                let complete = loop {
                    line.clear();
                    if r.read_line(&mut line).unwrap_or(0) == 0 {
                        break false;
                    }
                    let n = usize::from_str_radix(line.trim(), 16).unwrap();
                    if n == 0 {
                        break true;
                    }
                    let start = body.len();
                    body.resize(start + n, 0);
                    r.read_exact(&mut body[start..]).unwrap();
                    let mut crlf = [0u8; 2];
                    r.read_exact(&mut crlf).unwrap();
                };
                seen.push((complete, body.len()));
                let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}", body.len().to_string().len(), body.len()).as_bytes());
            }
            seen
        });
        let c = Client::new(Endpoint::parse(&format!("http://127.0.0.1:{port}")).unwrap(), "").with_token("t");
        let data = vec![9u8; 700_000];
        let r = c.upload("/up", &[("Content-Type", "application/zstd")], &mut data.as_slice(), Duration::from_secs(10)).unwrap();
        assert_eq!((r.status, r.body.as_slice()), (200, b"700000".as_slice()));
        struct Failing(usize);
        impl Read for Failing {
            fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
                if self.0 == 0 {
                    return Err(io::Error::other("btrfs send failed"));
                }
                self.0 -= 1;
                b[0] = 1;
                Ok(1)
            }
        }
        let e = c.upload("/up", &[], &mut Failing(3), Duration::from_secs(10)).unwrap_err();
        assert!(e.to_string().contains("btrfs send failed"));
        drop(c);
        let seen = server.join().unwrap();
        assert_eq!(seen, [(true, 700_000), (false, 3)]);
    }
}
