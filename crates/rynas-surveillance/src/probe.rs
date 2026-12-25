//! A capability probe across drivers: tries the probes of [`crate::drivers::probes`] (or only
//! the asked one), merges identity, streams and event offers into one [`ProbeResult`] with the
//! recommended event driver ([`crate::camera::supervisor::pick`]) and the setup findings (long
//! GOP against the effective pre-roll, clock offset above [`CLOCK_WARN_MS`], no sub stream, no
//! event source). The clock offset comes from the drivers (ONVIF `GetSystemDateAndTime`,
//! pre-auth); when none measured it, from the HTTP `Date` of an unauthenticated request.
//! Read-only on the camera.
//!
//! Used by `POST cameras/{id}/probe` (stored credentials), by the supervisor before it first
//! picks a camera's source, and by rynasd's test before save (`internal/probe`, credentials in
//! the body, used once and dropped).
//!
//! Merge rules: protocols that answered are listed vendor first (ISAPI, Foscam, then ONVIF:
//! the vendor API reads more, e.g. "notify center"); identity fields, streams (per role),
//! snapshot, pin and RTSP port come from the first protocol that has them, the clock offset preferably
//! from ONVIF; event offers are joined per driver (kinds merged) in D-SV-EVSRC order; the
//! camera's own name from the first protocol that read one. A driver's failure becomes the
//! result's error only when no driver answered: the control protocol's own when the camera
//! has one (a Foscam's timeout, not the 404 of an ONVIF port it does not serve), else the most
//! telling one (certificate, lock-out, password before protocol, unsupported, unreachable).
//!
//! The Foscam probe (its CGI carries the password in the query string) is skipped once ISAPI
//! answered or ONVIF named another manufacturer, and checks the CGI without credentials before
//! sending any (`drivers::foscam::speaks_cgi`). The whole probe runs inside
//! `drivers::http::in_probe`: each protocol's refused login counts once, so trying every
//! protocol with wrong credentials never locks the camera out by itself.
//!
//! **Owner: work package F.**

use rynas_api_types::surveillance::{
    CameraAddress, CameraDriver, EventDriver, EventSourceChoice, EventSourceOffer, FindingKind, FindingLevel, ProbeResult, ProbedIdentity, SetupFinding, Settings, StreamInfo,
    StreamRole,
};

use crate::camera::supervisor::pick;
use crate::drivers::http::{AuthMode, HttpClient, HttpRequest};
use crate::drivers::{CameraProbe, CameraTarget, Capabilities, DriverError, now_ms};

/// A camera clock further off than this is a finding.
pub const CLOCK_WARN_MS: i64 = 2000;

/// Event drivers in D-SV-EVSRC priority order.
const EVENT_ORDER: [EventDriver; 6] =
    [EventDriver::Isapi, EventDriver::OnvifPull, EventDriver::OnvifPush, EventDriver::HttpPush, EventDriver::FoscamPoll, EventDriver::NasMotion];

/// Probes `target` with every driver (or only `only`).
pub async fn probe(http: &HttpClient, target: &CameraTarget, only: Option<CameraDriver>, settings: &Settings) -> ProbeResult {
    probe_with(&crate::drivers::probes(), http, target, only, settings, CameraDriver::None).await
}

/// [`probe`] with these probes (the supervisor's, fakes in tests); `control`: the camera's
/// control protocol when known (its error is the one reported when nothing answers).
pub async fn probe_with(probes: &[Box<dyn CameraProbe>], http: &HttpClient, target: &CameraTarget, only: Option<CameraDriver>, settings: &Settings, control: CameraDriver) -> ProbeResult {
    let mut ok: Vec<(CameraDriver, Capabilities)> = Vec::new();
    let mut errs = Vec::new();
    // one refused login per protocol counts once for the whole probe (drivers::http::in_probe)
    crate::drivers::http::in_probe(async {
        for p in probes.iter().filter(|p| only.is_none_or(|d| p.driver() == d)) {
            if p.driver() == CameraDriver::Foscam && another_brand(&ok) {
                tracing::debug!("probe of camera {:?}: not a Foscam, its CGI (password in the query) not tried", target.camera_id);
                continue;
            }
            match p.probe(http, target).await {
                Ok(c) => ok.push((p.driver(), c)),
                Err(e) => {
                    tracing::debug!("probe {:?} of camera {:?}: {e}", p.driver(), target.camera_id);
                    errs.push((p.driver(), e));
                }
            }
        }
    })
    .await;
    if ok.is_empty() {
        if errs.is_empty() {
            errs.push((CameraDriver::None, DriverError::Unsupported(format!("no probe for {only:?}"))));
        }
        let reachable = errs.iter().any(|(_, e)| !matches!(e, DriverError::Unreachable(_) | DriverError::Timeout | DriverError::NotImplemented(_)));
        let own = errs.iter().find(|(d, _)| control != CameraDriver::None && *d == control).map(|(_, e)| e.to_api());
        let errs: Vec<DriverError> = errs.into_iter().map(|(_, e)| e).collect();
        return ProbeResult { reachable, error: own.or_else(|| worst(&errs).map(DriverError::to_api)), ..Default::default() };
    }
    let mut r = merge(ok);
    if r.clock_offset_ms.is_none() {
        r.clock_offset_ms = http_date_offset(http, target).await;
    }
    let generic = generic_findings(&r.streams, Some(&r.event_sources), r.clock_offset_ms, settings);
    r.findings = merge_findings(std::mem::take(&mut r.findings), generic);
    r
}

/// How long the add wizard's test probe stays usable for the camera saved right after it.
pub const RECENT_FOR_MS: u64 = 15 * 60 * 1000;
/// Test probes remembered at most (one per address).
const RECENT_MAX: usize = 16;

/// The add wizard's last test probes (rynasd's `internal/probe` before save), per address, RAM
/// only. `POST cameras` takes the one of the new camera's address and keeps it as the
/// supervisor's first probe would (offers, clock, certificate pin, findings): the first event
/// source then starts at once instead of probing the camera a second time (an old Foscam,
/// asked again within seconds, may not answer while the test's connections are still open).
/// Nothing from the browser is trusted for it: the probe is the plugin's own.
#[derive(Debug, Default)]
pub struct RecentProbes(std::sync::Mutex<Vec<(CameraAddress, u64, ProbeResult)>>);

impl RecentProbes {
    /// Remembers a probe that reached the camera (some protocol answered).
    pub fn keep(&self, address: &CameraAddress, r: &ProbeResult, now_ms: u64) {
        if r.drivers.is_empty() {
            return;
        }
        let mut v = self.0.lock().unwrap_or_else(|e| e.into_inner());
        v.retain(|(a, at, _)| a != address && now_ms.saturating_sub(*at) <= RECENT_FOR_MS);
        if v.len() >= RECENT_MAX {
            v.remove(0);
        }
        v.push((address.clone(), now_ms, r.clone()));
    }

    /// Takes the fresh probe of `address`, if any.
    pub fn take(&self, address: &CameraAddress, now_ms: u64) -> Option<ProbeResult> {
        let mut v = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let i = v.iter().position(|(a, at, _)| a == address && now_ms.saturating_sub(*at) <= RECENT_FOR_MS)?;
        Some(v.remove(i).2)
    }
}

fn driver_rank(d: CameraDriver) -> u8 {
    match d {
        CameraDriver::Isapi => 0,
        CameraDriver::Foscam => 1,
        CameraDriver::Onvif => 2,
        CameraDriver::None => 3,
    }
}

/// Whether a protocol that already answered says the camera is not a Foscam: ISAPI answered
/// (Hikvision and its OEMs), or ONVIF's `GetDeviceInformation` named another manufacturer. The
/// Foscam probe then sends nothing (its CGI carries the password in the query string; the
/// probe itself also checks the CGI without credentials first, `foscam::speaks_cgi`).
fn another_brand(ok: &[(CameraDriver, Capabilities)]) -> bool {
    ok.iter().any(|(d, c)| {
        let v = c.identity.vendor.to_ascii_lowercase();
        *d == CameraDriver::Isapi || (*d == CameraDriver::Onvif && !v.is_empty() && !v.contains("foscam"))
    })
}

/// The merge of what the drivers that answered read (see the module doc); findings are only
/// the drivers' here.
pub fn merge(mut ok: Vec<(CameraDriver, Capabilities)>) -> ProbeResult {
    ok.sort_by_key(|(d, _)| driver_rank(*d));
    let first = |f: &dyn Fn(&ProbedIdentity) -> &String| ok.iter().map(|(_, c)| f(&c.identity)).find(|s| !s.is_empty()).cloned().unwrap_or_default();
    let identity = ProbedIdentity { vendor: first(&|i| &i.vendor), model: first(&|i| &i.model), firmware: first(&|i| &i.firmware), name: first(&|i| &i.name) };

    let mut offers: Vec<EventSourceOffer> = Vec::new();
    for o in ok.iter().flat_map(|(_, c)| &c.event_sources) {
        match offers.iter_mut().find(|x| x.driver == o.driver) {
            Some(x) => {
                for k in &o.kinds {
                    if !x.kinds.contains(k) {
                        x.kinds.push(*k);
                    }
                }
            }
            None => offers.push(o.clone()),
        }
    }
    offers.sort_by_key(|o| EVENT_ORDER.iter().position(|d| *d == o.driver).unwrap_or(EVENT_ORDER.len()));

    let streams: Vec<StreamInfo> = [StreamRole::Main, StreamRole::Sub]
        .into_iter()
        .filter_map(|role| ok.iter().flat_map(|(_, c)| &c.streams).find(|s| s.role == role).cloned())
        .collect();
    let onvif_clock = ok.iter().find(|(d, _)| *d == CameraDriver::Onvif).and_then(|(_, c)| c.clock_offset_ms);
    let mut findings = Vec::new();
    for (_, c) in &ok {
        // the clock finding is recomputed from the clock chosen below (ONVIF's first): a
        // driver's own one may come from an HTTP `Date` header some firmwares write in local
        // time labelled GMT (an ABUS camera: "60 min off" beside an ONVIF clock 0.7 s off)
        let own: Vec<SetupFinding> = c.findings.iter().filter(|f| f.kind != FindingKind::ClockOffset).cloned().collect();
        findings = merge_findings(findings, own);
    }
    ProbeResult {
        reachable: true,
        auth_ok: true,
        identity,
        drivers: ok.iter().map(|(d, _)| *d).collect(),
        recommended: pick(EventSourceChoice::Auto, &offers),
        event_sources: offers,
        streams,
        snapshot: ok.iter().any(|(_, c)| c.snapshot_path.is_some()),
        clock_offset_ms: onvif_clock.or_else(|| ok.iter().find_map(|(_, c)| c.clock_offset_ms)),
        tls_pin: ok.iter().find_map(|(_, c)| c.tls_pin.clone()),
        findings,
        error: None,
        // the vendor API's first (it knows its own port settings), else ONVIF's stream URI
        rtsp_port: ok.iter().find_map(|(_, c)| c.rtsp_port),
    }
}

/// The findings rynas computes itself: a GOP longer than the pre-roll, a clock off by more
/// than [`CLOCK_WARN_MS`], no sub stream, and (when `offers` is known) no event source while
/// one is wanted.
pub fn generic_findings(streams: &[StreamInfo], offers: Option<&[EventSourceOffer]>, clock_offset_ms: Option<i64>, settings: &Settings) -> Vec<SetupFinding> {
    let finding = |kind, level| SetupFinding { kind, level, stream: None, value_ms: None, limit_ms: None, fixable: false };
    let mut out = Vec::new();
    let pre_ms = i64::from(settings.pre_s) * 1000;
    for s in streams {
        if let Some(g) = s.gop_ms.map(i64::from).filter(|g| pre_ms > 0 && *g > pre_ms) {
            out.push(SetupFinding { stream: Some(s.role), value_ms: Some(g), limit_ms: Some(pre_ms), ..finding(FindingKind::LongGop, FindingLevel::Warning) });
        }
    }
    if let Some(off) = clock_offset_ms.filter(|o| o.abs() > CLOCK_WARN_MS) {
        out.push(SetupFinding { value_ms: Some(off), limit_ms: Some(CLOCK_WARN_MS), ..finding(FindingKind::ClockOffset, FindingLevel::Warning) });
    }
    if !streams.is_empty() && !streams.iter().any(|s| s.role == StreamRole::Sub) {
        out.push(finding(FindingKind::NoSubStream, FindingLevel::Info));
    }
    if offers.is_some_and(|o| o.is_empty()) && settings.event_source != EventSourceChoice::None {
        out.push(finding(FindingKind::NoEventSource, FindingLevel::Error));
    }
    out
}

/// `a`, then the findings of `b` whose kind and stream `a` does not have.
pub fn merge_findings(mut a: Vec<SetupFinding>, b: Vec<SetupFinding>) -> Vec<SetupFinding> {
    for f in b {
        if !a.iter().any(|x| x.kind == f.kind && x.stream == f.stream) {
            a.push(f);
        }
    }
    a
}

fn error_rank(e: &DriverError) -> u8 {
    match e {
        DriverError::CertificateChanged { .. } => 0,
        DriverError::LockedOut => 1,
        DriverError::BadCredentials => 2,
        DriverError::NoCredentials => 3,
        DriverError::Protocol(_) => 4,
        DriverError::Unsupported(_) => 5,
        DriverError::Timeout => 6,
        DriverError::Unreachable(_) => 7,
        DriverError::NotImplemented(_) => 8,
    }
}

/// The most telling of the drivers' errors.
fn worst(errs: &[DriverError]) -> Option<&DriverError> {
    errs.iter().min_by_key(|e| error_rank(e))
}

/// Camera clock minus NAS clock from the `Date` of an unauthenticated `GET /` (1 s precision).
async fn http_date_offset(http: &HttpClient, target: &CameraTarget) -> Option<i64> {
    let before = now_ms();
    let a = http.send(target, HttpRequest::get(format!("{}/", target.http_base()), AuthMode::None)).await.ok()?;
    let after = now_ms();
    let cam = parse_http_date(a.date()?)?;
    Some(cam - (before / 2 + after / 2) as i64)
}

/// An HTTP date (`Sun, 06 Nov 1994 08:49:37 GMT`, RFC 9110 IMF-fixdate) as Unix ms.
pub fn parse_http_date(s: &str) -> Option<i64> {
    let (_, rest) = s.trim().split_once(", ")?;
    let mut p = rest.split_whitespace();
    let day: i64 = p.next()?.parse().ok()?;
    let mon = p.next()?;
    let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"].iter().position(|m| *m == mon)? as i64 + 1;
    let year: i64 = p.next()?.parse().ok()?;
    let mut hms = p.next()?.split(':').map(|x| x.parse::<i64>().ok());
    let (h, m, sec) = (hms.next()??, hms.next()??, hms.next()??);
    if p.next()? != "GMT" || !(1..=31).contains(&day) || !(1970..=9999).contains(&year) || !(0..24).contains(&h) || !(0..60).contains(&m) || !(0..=60).contains(&sec) {
        return None;
    }
    // days from civil (H. Hinnant)
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 86_400) + h * 3600 + m * 60 + sec) * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rynas_api_types::surveillance::EventKind;

    fn offer(d: EventDriver, kinds: &[EventKind]) -> EventSourceOffer {
        EventSourceOffer { driver: d, kinds: kinds.to_vec() }
    }

    fn stream(role: StreamRole, path: &str, gop: Option<u32>) -> StreamInfo {
        StreamInfo { role, url_path: path.into(), gop_ms: gop, ..Default::default() }
    }

    #[test]
    fn merges_vendor_first_and_recommends_the_best_source() {
        let onvif = Capabilities {
            identity: ProbedIdentity { vendor: "ABUS".into(), model: "TVIP".into(), firmware: String::new(), name: "Porch".into() },
            event_sources: vec![offer(EventDriver::OnvifPull, &[EventKind::Motion])],
            streams: vec![stream(StreamRole::Main, "/onvif/main", None), stream(StreamRole::Sub, "/onvif/sub", None)],
            clock_offset_ms: Some(300),
            ..Default::default()
        };
        let isapi = Capabilities {
            identity: ProbedIdentity { vendor: String::new(), model: "IPCS".into(), firmware: "5.5".into(), name: String::new() },
            event_sources: vec![offer(EventDriver::Isapi, &[EventKind::Pir, EventKind::Motion]), offer(EventDriver::OnvifPull, &[EventKind::Tamper])],
            streams: vec![stream(StreamRole::Main, "/Streaming/Channels/101", Some(4000))],
            snapshot_path: Some("/ISAPI/Streaming/channels/101/picture".into()),
            clock_offset_ms: Some(900),
            findings: vec![
                SetupFinding { kind: FindingKind::NotifyCenterOff, level: FindingLevel::Warning, stream: None, value_ms: None, limit_ms: None, fixable: false },
                // from a `Date` header in local time labelled GMT: not ONVIF's clock, dropped
                SetupFinding { kind: FindingKind::ClockOffset, level: FindingLevel::Info, stream: None, value_ms: Some(3_600_000), limit_ms: None, fixable: false },
            ],
            ..Default::default()
        };
        let r = merge(vec![(CameraDriver::Onvif, onvif), (CameraDriver::Isapi, isapi)]);
        assert_eq!(r.drivers, [CameraDriver::Isapi, CameraDriver::Onvif]);
        assert_eq!((r.identity.vendor.as_str(), r.identity.model.as_str(), r.identity.firmware.as_str(), r.identity.name.as_str()), ("ABUS", "IPCS", "5.5", "Porch"));
        assert_eq!(r.event_sources.iter().map(|o| o.driver).collect::<Vec<_>>(), [EventDriver::Isapi, EventDriver::OnvifPull]);
        assert_eq!(r.event_sources[1].kinds, [EventKind::Tamper, EventKind::Motion]);
        assert_eq!(r.recommended, EventDriver::Isapi);
        assert_eq!(r.streams.iter().map(|s| s.url_path.as_str()).collect::<Vec<_>>(), ["/Streaming/Channels/101", "/onvif/sub"]);
        assert_eq!((r.clock_offset_ms, r.snapshot, r.findings.len()), (Some(300), true, 1), "ONVIF's clock, measured pre-auth");
    }

    #[test]
    fn generic_findings_follow_the_settings() {
        let s = Settings::default();
        let f = generic_findings(&[stream(StreamRole::Main, "/m", Some(8000))], Some(&[]), Some(-1_740_000), &s);
        let kinds: Vec<_> = f.iter().map(|f| f.kind).collect();
        assert_eq!(kinds, [FindingKind::LongGop, FindingKind::ClockOffset, FindingKind::NoSubStream, FindingKind::NoEventSource]);
        assert_eq!((f[0].value_ms, f[0].limit_ms), (Some(8000), Some(5000)));
        // a 10 s pre-roll covers an 8 s GOP; no events wanted, no "no event source"
        let s = Settings { pre_s: 10, event_source: EventSourceChoice::None, ..Default::default() };
        let f = generic_findings(&[stream(StreamRole::Main, "/m", Some(8000)), stream(StreamRole::Sub, "/s", None)], Some(&[]), Some(500), &s);
        assert!(f.is_empty(), "{f:?}");
        // a driver's own finding is not repeated
        let mine = vec![SetupFinding { kind: FindingKind::ClockOffset, level: FindingLevel::Error, stream: None, value_ms: Some(1), limit_ms: None, fixable: true }];
        let m = merge_findings(mine, generic_findings(&[], None, Some(9000), &Settings::default()));
        assert_eq!((m.len(), m[0].level), (1, FindingLevel::Error));
    }

    #[tokio::test]
    async fn the_most_telling_error_wins_when_nothing_answers() {
        struct Failing(CameraDriver, DriverError);
        impl CameraProbe for Failing {
            fn driver(&self) -> CameraDriver {
                self.0
            }
            fn probe<'a>(&'a self, _: &'a HttpClient, _: &'a CameraTarget) -> crate::drivers::BoxFut<'a, Result<Capabilities, DriverError>> {
                Box::pin(async move { Err(self.1.clone()) })
            }
            fn snapshot<'a>(&'a self, _: &'a HttpClient, _: &'a CameraTarget) -> crate::drivers::BoxFut<'a, Result<Vec<u8>, DriverError>> {
                Box::pin(async move { Err(self.1.clone()) })
            }
            fn checks<'a>(&'a self, _: &'a HttpClient, _: &'a CameraTarget, _: &'a Settings) -> crate::drivers::BoxFut<'a, Result<Vec<SetupFinding>, DriverError>> {
                Box::pin(async move { Err(self.1.clone()) })
            }
        }
        let probes: Vec<Box<dyn CameraProbe>> =
            vec![Box::new(Failing(CameraDriver::Onvif, DriverError::Unreachable("x".into()))), Box::new(Failing(CameraDriver::Isapi, DriverError::BadCredentials))];
        let http = HttpClient::new().unwrap();
        let none = CameraDriver::None;
        let r = probe_with(&probes, &http, &CameraTarget::default(), None, &Settings::default(), none).await;
        assert!(r.reachable && !r.auth_ok && r.drivers.is_empty());
        assert_eq!(r.error.map(|e| e.code), Some(rynas_api_types::surveillance::CameraErrorCode::BadCredentials));
        // a known control protocol: its own error, not the worst of all
        let r = probe_with(&probes, &http, &CameraTarget::default(), None, &Settings::default(), CameraDriver::Onvif).await;
        assert_eq!(r.error.map(|e| e.code), Some(rynas_api_types::surveillance::CameraErrorCode::Unreachable));
        let r = probe_with(&probes, &http, &CameraTarget::default(), None, &Settings::default(), CameraDriver::Foscam).await;
        assert_eq!(r.error.map(|e| e.code), Some(rynas_api_types::surveillance::CameraErrorCode::BadCredentials), "no Foscam error: the worst");
        let r = probe_with(&probes, &http, &CameraTarget::default(), Some(CameraDriver::Onvif), &Settings::default(), none).await;
        assert!(!r.reachable);
        let r = probe_with(&probes, &http, &CameraTarget::default(), Some(CameraDriver::Foscam), &Settings::default(), none).await;
        assert_eq!(r.error.map(|e| e.code), Some(rynas_api_types::surveillance::CameraErrorCode::Unsupported));
    }

    #[test]
    fn http_dates() {
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"), Some(784_111_777_000));
        assert_eq!(parse_http_date("Sat, 13 Dec 2026 00:00:00 GMT"), Some(1_797_120_000_000));
        assert_eq!(parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(parse_http_date("06 Nov 1994 08:49:37 GMT"), None);
        assert_eq!(parse_http_date("Sun, 06 Nov 9223372036854775807 08:49:37 GMT"), None);
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 -8:49:37 GMT"), None);
        assert_eq!(parse_http_date("Sun, 06 Foo 1994 08:49:37 GMT"), None);
    }

    /// A TCP relay to the bench camera on `port`; the flag says whether any request carried `pwd=`.
    async fn tap(port: u16) -> (u16, std::sync::Arc<std::sync::atomic::AtomicBool>) {
        use std::sync::atomic::Ordering::SeqCst;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p = l.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let s = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut c, _)) = l.accept().await {
                let s = s.clone();
                tokio::spawn(async move {
                    let Ok(mut u) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await else { return };
                    let (mut cr, mut cw) = c.split();
                    let (mut ur, mut uw) = u.split();
                    let up = async {
                        let (mut buf, mut tail) = (vec![0u8; 16384], Vec::new());
                        loop {
                            let n = match cr.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => n,
                            };
                            tail.extend_from_slice(&buf[..n]);
                            if tail.windows(4).any(|w| w.eq_ignore_ascii_case(b"pwd=")) {
                                s.store(true, SeqCst);
                            }
                            let keep = tail.len().saturating_sub(3);
                            tail.drain(..keep);
                            if uw.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                        let _ = uw.shutdown().await;
                    };
                    let down = async {
                        let _ = tokio::io::copy(&mut ur, &mut cw).await;
                        let _ = cw.shutdown().await;
                    };
                    tokio::join!(up, down);
                });
            }
        });
        (p, seen)
    }

    /// The Foscam CGI (password in the query string) is asked only of a Foscam: probing the
    /// ISAPI and the ONVIF bench cameras, even with the Foscam protocol forced, sends no `pwd=`.
    #[tokio::test]
    async fn the_foscam_cgi_never_gets_another_brands_password() {
        use crate::drivers::http::testbench::{FakeCam, PASSWORD};
        use std::sync::atomic::Ordering::SeqCst;
        for (kind, only) in [("abus", None), ("onvif", None), ("abus", Some(CameraDriver::Foscam)), ("onvif", Some(CameraDriver::Foscam)), ("foscam", None)] {
            let Some(cam) = FakeCam::start(kind, &[]) else { return };
            let (port, seen) = tap(cam.port).await;
            let mut t = cam.target(Some(PASSWORD));
            t.address.http_port = port;
            let http = HttpClient::new().unwrap();
            let r = probe(&http, &t, only, &Settings::default()).await;
            if only.is_none() {
                assert!(!r.drivers.is_empty(), "{kind}: {r:?}");
            }
            assert_eq!(seen.load(SeqCst), kind == "foscam", "{kind} {only:?}: pwd= sent? drivers {:?}", r.drivers);
            if kind == "foscam" {
                assert!(r.drivers.contains(&CameraDriver::Foscam), "{r:?}");
            }
        }
    }
}
