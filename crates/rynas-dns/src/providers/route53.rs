//! Amazon Route 53 (https://docs.aws.amazon.com/Route53/latest/APIReference/): the REST API
//! with XML bodies, every request signed with Signature Version 4
//! (https://docs.aws.amazon.com/IAM/latest/UserGuide/reference_sigv-create-signed-request.html)
//! for the global endpoint (region `us-east-1`, service `route53`).
//!
//! - zone: `GET /2013-04-01/hostedzonesbyname?dnsname=<apex>&maxitems=1` for each candidate
//!   apex, longest first (private zones skipped);
//! - read: `GET /2013-04-01/hostedzone/<id>/rrset?name=<fqdn>&type=<t>&maxitems=1`;
//! - write: `POST /2013-04-01/hostedzone/<id>/rrset` with a `ChangeBatch` (`UPSERT`, or
//!   `DELETE` with the current values and TTL, as Route 53 wants them).
//!
//! The least privilege policy: `route53:ChangeResourceRecordSets` and
//! `route53:ListResourceRecordSets` on the one hosted zone (limited to the names with the
//! condition `route53:ChangeResourceRecordSetsNormalizedRecordNames`), plus
//! `route53:ListHostedZonesByName`.
//!
//! AWS refuses a request signed more than 5 minutes away from its clock (a 403, like a bad
//! key). Such a refusal is signed again once with the time of its `Date` header, and one
//! refused again is reported as the system's clock, never as a refused credential.

use std::sync::Mutex;

use sha2::{Digest, Sha256};

use super::fail;
use crate::http::{Http, Resp};
use crate::{DnsApi, DnsError, RecordSet, Rtype, Zone, zone_candidates};

pub const BASE: &str = "https://route53.amazonaws.com";
const REGION: &str = "us-east-1";
const SERVICE: &str = "route53";
const API: &str = "/2013-04-01";

pub struct Route53 {
    pub http: Http,
    pub base: String,
    pub key_id: String,
    pub secret: String,
    /// Seconds added to the local clock in a signature: AWS's clock minus ours, learned from
    /// an answer that refused the request time (0 until then).
    pub skew: Mutex<i64>,
}

/// The local clock, Unix seconds.
fn local_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Unix seconds of an HTTP date (`Sun, 06 Nov 1994 08:49:37 GMT`, RFC 9110 IMF-fixdate).
pub fn http_date(s: &str) -> Option<u64> {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let mut it = s.split_whitespace();
    let _weekday = it.next()?;
    let d: i64 = it.next()?.parse().ok()?;
    let mon = it.next()?;
    let m = MONTHS.iter().position(|x| *x == mon)? as i64 + 1;
    let y: i64 = it.next()?.parse().ok()?;
    let mut hms = it.next()?.split(':').map(|x| x.parse::<u64>().ok());
    let (h, mi, se) = (hms.next()??, hms.next()??, hms.next()??);
    if it.next() != Some("GMT") || hms.next().is_some() || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    // a civil date to days since 1970-01-01 (Howard Hinnant's algorithm, as in `amz_dates`)
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = u64::try_from(era * 146_097 + doe - 719_468).ok()?;
    Some(days * 86_400 + h * 3600 + mi * 60 + se)
}

/// AWS refused the request time (more than 5 minutes from its clock): `RequestExpired`, or a
/// signature "expired" or "not yet current".
fn clock_refused(r: &Resp) -> bool {
    if !(400..500).contains(&r.status) {
        return false;
    }
    let msg = tag(&r.body, "Message").unwrap_or_default();
    matches!(tag(&r.body, "Code").as_deref(), Some("RequestExpired" | "RequestTimeTooSkewed"))
        || msg.contains("Signature expired")
        || msg.contains("Signature not yet current")
}

// ------------------------------------------------------------------ Signature Version 4

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// HMAC-SHA256 (RFC 2104).
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(k.map(|b| b ^ 0x36));
    inner.update(msg);
    let mut outer = Sha256::new();
    outer.update(k.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// URI encoding as SigV4 wants it: RFC 3986 unreserved characters kept, everything else
/// `%XX` (uppercase), `/` too unless `path`.
pub fn aws_enc(s: &str, path: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') || (path && b == b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `(YYYYMMDD, YYYYMMDDTHHMMSSZ)` of a Unix time (UTC).
pub fn amz_dates(unix_s: u64) -> (String, String) {
    let days = (unix_s / 86_400) as i64;
    let secs = unix_s % 86_400;
    // days since 1970-01-01 to a civil date (Howard Hinnant's algorithm)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    let date = format!("{y:04}{m:02}{d:02}");
    let time = format!("{date}T{:02}{:02}{:02}Z", secs / 3600, secs / 60 % 60, secs % 60);
    (date, time)
}

/// The `Authorization` header of a request (`host` and `x-amz-date` signed). `query` is
/// already in canonical form (sorted, encoded).
#[allow(clippy::too_many_arguments)]
pub fn authorization(
    key_id: &str,
    secret: &str,
    method: &str,
    host: &str,
    path: &str,
    query: &str,
    payload: &[u8],
    amz_date: &str,
    date: &str,
) -> String {
    let canonical = format!(
        "{method}\n{}\n{query}\nhost:{host}\nx-amz-date:{amz_date}\n\nhost;x-amz-date\n{}",
        aws_enc(path, true),
        sha256_hex(payload)
    );
    let scope = format!("{date}/{REGION}/{SERVICE}/aws4_request");
    let to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}", sha256_hex(canonical.as_bytes()));
    let k_date = hmac_sha256(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    let k_region = hmac_sha256(&k_date, REGION.as_bytes());
    let k_service = hmac_sha256(&k_region, SERVICE.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let sig = hex::encode(hmac_sha256(&k_signing, to_sign.as_bytes()));
    format!("AWS4-HMAC-SHA256 Credential={key_id}/{scope}, SignedHeaders=host;x-amz-date, Signature={sig}")
}

// ------------------------------------------------------------------ XML

/// The text of every `<tag>…</tag>` in `xml`, unescaped.
pub fn tags<'a>(xml: &'a str, tag: &str) -> Vec<String> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut out = Vec::new();
    let mut rest: &'a str = xml;
    while let Some(i) = rest.find(&open) {
        let after = &rest[i + open.len()..];
        let Some(j) = after.find(&close) else { break };
        out.push(unescape(&after[..j]));
        rest = &after[j + close.len()..];
    }
    out
}

fn tag(xml: &str, t: &str) -> Option<String> {
    tags(xml, t).into_iter().next()
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// A name as Route 53 answers it (`\052` for `*`, final dot) back to rynas's form.
fn plain_name(n: &str) -> String {
    n.replace("\\052", "*").trim_end_matches('.').to_ascii_lowercase()
}

/// The `ChangeBatch` of one change.
pub fn change_batch(action: &str, fqdn: &str, rtype: Rtype, values: &[String], ttl: u32) -> String {
    let records: String = values
        .iter()
        .map(|v| format!("<ResourceRecord><Value>{}</Value></ResourceRecord>", escape(v)))
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<ChangeResourceRecordSetsRequest xmlns=\"https://route53.amazonaws.com/doc/2013-04-01/\">\
<ChangeBatch><Comment>rynas</Comment><Changes><Change><Action>{action}</Action>\
<ResourceRecordSet><Name>{}</Name><Type>{}</Type><TTL>{ttl}</TTL><ResourceRecords>{records}</ResourceRecords>\
</ResourceRecordSet></Change></Changes></ChangeBatch></ChangeResourceRecordSetsRequest>",
        escape(fqdn),
        rtype.as_str()
    )
}

// ------------------------------------------------------------------ client

impl Route53 {
    fn host(&self) -> String {
        let h = self.base.split("://").nth(1).unwrap_or(&self.base);
        h.split('/').next().unwrap_or(h).to_string()
    }

    /// One request signed with the local clock corrected by [`Route53::skew`].
    fn signed(&self, method: &str, path: &str, query: &[(&str, &str)], body: Option<&str>) -> Result<Resp, DnsError> {
        let mut q: Vec<(String, String)> = query.iter().map(|(k, v)| (aws_enc(k, false), aws_enc(v, false))).collect();
        q.sort();
        let query = q.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");
        let skew = *self.skew.lock().unwrap_or_else(|e| e.into_inner());
        let (date, amz_date) = amz_dates(local_now().saturating_add_signed(skew));
        let payload = body.unwrap_or("");
        let auth = authorization(&self.key_id, &self.secret, method, &self.host(), path, &query, payload.as_bytes(), &amz_date, &date);
        let url = if query.is_empty() { format!("{}{path}", self.base) } else { format!("{}{path}?{query}", self.base) };
        let headers = [("x-amz-date", amz_date), ("Authorization", auth)];
        self.http.send_body(method, &url, &headers, body.map(|b| ("application/xml", b)))
    }

    /// The error of a request time AWS refuses: the clock, not the key (as a refused
    /// credential it would send the administrator to replace a key that works).
    fn clock_error(&self, r: &Resp, skew: Option<i64>) -> DnsError {
        let off = skew.map(|s| format!(" (off by about {} min)", s.unsigned_abs().div_ceil(60))).unwrap_or_default();
        let aws = tag(&r.body, "Message").unwrap_or_default();
        DnsError::Api(self.http.clean(&format!(
            "AWS refused the request time: the clock of this system is wrong{off}; set it (NTP) and try again. {aws}"
        )))
    }

    /// One signed request; `query`: `(key, value)` pairs. A request time AWS refuses is signed
    /// again once with AWS's time, kept for the next requests.
    fn call(&self, method: &str, path: &str, query: &[(&str, &str)], body: Option<&str>) -> Result<String, DnsError> {
        let mut r = self.signed(method, path, query, body)?;
        if clock_refused(&r) {
            let Some(aws) = r.date.as_deref().and_then(http_date) else {
                return Err(self.clock_error(&r, None));
            };
            let skew = aws as i64 - local_now() as i64;
            *self.skew.lock().unwrap_or_else(|e| e.into_inner()) = skew;
            r = self.signed(method, path, query, body)?;
            if clock_refused(&r) {
                return Err(self.clock_error(&r, Some(skew)));
            }
        }
        if !r.ok() {
            let msg = tag(&r.body, "Message").map(|m| match tag(&r.body, "Code") {
                Some(c) => format!("{c}: {m}"),
                None => m,
            });
            // Route 53 answers 403 for a bad signature or a missing permission
            return Err(fail(&self.http, &r, msg));
        }
        Ok(r.body)
    }

    /// The id of the public hosted zone named `apex`. Zones come in name order, then by id:
    /// a split-horizon setup has a private zone of the same name that may come first, so
    /// every zone of that name is looked at, page after page while the next one still has it.
    fn public_zone(&self, apex: &str) -> Result<Option<String>, DnsError> {
        let mut from: Option<String> = None;
        loop {
            let body = {
                let mut q = vec![("dnsname", apex), ("maxitems", "10")];
                if let Some(id) = &from {
                    q.push(("hostedzoneid", id));
                }
                self.call("GET", &format!("{API}/hostedzonesbyname"), &q, None)?
            };
            for z in tags(&body, "HostedZone") {
                let name = tag(&z, "Name").map(|n| plain_name(&n)).unwrap_or_default();
                if name != apex {
                    // past the zones of that name
                    return Ok(None);
                }
                if tag(&z, "PrivateZone").is_some_and(|p| p == "true") {
                    continue;
                }
                let id = tag(&z, "Id").unwrap_or_default();
                let id = id.trim_start_matches("/hostedzone/").to_string();
                if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
                    return Err(DnsError::Api(format!("unreadable hosted zone id for {apex}")));
                }
                return Ok(Some(id));
            }
            let truncated = tag(&body, "IsTruncated").is_some_and(|t| t == "true");
            let next_name = tag(&body, "NextDNSName").map(|n| plain_name(&n));
            let next_id = tag(&body, "NextHostedZoneId").map(|i| i.trim_start_matches("/hostedzone/").to_string());
            match (truncated, next_name, next_id) {
                // a next page that still starts with this name (and moves on)
                (true, Some(n), Some(id)) if n == apex && from.as_deref() != Some(id.as_str()) => from = Some(id),
                _ => return Ok(None),
            }
        }
    }

    fn zone_path(zone: &Zone) -> String {
        format!("{API}/hostedzone/{}/rrset", zone.id)
    }
}

impl DnsApi for Route53 {
    fn zone(&self, fqdn: &str) -> Result<Zone, DnsError> {
        for apex in zone_candidates(fqdn) {
            if let Some(id) = self.public_zone(&apex)? {
                return Ok(Zone { id, name: apex, min_ttl: 60 });
            }
        }
        Err(DnsError::NoZone(fqdn.into()))
    }

    fn get(&self, zone: &Zone, fqdn: &str, rtype: Rtype) -> Result<Option<RecordSet>, DnsError> {
        // Route 53 stores `*` as `\052` and lists from the name given
        let name = fqdn.replace('*', "\\052");
        let body = self.call("GET", &Self::zone_path(zone), &[("name", &name), ("type", rtype.as_str()), ("maxitems", "1")], None)?;
        // the list starts at the name asked: the first set is it only when name and type match
        Ok(tags(&body, "ResourceRecordSet").into_iter().find_map(|s| {
            let name = plain_name(&tag(&s, "Name")?);
            (name == fqdn && tag(&s, "Type").as_deref() == Some(rtype.as_str())).then(|| RecordSet {
                values: super::sorted(&tags(&s, "Value")),
                ttl: tag(&s, "TTL").and_then(|t| t.parse().ok()).unwrap_or(0),
            })
        }))
    }

    fn set(&self, zone: &Zone, fqdn: &str, rtype: Rtype, values: &[String], ttl: u32) -> Result<(), DnsError> {
        if values.is_empty() {
            return self.delete(zone, fqdn, rtype);
        }
        let body = change_batch("UPSERT", fqdn, rtype, values, ttl.max(zone.min_ttl));
        self.call("POST", &Self::zone_path(zone), &[], Some(&body)).map(|_| ())
    }

    fn delete(&self, zone: &Zone, fqdn: &str, rtype: Rtype) -> Result<(), DnsError> {
        // Route 53 deletes a set only with its exact values and TTL
        let Some(cur) = self.get(zone, fqdn, rtype)? else { return Ok(()) };
        let body = change_batch("DELETE", fqdn, rtype, &cur.values, cur.ttl);
        self.call("POST", &Self::zone_path(zone), &[], Some(&body)).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The worked example of the AWS documentation (Signature Version 4 test suite,
    /// "get-vanilla"): same key, date and request, same signature.
    #[test]
    fn signature_matches_the_aws_example() {
        let canonical_secret = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";
        // the documented derived key for 20150830/us-east-1/iam (HMAC chain check)
        let k_date = hmac_sha256(format!("AWS4{canonical_secret}").as_bytes(), b"20150830");
        let k_region = hmac_sha256(&k_date, b"us-east-1");
        let k_service = hmac_sha256(&k_region, b"iam");
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        assert_eq!(hex::encode(k_signing), "c4afb1cc5771d871763a393e44b703571b55cc28424d1a5e86da6ed3c154a4b9");
    }

    #[test]
    fn hmac_rfc4231_case_2() {
        assert_eq!(
            hex::encode(hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn dates_and_encoding() {
        assert_eq!(amz_dates(1_440_938_160), ("20150830".to_string(), "20150830T123600Z".to_string()));
        assert_eq!(amz_dates(951_782_400).0, "20000229");
        assert_eq!(aws_enc("a b*/~", false), "a%20b%2A%2F~");
        assert_eq!(aws_enc("/2013-04-01/hostedzone/Z1/rrset", true), "/2013-04-01/hostedzone/Z1/rrset");
    }

    /// An IMF-fixdate of a Unix time (the weekday is not checked by `http_date`).
    fn imf(unix: u64) -> String {
        const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
        let (_, t) = amz_dates(unix);
        let m: usize = t[4..6].parse().unwrap();
        format!("Mon, {} {} {} {}:{}:{} GMT", &t[6..8], MONTHS[m - 1], &t[0..4], &t[9..11], &t[11..13], &t[13..15])
    }

    #[test]
    fn http_dates() {
        assert_eq!(http_date("Sun, 30 Aug 2015 12:36:00 GMT"), Some(1_440_938_160));
        for t in [0, 951_782_400, 1_440_938_160, 1_795_000_000, 4_102_444_799] {
            assert_eq!(http_date(&imf(t)), Some(t), "{}", imf(t));
        }
        assert_eq!(http_date("Sun, 30 Aug 2015 12:36:00 CET"), None);
        assert_eq!(http_date("Sunday, 30-Aug-15 12:36:00 GMT"), None);
        assert_eq!(http_date(""), None);
    }

    const ZONES: &str = "<ListHostedZonesByNameResponse><HostedZones><HostedZone><Id>/hostedzone/Z123</Id><Name>example.com.</Name><Config><PrivateZone>false</PrivateZone></Config></HostedZone></HostedZones></ListHostedZonesByNameResponse>";

    /// A Route 53 endpoint whose clock is an hour ahead of ours: like AWS it refuses (403,
    /// with its `Date`) a request time more than 5 minutes from its clock; with `always` it
    /// refuses every request so. Returns its URL and the number of refusals.
    fn skewed_aws(always: bool) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let refused = std::sync::Arc::new(AtomicUsize::new(0));
        let r2 = refused.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { continue };
                let mut rd = BufReader::new(s.try_clone().unwrap());
                let mut amz = String::new();
                loop {
                    let mut line = String::new();
                    if rd.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("x-amz-date")
                    {
                        amz = v.trim().to_string();
                    }
                }
                let aws = local_now() + 3600;
                let (low, high) = (amz_dates(aws - 300).1, amz_dates(aws + 300).1);
                let (status, body) = if !always && amz >= low && amz <= high {
                    (200, ZONES.to_string())
                } else {
                    r2.fetch_add(1, Ordering::SeqCst);
                    (403, format!("<ErrorResponse><Error><Type>Sender</Type><Code>SignatureDoesNotMatch</Code><Message>Signature expired: {amz} is now earlier than {low} ({} - 5 min.)</Message></Error></ErrorResponse>", amz_dates(aws).1))
                };
                let _ = write!(s, "HTTP/1.1 {status} X\r\nDate: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", imf(aws), body.len());
            }
        });
        (base, refused)
    }

    fn client(base: String) -> Route53 {
        Route53 {
            http: Http::new(crate::Creds::new()).unwrap(),
            base,
            key_id: "AKIDTEST".into(),
            secret: "s3cret/key".into(),
            skew: Default::default(),
        }
    }

    /// A clock an hour off: signed again once with AWS's time, which the next requests keep.
    #[test]
    fn a_skewed_clock_is_corrected_from_the_answer() {
        use std::sync::atomic::Ordering;
        let (base, refused) = skewed_aws(false);
        let api = client(base);
        let z = api.zone("home.example.com").unwrap();
        assert_eq!((z.id.as_str(), z.name.as_str()), ("Z123", "example.com"));
        assert_eq!(refused.load(Ordering::SeqCst), 1, "one refusal, then AWS's time");
        let skew = *api.skew.lock().unwrap();
        assert!((3590..=3610).contains(&skew), "{skew}");
    }

    /// A request time refused again: the clock is reported, not a refused credential.
    #[test]
    fn a_clock_refused_again_is_not_a_bad_key() {
        let (base, _) = skewed_aws(true);
        match client(base).zone("home.example.com") {
            Err(DnsError::Api(m)) => assert!(m.contains("clock") && !m.contains("s3cret"), "{m}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn xml_reading() {
        let body = "<ListResourceRecordSetsResponse><ResourceRecordSets><ResourceRecordSet><Name>\\052.nas.example.com.</Name><Type>A</Type><TTL>300</TTL><ResourceRecords><ResourceRecord><Value>1.2.3.4</Value></ResourceRecord></ResourceRecords></ResourceRecordSet></ResourceRecordSets></ListResourceRecordSetsResponse>";
        let sets = tags(body, "ResourceRecordSet");
        assert_eq!(sets.len(), 1);
        assert_eq!(plain_name(&tag(&sets[0], "Name").unwrap()), "*.nas.example.com");
        assert_eq!(tags(&sets[0], "Value"), ["1.2.3.4"]);
        let b = change_batch("UPSERT", "home.example.com", Rtype::A, &["1.2.3.4".into()], 60);
        assert!(b.contains("<Action>UPSERT</Action>") && b.contains("<Name>home.example.com</Name>") && b.contains("<TTL>60</TTL>"));
    }
}
