//! What a photo's XMP says (M3, D-PH-META): its rating (`xmp:Rating`) and description
//! (`dc:description`), written by photo editors and other photo apps, from a sidecar next to
//! the file (`IMG_1.jpg.xmp` or `IMG_1.xmp`, as editors name them; it wins) or from the XMP
//! packet inside a JPEG (APP1). A few keys are looked for in the text, not a whole XML parser:
//! the packet is small and only these two values are wanted. Anything odd is left out.

/// The XMP namespace header of a JPEG's APP1 segment.
const APP1_XMP: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
/// Largest XMP read (a sidecar, a packet).
pub const MAX_XMP: usize = 1 << 20;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Xmp {
    /// 1 to 5 (0 and "rejected", -1, are no rating).
    pub rating: Option<u8>,
    pub description: Option<String>,
}

impl Xmp {
    pub fn is_empty(&self) -> bool {
        self.rating.is_none() && self.description.is_none()
    }
}

/// XML's entities and character references undone.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest.find(';').filter(|e| *e <= 10) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let ent = &rest[1..end];
        let ch = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => ent
                .strip_prefix("#x")
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| ent.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The value of attribute `name="…"` (or `'…'`) anywhere in `text`.
fn attr<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let mut from = 0;
    while let Some(i) = text[from..].find(name) {
        let at = from + i;
        let after = text[at + name.len()..].trim_start();
        // a whole name: not the end of a longer one
        let whole = at == 0 || text[..at].ends_with(|c: char| c.is_whitespace());
        if whole && let Some(v) = after.strip_prefix('=') {
            let v = v.trim_start();
            let q = v.chars().next()?;
            if q == '"' || q == '\'' {
                return v[1..].find(q).map(|e| &v[1..1 + e]);
            }
        }
        from = at + name.len();
    }
    None
}

/// The text of the first `<name …>…</name>` element.
fn element<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}");
    let i = text.find(&open)?;
    let rest = &text[i + open.len()..];
    // `<xmp:Rating>` or `<xmp:Rating attr>`, not `<xmp:RatingPercent>`
    if !rest.starts_with(['>', ' ', '\t', '\n', '\r']) {
        return None;
    }
    let body = &rest[rest.find('>')? + 1..];
    Some(&body[..body.find(&format!("</{name}>"))?])
}

/// Rating and description of an XMP packet.
pub fn parse(text: &str) -> Xmp {
    let rating = attr(text, "xmp:Rating")
        .or_else(|| element(text, "xmp:Rating"))
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|r| (1.0..=5.0).contains(r))
        .map(|r| r.round() as u8);
    // dc:description is a language alternative: the first entry (x-default comes first)
    let description = element(text, "dc:description")
        .and_then(|d| element(d, "rdf:li").or(Some(d)).filter(|v| !v.contains('<')))
        .map(|v| unescape(v.trim()))
        .filter(|v| !v.is_empty())
        .map(|v| v.chars().take(rynas_api_types::photos::DESCRIPTION_MAX).collect());
    Xmp { rating, description }
}

/// The XMP packet inside a JPEG's first bytes (its APP1 segments come before the image data).
pub fn from_jpeg(head: &[u8]) -> Option<&str> {
    if !head.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut i = 2;
    while i + 4 <= head.len() {
        if head[i] != 0xFF {
            return None;
        }
        let marker = head[i + 1];
        // start of scan, end of image: no metadata after these
        if marker == 0xDA || marker == 0xD9 {
            return None;
        }
        let len = usize::from(u16::from_be_bytes([head[i + 2], head[i + 3]]));
        if len < 2 {
            return None;
        }
        let body = head.get(i + 4..i + 2 + len)?;
        if marker == 0xE1 && body.starts_with(APP1_XMP) {
            return std::str::from_utf8(&body[APP1_XMP.len()..]).ok();
        }
        i += 2 + len;
    }
    None
}

/// The sidecars an editor may have written for `rel`, most specific first.
pub fn sidecars(rel: &str) -> Vec<String> {
    let mut out = vec![format!("{rel}.xmp"), format!("{rel}.XMP")];
    let name_at = rel.rfind('/').map_or(0, |i| i + 1);
    if let Some(dot) = rel[name_at..].rfind('.').map(|d| name_at + d)
        && dot > name_at
    {
        out.push(format!("{}.xmp", &rel[..dot]));
        out.push(format!("{}.XMP", &rel[..dot]));
    }
    out
}

/// What Photos writes into a sidecar (the photo's values with the user's edits): read by photo
/// editors and other photo apps, and by Photos itself when the index is made again.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Values {
    /// 1 to 5; none or 0 writes no rating.
    pub rating: Option<u8>,
    pub description: Option<String>,
    /// When it was taken: UTC seconds and the zone in minutes (without a zone the seconds are the
    /// local time, written without an offset).
    pub taken: Option<(i64, Option<i32>)>,
    pub gps: Option<(f64, f64)>,
}

/// How a sidecar Photos made says so (`x:xmptk`).
pub const TOOLKIT: &str = "x:xmptk=\"rynas Photos\"";

/// The properties Photos writes: rating, description, date and place.
pub const RATING: &[&str] = &["xmp:Rating"];
pub const DESCRIPTION: &[&str] = &["dc:description"];
pub const TAKEN: &[&str] = &["exif:DateTimeOriginal", "photoshop:DateCreated"];
pub const PLACE: &[&str] = &["exif:GPSLatitude", "exif:GPSLongitude"];

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// `2024-07-07T15:30:00+02:00` (or without an offset).
fn xmp_date(secs: i64, tz: Option<i32>) -> String {
    let local = secs + i64::from(tz.unwrap_or(0)) * 60;
    let (days, rem) = (local.div_euclid(86_400), local.rem_euclid(86_400));
    // civil date from days since 1970-01-01 (Howard Hinnant's algorithm)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    let base = format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}", rem / 3600, rem / 60 % 60, rem % 60);
    match tz {
        Some(z) => format!("{base}{}{:02}:{:02}", if z < 0 { '-' } else { '+' }, z.abs() / 60, z.abs() % 60),
        None => base,
    }
}

/// `45,27.852000N`: the EXIF schema's degrees and decimal minutes.
fn xmp_gps(v: f64, pos: char, neg: char) -> String {
    let a = v.abs();
    format!("{},{:.6}{}", a.trunc() as i64, a.fract() * 60.0, if v < 0.0 { neg } else { pos })
}

/// `text` without property `name`: as an attribute (`name="…"`) and as an element (`<name>…</name>`,
/// `<name/>`).
fn without(text: &str, name: &str) -> String {
    let mut s = text.to_string();
    // attributes
    let mut from = 0;
    while let Some(i) = s[from..].find(name).map(|i| from + i) {
        let whole = i > 0 && s[..i].ends_with(|c: char| c.is_whitespace()) && !s[..i].trim_end().ends_with('<');
        let after = &s[i + name.len()..];
        let eq = after.trim_start();
        if whole && let Some(v) = eq.strip_prefix('=') {
            let v = v.trim_start();
            if let Some(q) = v.chars().next().filter(|q| *q == '"' || *q == '\'')
                && let Some(end) = v[1..].find(q)
            {
                let value_at = s.len() - v.len();
                let start = s[..i].trim_end().len();
                s.replace_range(start..value_at + 1 + end + 1, "");
                from = start;
                continue;
            }
        }
        from = i + name.len();
    }
    // elements
    let open = format!("<{name}");
    let close = format!("</{name}>");
    let mut from = 0;
    while let Some(i) = s[from..].find(&open).map(|i| from + i) {
        let rest = &s[i + open.len()..];
        if !rest.starts_with(['>', ' ', '\t', '\n', '\r', '/']) {
            from = i + open.len();
            continue;
        }
        let Some(gt) = rest.find('>') else { break };
        let end = if rest[..gt].ends_with('/') {
            i + open.len() + gt + 1
        } else {
            match s[i..].find(&close) {
                Some(c) => i + c + close.len(),
                None => break,
            }
        };
        // with the blank line it leaves
        let start = s[..i].trim_end_matches([' ', '\t']).len();
        s.replace_range(start..end, "");
        from = start;
    }
    s
}

/// `text` without the description Photos put in an editor's sidecar before (it declares the
/// `rynas` namespace), so that edits replace it instead of piling up.
fn without_our_block(text: &str) -> String {
    let mut s = text.to_string();
    let mut from = 0;
    while let Some(i) = s[from..].find("<rdf:Description").map(|i| from + i) {
        let Some(gt) = s[i..].find('>').map(|g| i + g) else { break };
        if !s[i..gt].contains("xmlns:rynas=") {
            from = gt;
            continue;
        }
        let end = if s[..gt].ends_with('/') {
            gt + 1
        } else {
            match s[gt..].find("</rdf:Description>") {
                Some(c) => gt + c + "</rdf:Description>".len(),
                None => break,
            }
        };
        // with the line it stood on
        let start = s[..i].trim_end_matches([' ', '\t']).len();
        let end = if s[end..].starts_with('\n') { end + 1 } else { end };
        s.replace_range(start..end, "");
        from = start;
    }
    s
}

/// Photos' own description, with the values of `v`.
fn block(v: &Values) -> String {
    let mut attrs = String::new();
    if let Some(r) = v.rating.filter(|r| (1..=5).contains(r)) {
        attrs.push_str(&format!("\n   xmp:Rating=\"{r}\""));
    }
    if let Some((secs, tz)) = v.taken {
        let d = xmp_date(secs, tz);
        attrs.push_str(&format!("\n   exif:DateTimeOriginal=\"{d}\"\n   photoshop:DateCreated=\"{d}\""));
    }
    if let Some((lat, lon)) = v.gps {
        attrs.push_str(&format!("\n   exif:GPSLatitude=\"{}\"\n   exif:GPSLongitude=\"{}\"", xmp_gps(lat, 'N', 'S'), xmp_gps(lon, 'E', 'W')));
    }
    let desc = v.description.as_deref().map(str::trim).filter(|d| !d.is_empty()).map(|d| {
        format!("\n   <dc:description>\n    <rdf:Alt>\n     <rdf:li xml:lang=\"x-default\">{}</rdf:li>\n    </rdf:Alt>\n   </dc:description>", escape(d))
    });
    let ns = "xmlns:rynas=\"https://github.com/rylos/rynas/ns/photos/1.0/\"\n   xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\"\n   xmlns:dc=\"http://purl.org/dc/elements/1.1/\"\n   xmlns:exif=\"http://ns.adobe.com/exif/1.0/\"\n   xmlns:photoshop=\"http://ns.adobe.com/photoshop/1.0/\"";
    match desc {
        Some(d) => format!("  <rdf:Description rdf:about=\"\"\n   {ns}{attrs}>{d}\n  </rdf:Description>\n"),
        None => format!("  <rdf:Description rdf:about=\"\"\n   {ns}{attrs}/>\n"),
    }
}

/// The sidecar to write: `existing` (an editor's, kept whole but for the properties Photos
/// writes) with Photos' values in a description of their own, or a new one. `None` when
/// `existing` is not an XMP packet Photos can place them in.
pub fn write(existing: Option<&str>, v: &Values) -> Option<String> {
    // one Photos made: written again from the start
    match existing.filter(|t| !t.contains(TOOLKIT)) {
        Some(text) => merge(text, v, &[RATING, DESCRIPTION, TAKEN, PLACE]),
        None => Some(format!(
            "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n<x:xmpmeta xmlns:x=\"adobe:ns:meta/\" {TOOLKIT}>\n <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n{} </rdf:RDF>\n</x:xmpmeta>\n<?xpacket end=\"w\"?>\n",
            block(v)
        )),
    }
}

/// An editor's sidecar with the values of `v` in place of its own `props`, and the rest as the
/// editor wrote it. `None` when `text` is not an XMP packet Photos can place them in.
pub fn merge(text: &str, v: &Values, props: &[&[&str]]) -> Option<String> {
    let mut s = without_our_block(text);
    for n in props.iter().copied().flatten() {
        s = without(&s, n);
    }
    let at = s.rfind("</rdf:RDF>")?;
    s.insert_str(at, &block(v));
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIGHTROOM: &str = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
 <rdf:Description rdf:about="" xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmlns:dc="http://purl.org/dc/elements/1.1/"
   xmp:Rating="4" xmp:RatingPercent="80">
  <dc:description><rdf:Alt><rdf:li xml:lang="x-default">Tramonto a Cala Gonone &amp; amici &#x2600;</rdf:li><rdf:li xml:lang="it">Altro</rdf:li></rdf:Alt></dc:description>
 </rdf:Description></rdf:RDF></x:xmpmeta>"#;

    #[test]
    fn rating_and_description() {
        let x = parse(LIGHTROOM);
        assert_eq!(x.rating, Some(4));
        assert_eq!(x.description.as_deref(), Some("Tramonto a Cala Gonone & amici ☀"));
        // the element form, a rejected photo, no rating
        assert_eq!(parse("<xmp:Rating>5</xmp:Rating>").rating, Some(5));
        assert_eq!(parse(r#"xmp:Rating="-1""#).rating, None);
        assert_eq!(parse(r#"xmp:Rating="0""#).rating, None);
        assert_eq!(parse(r#"<xmp:RatingPercent>80</xmp:RatingPercent>"#).rating, None);
        assert_eq!(parse(r#"x xmp:RatingPercent="80""#).rating, None);
        assert!(parse("").is_empty());
        assert_eq!(parse("<dc:description><rdf:Alt><rdf:li xml:lang=\"x-default\"></rdf:li></rdf:Alt></dc:description>").description, None);
        assert_eq!(unescape("a &unknown; b &amp c"), "a &unknown; b &amp c");
    }

    #[test]
    fn packet_inside_a_jpeg() {
        let mut j = vec![0xFF, 0xD8];
        // an EXIF APP1 first, then the XMP one
        let exif = b"Exif\0\0MM";
        j.extend([0xFF, 0xE1]);
        j.extend(((exif.len() + 2) as u16).to_be_bytes());
        j.extend(exif);
        let mut body = APP1_XMP.to_vec();
        body.extend(LIGHTROOM.as_bytes());
        j.extend([0xFF, 0xE1]);
        j.extend(((body.len() + 2) as u16).to_be_bytes());
        j.extend(&body);
        j.extend([0xFF, 0xDA, 0, 2]);
        assert_eq!(from_jpeg(&j).map(parse).and_then(|x| x.rating), Some(4));
        // cut short, or not a JPEG
        assert_eq!(from_jpeg(&j[..20]), None);
        assert_eq!(from_jpeg(b"\x89PNG"), None);
    }

    #[test]
    fn sidecar_names() {
        assert_eq!(sidecars("2024/IMG_1.CR2"), ["2024/IMG_1.CR2.xmp", "2024/IMG_1.CR2.XMP", "2024/IMG_1.xmp", "2024/IMG_1.XMP"]);
        assert_eq!(sidecars("a.b/noext"), ["a.b/noext.xmp", "a.b/noext.XMP"]);
    }

    #[test]
    fn sidecars_written_and_read_back() {
        let v = Values {
            rating: Some(5),
            description: Some("Cena <da> \"Gigi\" & co".into()),
            // 2024-07-07 13:30 UTC, in Rome (+02:00)
            taken: Some((1_720_359_000, Some(120))),
            gps: Some((45.4642, -9.19)),
        };
        let new = write(None, &v).unwrap();
        let x = parse(&new);
        assert_eq!((x.rating, x.description.as_deref()), (Some(5), Some("Cena <da> \"Gigi\" & co")));
        assert!(new.contains("exif:DateTimeOriginal=\"2024-07-07T15:30:00+02:00\""), "{new}");
        assert!(new.contains("exif:GPSLatitude=\"45,27.852000N\"") && new.contains("exif:GPSLongitude=\"9,11.400000W\""), "{new}");
        // an editor's sidecar: its own values replaced, everything else kept
        let ed = write(Some(LIGHTROOM), &Values { rating: Some(2), description: None, taken: None, gps: None }).unwrap();
        let x = parse(&ed);
        assert_eq!((x.rating, x.description), (Some(2), None));
        assert!(ed.contains("xmp:RatingPercent=\"80\""), "a property Photos does not write stays: {ed}");
        assert_eq!(ed.matches("xmp:Rating=").count(), 1, "{ed}");
        // edited again: Photos' description replaced, not added
        let again = write(Some(&ed), &Values { rating: Some(3), ..Default::default() }).unwrap();
        assert_eq!((again.matches("xmlns:rynas=").count(), again.matches("<rdf:Description").count()), (1, 2), "{again}");
        assert_eq!(parse(&again).rating, Some(3));
        // only what was edited is replaced: a rating does not touch the editor's description
        let one = merge(LIGHTROOM, &Values { rating: Some(1), ..Default::default() }, &[RATING]).unwrap();
        assert_eq!(parse(&one), Xmp { rating: Some(1), description: parse(LIGHTROOM).description }, "{one}");
        // one Photos made: written again from the start
        assert_eq!(write(Some(&new), &v), write(None, &v));
        // no rating, no date: only the namespaces
        let empty = write(None, &Values::default()).unwrap();
        assert_eq!(parse(&empty), Xmp::default());
        // not an XMP packet: nothing written over it
        assert_eq!(write(Some("hello"), &v), None);
        // a date without a zone, and before 1970
        assert_eq!(xmp_date(0, None), "1970-01-01T00:00:00");
        assert_eq!(xmp_date(-86_400, Some(-300)), "1969-12-30T19:00:00-05:00");
    }
}
