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
}
