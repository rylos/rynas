//! The thin SOAP layer of the ONVIF client: envelopes, a small element tree read with quick-xml
//! (elements matched by local name, whatever the prefix; the namespace kept only to echo
//! WS-Addressing reference parameters), SOAP 1.2 / 1.1 faults and the `xs:dateTime` and HTTP
//! dates the cameras send.
//!
//! **Owner: work package B.**

use quick_xml::XmlVersion;
use quick_xml::events::{BytesStart, Event};

pub const NS_SOAP: &str = "http://www.w3.org/2003/05/soap-envelope";
pub const NS_DEVICE: &str = "http://www.onvif.org/ver10/device/wsdl";
pub const NS_MEDIA: &str = "http://www.onvif.org/ver10/media/wsdl";
pub const NS_EVENTS: &str = "http://www.onvif.org/ver10/events/wsdl";
pub const NS_SCHEMA: &str = "http://www.onvif.org/ver10/schema";
pub const NS_WSNT: &str = "http://docs.oasis-open.org/wsn/b-2";
pub const NS_WSA: &str = "http://www.w3.org/2005/08/addressing";
pub const NS_WSSE: &str = "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd";
pub const NS_WSU: &str = "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd";

/// Answers larger than this are refused before parsing (a camera answer is a few KiB).
pub const MAX_ANSWER: usize = 2 * 1024 * 1024;
const MAX_DEPTH: usize = 64;
const MAX_NODES: usize = 50_000;

/// One element: local name, namespace URI, attributes by local name, trimmed text, children.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Node {
    pub name: String,
    pub ns: String,
    pub attrs: Vec<(String, String)>,
    pub text: String,
    pub children: Vec<Node>,
}

impl Node {
    /// The first direct child with this local name.
    pub fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|c| c.name == name)
    }

    /// The direct children with this local name.
    pub fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Node> + 'a {
        self.children.iter().filter(move |c| c.name == name)
    }

    /// The first descendant (depth first, `self` excluded) with this local name.
    pub fn find(&self, name: &str) -> Option<&Node> {
        for c in &self.children {
            if c.name == name {
                return Some(c);
            }
            if let Some(n) = c.find(name) {
                return Some(n);
            }
        }
        None
    }

    /// Every descendant with this local name, in document order (not inside a match).
    pub fn find_all<'a>(&'a self, name: &str, out: &mut Vec<&'a Node>) {
        for c in &self.children {
            if c.name == name {
                out.push(c);
            } else {
                c.find_all(name, out);
            }
        }
    }

    /// Follows direct children by local name.
    pub fn path(&self, names: &[&str]) -> Option<&Node> {
        names.iter().try_fold(self, |n, name| n.child(name))
    }

    /// The text at a path of direct children, `None` when missing or empty.
    pub fn text_at(&self, names: &[&str]) -> Option<&str> {
        self.path(names).map(|n| n.text.as_str()).filter(|t| !t.is_empty())
    }

    /// An attribute by local name.
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    /// The element as XML, each element with its namespace declared on itself (prefix `rp`):
    /// how reference parameters are echoed in the headers of later requests.
    pub fn to_xml(&self, out: &mut String) {
        let tag = if self.ns.is_empty() { self.name.clone() } else { format!("rp:{}", self.name) };
        out.push('<');
        out.push_str(&tag);
        if !self.ns.is_empty() {
            out.push_str(&format!(" xmlns:rp=\"{}\"", esc(&self.ns)));
        }
        for (k, v) in &self.attrs {
            out.push_str(&format!(" {k}=\"{}\"", esc(v)));
        }
        out.push('>');
        out.push_str(&esc(&self.text));
        for c in &self.children {
            c.to_xml(out);
        }
        out.push_str(&format!("</{tag}>"));
    }
}

/// XML text and attribute escaping.
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

fn open(e: &BytesStart<'_>, scopes: &mut Vec<(String, String)>) -> Result<Node, String> {
    let mut attrs = Vec::new();
    for a in e.attributes() {
        let a = a.map_err(|e| format!("XML attribute: {e}"))?;
        let key = a.key.as_ref().to_string();
        let value = a.normalized_value(XmlVersion::Implicit1_0).map_err(|e| format!("XML attribute: {e}"))?.into_owned();
        if key == "xmlns" {
            scopes.push((String::new(), value));
        } else if let Some(p) = key.strip_prefix("xmlns:") {
            scopes.push((p.to_string(), value));
        } else {
            attrs.push((local(&key).to_string(), value));
        }
    }
    let qname = e.name().as_ref().to_string();
    let prefix = qname.split_once(':').map_or("", |(p, _)| p);
    let ns = scopes.iter().rev().find(|(p, _)| p == prefix).map(|(_, u)| u.clone()).unwrap_or_default();
    Ok(Node { name: local(&qname).to_string(), ns, attrs, text: String::new(), children: Vec::new() })
}

/// `prefix:name` → `name`.
pub fn local(qname: &str) -> &str {
    qname.rsplit_once(':').map_or(qname, |(_, l)| l)
}

/// Parses a document into its root element.
pub fn parse(xml: &str) -> Result<Node, String> {
    if xml.len() > MAX_ANSWER {
        return Err("answer too large".into());
    }
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut stack: Vec<(Node, usize)> = Vec::new();
    let mut scopes: Vec<(String, String)> = vec![("xml".into(), "http://www.w3.org/XML/1998/namespace".into())];
    let mut root: Option<Node> = None;
    let mut count = 0usize;
    fn attach(stack: &mut [(Node, usize)], root: &mut Option<Node>, n: Node) {
        match stack.last_mut() {
            Some((top, _)) => top.children.push(n),
            None => {
                if root.is_none() {
                    *root = Some(n);
                }
            }
        }
    }
    loop {
        let ev = reader.read_event().map_err(|e| format!("XML: {e}"))?;
        match ev {
            Event::Start(e) => {
                count += 1;
                if stack.len() >= MAX_DEPTH || count > MAX_NODES {
                    return Err("XML too deep or too large".into());
                }
                let before = scopes.len();
                let n = open(&e, &mut scopes)?;
                stack.push((n, before));
            }
            Event::Empty(e) => {
                count += 1;
                if count > MAX_NODES {
                    return Err("XML too large".into());
                }
                let before = scopes.len();
                let n = open(&e, &mut scopes)?;
                scopes.truncate(before);
                attach(&mut stack, &mut root, n);
            }
            Event::End(_) => {
                let (mut n, before) = stack.pop().ok_or("XML: unbalanced end tag")?;
                scopes.truncate(before);
                let t = n.text.trim();
                if t.len() != n.text.len() {
                    n.text = t.to_string();
                }
                attach(&mut stack, &mut root, n);
            }
            Event::Text(t) => {
                if let Some((top, _)) = stack.last_mut() {
                    top.text.push_str(&t.xml10_content());
                }
            }
            Event::CData(c) => {
                if let Some((top, _)) = stack.last_mut() {
                    top.text.push_str(&c.xml10_content());
                }
            }
            Event::GeneralRef(g) => {
                if let Some((top, _)) = stack.last_mut() {
                    if let Ok(Some(ch)) = g.resolve_char_ref() {
                        top.text.push(ch);
                    } else if let Some(v) = quick_xml::escape::resolve_predefined_entity(&g.xml10_content()) {
                        top.text.push_str(v);
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if !stack.is_empty() {
        return Err("XML: truncated document".into());
    }
    root.ok_or_else(|| "XML: no element".into())
}

/// A SOAP 1.2 envelope; `security` is the `<wsse:Security>` header, `headers` more header
/// elements (WS-Addressing), `body` the operation element.
pub fn envelope(security: Option<&str>, headers: &str, body: &str) -> String {
    let mut head = String::new();
    if security.is_some() || !headers.is_empty() {
        head.push_str("<s:Header>");
        head.push_str(security.unwrap_or(""));
        head.push_str(headers);
        head.push_str("</s:Header>");
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<s:Envelope xmlns:s=\"{NS_SOAP}\" xmlns:tds=\"{NS_DEVICE}\" xmlns:trt=\"{NS_MEDIA}\" \
         xmlns:tt=\"{NS_SCHEMA}\" xmlns:tev=\"{NS_EVENTS}\" xmlns:wsnt=\"{NS_WSNT}\" xmlns:wsa=\"{NS_WSA}\">{head}<s:Body>{body}</s:Body></s:Envelope>"
    )
}

/// WS-Addressing headers for the event service (some cameras route by them).
pub fn addressing(action: &str, to: &str, reference_parameters: &str) -> String {
    let id = message_id();
    format!(
        "<wsa:Action s:mustUnderstand=\"1\">{}</wsa:Action><wsa:MessageID>urn:uuid:{id}</wsa:MessageID><wsa:To s:mustUnderstand=\"1\">{}</wsa:To>{reference_parameters}",
        esc(action),
        esc(to)
    )
}

fn message_id() -> String {
    let mut b = [0u8; 16];
    let _ = getrandom::fill(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// A SOAP fault.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fault {
    pub code: String,
    /// Sub-codes, outermost first, prefixes removed.
    pub subcodes: Vec<String>,
    pub reason: String,
}

impl Fault {
    fn has(&self, needles: &[&str]) -> bool {
        let all = format!("{} {} {}", self.code, self.subcodes.join(" "), self.reason).to_ascii_lowercase();
        needles.iter().any(|n| all.contains(n))
    }

    /// The login was refused (WS-Security or ONVIF `ter:NotAuthorized`).
    pub fn is_auth(&self) -> bool {
        self.has(&["notauthorized", "failedauthentication", "invalidsecurity", "not authorized", "unauthorized", "failedcheck"])
    }

    /// The subscription is gone (expired, unsubscribed, camera rebooted).
    pub fn is_unknown_resource(&self) -> bool {
        self.has(&["resourceunknown", "unknown or expired", "invalidsubscription", "unknownsubscription", "subscription not exist", "no such subscription"])
    }

    /// The camera does not offer the operation.
    pub fn is_unsupported(&self) -> bool {
        self.has(&["actionnotsupported", "notsupported", "not supported", "actionnotsupportedfault", "unsupported"])
    }

    /// For error messages (no credentials ever: the request's token is not echoed here).
    pub fn describe(&self) -> String {
        let sub = self.subcodes.last().map(String::as_str).unwrap_or(self.code.as_str());
        let reason: String = self.reason.chars().take(200).collect();
        if reason.is_empty() { format!("SOAP fault {sub}") } else { format!("SOAP fault {sub}: {reason}") }
    }
}

/// The fault in a `Body`, SOAP 1.2 (`Code/Value`, `Subcode`, `Reason/Text`) or 1.1
/// (`faultcode`, `faultstring`).
pub fn fault(body: &Node) -> Option<Fault> {
    let f = body.child("Fault")?;
    let mut out = Fault::default();
    if let Some(code) = f.child("Code") {
        out.code = local(code.text_at(&["Value"]).unwrap_or("")).to_string();
        let mut sub = code.child("Subcode");
        while let Some(s) = sub {
            if let Some(v) = s.text_at(&["Value"]) {
                out.subcodes.push(local(v).to_string());
            }
            sub = s.child("Subcode");
        }
        out.reason = f.child("Reason").and_then(|r| r.child("Text")).map(|t| t.text.clone()).unwrap_or_default();
    } else {
        out.code = local(f.text_at(&["faultcode"]).unwrap_or("")).to_string();
        out.reason = f.text_at(&["faultstring"]).unwrap_or("").to_string();
    }
    Some(out)
}

// --- dates -------------------------------------------------------------------------------------

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Unix ms of a UTC calendar time; `None` when a field is out of range.
pub fn utc_ms(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> Option<i64> {
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || !(0..=23).contains(&h) || !(0..=59).contains(&mi) || !(0..=60).contains(&s) {
        return None;
    }
    Some(((days_from_civil(y, mo, d) * 24 + h) * 60 + mi) * 60_000 + s * 1000)
}

/// `xs:dateTime` (`2026-12-13T18:47:05Z`, fractions, `±hh:mm`; no zone = UTC) → Unix ms.
pub fn parse_datetime(s: &str) -> Option<i64> {
    let s = s.trim();
    let (date, time) = s.split_once(['T', 't', ' '])?;
    let mut dp = date.splitn(3, '-');
    let (y, mo, d) = (dp.next()?.parse().ok()?, dp.next()?.parse().ok()?, dp.next()?.parse().ok()?);
    let (clock, zone_ms) = match time.find(['Z', 'z', '+', '-']) {
        Some(i) => {
            let z = &time[i..];
            let off = if z.eq_ignore_ascii_case("z") {
                0
            } else {
                let sign = if z.starts_with('-') { -1 } else { 1 };
                let (zh, zm) = z[1..].split_once(':').unwrap_or((&z[1..], "0"));
                sign * (zh.parse::<i64>().ok()? * 60 + zm.parse::<i64>().ok()?) * 60_000
            };
            (&time[..i], off)
        }
        None => (time, 0),
    };
    let mut cp = clock.splitn(3, ':');
    let (h, mi) = (cp.next()?.parse().ok()?, cp.next()?.parse().ok()?);
    let sec = cp.next().unwrap_or("0");
    let (whole, frac) = sec.split_once('.').unwrap_or((sec, ""));
    let mut ms = utc_ms(y, mo, d, h, mi, whole.parse().ok()?)?;
    if !frac.is_empty() {
        let digits: String = frac.chars().take(3).collect();
        let v: i64 = digits.parse().ok()?;
        ms += v * 10i64.pow(3 - digits.len() as u32);
    }
    Some(ms - zone_ms)
}

/// Unix ms → `2026-12-13T18:47:05Z` (whole seconds: what every camera accepts).
pub fn format_datetime(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// An HTTP `Date` header (`Sun, 13 Dec 2026 18:47:05 GMT`) → Unix ms.
pub fn parse_http_date(s: &str) -> Option<i64> {
    let parts: Vec<&str> = s.split_whitespace().collect();
    let [_, d, mon, y, hms, ..] = parts.as_slice() else { return None };
    const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    let mo = MONTHS.iter().position(|m| mon.to_ascii_lowercase().starts_with(m))? as i64 + 1;
    let mut t = hms.splitn(3, ':');
    utc_ms(y.parse().ok()?, mo, d.parse().ok()?, t.next()?.parse().ok()?, t.next()?.parse().ok()?, t.next()?.parse().ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elements_by_local_name_with_entities_and_namespaces() {
        let x = r#"<?xml version="1.0"?><s:Envelope xmlns:s="urn:s" xmlns:a="urn:a"><s:Body><a:X k="v&amp;w"> t &lt;1&#65; <![CDATA[c]]></a:X><Y xmlns="urn:y"/></s:Body></s:Envelope>"#;
        let r = parse(x).unwrap();
        assert_eq!(r.name, "Envelope");
        let x = r.path(&["Body", "X"]).unwrap();
        assert_eq!((x.ns.as_str(), x.text.as_str(), x.attr("k")), ("urn:a", "t <1A c", Some("v&w")));
        assert_eq!(r.find("Y").unwrap().ns, "urn:y");
        let mut s = String::new();
        x.to_xml(&mut s);
        assert_eq!(s, r#"<rp:X xmlns:rp="urn:a" k="v&amp;w">t &lt;1A c</rp:X>"#);
        assert!(parse("<a><b></a>").is_err());
        assert!(parse("<a><b>").is_err());
        assert!(parse(&"<a>".repeat(100)).is_err());
    }

    #[test]
    fn faults_soap12_and_11() {
        let r = parse(r#"<s:Envelope xmlns:s="x"><s:Body><s:Fault><s:Code><s:Value>s:Sender</s:Value><s:Subcode><s:Value>ter:NotAuthorized</s:Value></s:Subcode></s:Code><s:Reason><s:Text xml:lang="en">Sender not Authorized</s:Text></s:Reason></s:Fault></s:Body></s:Envelope>"#).unwrap();
        let f = fault(r.child("Body").unwrap()).unwrap();
        assert_eq!((f.code.as_str(), f.subcodes.as_slice()), ("Sender", &["NotAuthorized".to_string()][..]));
        assert!(f.is_auth() && !f.is_unknown_resource());
        assert_eq!(f.describe(), "SOAP fault NotAuthorized: Sender not Authorized");
        let r = parse("<E><Body><Fault><faultcode>wsrf-rw:ResourceUnknownFault</faultcode><faultstring>gone</faultstring></Fault></Body></E>").unwrap();
        assert!(fault(r.child("Body").unwrap()).unwrap().is_unknown_resource());
        assert!(fault(&parse("<Body><X/></Body>").unwrap()).is_none());
    }

    #[test]
    fn dates() {
        let t = parse_datetime("2026-12-13T18:47:05Z").unwrap();
        assert_eq!(t, 1_797_187_625_000);
        assert_eq!(format_datetime(t), "2026-12-13T18:47:05Z");
        assert_eq!(parse_datetime("2026-12-13T19:47:05.25+01:00"), Some(t + 250));
        assert_eq!(parse_datetime("2026-12-13T18:47:05"), Some(t));
        assert_eq!(parse_http_date("Sun, 13 Dec 2026 18:47:05 GMT"), Some(t));
        assert_eq!(utc_ms(1970, 1, 1, 0, 0, 0), Some(0));
        assert_eq!(format_datetime(951_782_400_000), "2000-02-29T00:00:00Z");
        assert!(parse_datetime("garbage").is_none());
    }

    #[test]
    fn envelopes_escape_and_declare() {
        let e = envelope(Some("<S/>"), &addressing("act", "http://h/p?a&b", ""), "<tds:GetDeviceInformation/>");
        let r = parse(&e).unwrap();
        assert_eq!(r.path(&["Header", "To"]).unwrap().text, "http://h/p?a&b");
        assert_eq!(r.path(&["Body", "GetDeviceInformation"]).unwrap().ns, NS_DEVICE);
        assert_eq!(esc(r#"<a&"'>"#), "&lt;a&amp;&quot;&apos;&gt;");
    }
}
