//! Public links (M4, D-PH-LINK): an album shown to whoever has the link's key, without signing
//! in, with what the album's owner reads now. The owner makes and removes them; a link may have
//! a password (argon2), an end, downloads allowed or not, and the location shown or not (not by
//! default: no coordinates or place names in the answers, the GPS of downloaded originals and
//! clips sent as zeros, pictures whose GPS cannot be blanked downloaded as their preview, such
//! videos as their converted copy).
//!
//! rynas-web serves the page (`/s/<key>`) and forwards `/api/v1/public/photos/<key>/…` here
//! without a user ([`crate::server`]); every asset asked for must belong to the link's album.
//! A password opens the link for seven days through a cookie whose token is
//! `<end>.<blake3 keyed MAC of key, end and password hash>` (a new password closes it again).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine;
use rusqlite::{Connection, OptionalExtension, params};
use rynas_api_types::photos::{MAX_LINKS, PublicInfo, SHARE_PASSWORD_MIN, ShareLink, ShareLinkCreate, ShareLinks};

use crate::albums::Refused;

/// How long a password opens a link.
pub const UNLOCK_SECS: i64 = 7 * 86_400;
/// Wrong passwords allowed per link before it waits.
const TRIES: u32 = 5;
const TRIES_WINDOW: Duration = Duration::from_secs(60);

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
}

/// A link's key: 128 random bits, URL-safe.
fn new_key() -> Result<String, String> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| e.to_string())?;
    Ok(b64().encode(b))
}

/// A key as made by [`new_key`] (22 URL-safe characters).
pub fn valid_key(key: &str) -> bool {
    key.len() == 22 && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The links' MAC key, made once and kept in the index.
fn secret(c: &Connection) -> Result<[u8; 32], String> {
    let found: Option<String> = c.query_row("SELECT value FROM meta WHERE key = 'share_secret'", [], |r| r.get(0)).optional().map_err(|e| e.to_string())?;
    if let Some(s) = found
        && let Ok(v) = b64().decode(s)
        && let Ok(k) = <[u8; 32]>::try_from(v.as_slice())
    {
        return Ok(k);
    }
    let mut k = [0u8; 32];
    getrandom::fill(&mut k).map_err(|e| e.to_string())?;
    c.execute("INSERT OR REPLACE INTO meta (key, value) VALUES ('share_secret', ?1)", params![b64().encode(k)]).map_err(|e| e.to_string())?;
    Ok(k)
}

/// A link as stored.
#[derive(Debug, Clone)]
pub struct Link {
    pub key: String,
    pub album: i64,
    pub owner: String,
    pub name: String,
    pub created: i64,
    pub expires: Option<i64>,
    pass_hash: Option<String>,
    pub allow_download: bool,
    pub show_location: bool,
}

impl Link {
    fn api(&self) -> ShareLink {
        ShareLink {
            key: self.key.clone(),
            created: self.created,
            expires: self.expires,
            has_password: self.pass_hash.is_some(),
            allow_download: self.allow_download,
            show_location: self.show_location,
        }
    }
}

fn read(c: &Connection, key: &str) -> Result<Option<Link>, String> {
    c.query_row(
        "SELECT s.key, s.album_id, b.owner, b.name, s.created, s.expires, s.pass_hash, s.allow_download, s.show_location
         FROM share_link s JOIN album b ON b.id = s.album_id WHERE s.key = ?1",
        params![key],
        |r| {
            Ok(Link {
                key: r.get(0)?,
                album: r.get(1)?,
                owner: r.get(2)?,
                name: r.get(3)?,
                created: r.get(4)?,
                expires: r.get(5)?,
                pass_hash: r.get(6)?,
                allow_download: r.get::<_, i64>(7)? != 0,
                show_location: r.get::<_, i64>(8)? != 0,
            })
        },
    )
    .optional()
    .map_err(|e| e.to_string())
}

fn owned(c: &Connection, user: &str, album: i64) -> Result<(), Refused> {
    let owner: Option<String> = c.query_row("SELECT owner FROM album WHERE id = ?1", params![album], |r| r.get(0)).optional()?;
    match owner {
        Some(o) if o == user => Ok(()),
        Some(_) if crate::albums::cond(c, user, album).map_err(Refused::Db)?.is_some() => Err(Refused::Forbidden),
        _ => Err(Refused::Missing),
    }
}

/// `GET albums/{id}/links`.
pub fn list(c: &Connection, user: &str, album: i64) -> Result<ShareLinks, Refused> {
    owned(c, user, album)?;
    let keys: Vec<String> = c
        .prepare_cached("SELECT key FROM share_link WHERE album_id = ?1 ORDER BY created DESC")?
        .query_map(params![album], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let mut links = Vec::new();
    for k in keys {
        if let Some(l) = read(c, &k).map_err(Refused::Db)? {
            links.push(l.api());
        }
    }
    Ok(ShareLinks { links })
}

/// `POST albums/{id}/links`.
pub fn create(c: &Connection, user: &str, album: i64, req: &ShareLinkCreate) -> Result<ShareLink, Refused> {
    owned(c, user, album)?;
    let n: i64 = c.query_row("SELECT COUNT(*) FROM share_link WHERE album_id = ?1", params![album], |r| r.get(0))?;
    if n as usize >= MAX_LINKS {
        return Err(Refused::Bad("links", format!("at most {MAX_LINKS} links for one album")));
    }
    if req.expires.is_some_and(|e| e <= now()) {
        return Err(Refused::Bad("expires", "a time to come".into()));
    }
    let pass_hash = match req.password.as_deref() {
        None => None,
        Some(p) if p.chars().count() < SHARE_PASSWORD_MIN || p.len() > 256 => {
            return Err(Refused::Bad("password", format!("{SHARE_PASSWORD_MIN} to 256 characters")));
        }
        Some(p) => {
            use argon2::password_hash::PasswordHasher;
            Some(argon2::Argon2::default().hash_password(p.as_bytes()).map(|h| h.to_string()).map_err(|e| Refused::Db(e.to_string()))?)
        }
    };
    let key = new_key().map_err(Refused::Db)?;
    c.execute(
        "INSERT INTO share_link (key, album_id, created, expires, pass_hash, allow_download, show_location) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![key, album, now(), req.expires, pass_hash, req.allow_download, req.show_location],
    )?;
    Ok(read(c, &key).map_err(Refused::Db)?.ok_or(Refused::Missing)?.api())
}

/// `DELETE links/{key}`: by the album's owner; the link stops at once.
pub fn delete(c: &Connection, user: &str, key: &str) -> Result<(), Refused> {
    let l = read(c, key).map_err(Refused::Db)?.ok_or(Refused::Missing)?;
    owned(c, user, l.album)?;
    c.execute("DELETE FROM share_link WHERE key = ?1", params![key])?;
    Ok(())
}

/// Why a public request is refused.
#[derive(Debug, PartialEq, Eq)]
pub enum Closed {
    /// No such link, or it ended (404: nothing tells them apart).
    Gone,
    /// A password first (401).
    Locked,
    /// Too many wrong passwords (429).
    Wait,
}

fn token_mac(secret: &[u8; 32], l: &Link, end: i64) -> String {
    let msg = format!("{}|{end}|{}", l.key, l.pass_hash.as_deref().unwrap_or(""));
    b64().encode(blake3::keyed_hash(secret, msg.as_bytes()).as_bytes())
}

fn token_ok(secret: &[u8; 32], l: &Link, token: Option<&str>) -> bool {
    let Some((end, mac)) = token.and_then(|t| t.split_once('.')) else { return false };
    let Ok(end) = end.parse::<i64>() else { return false };
    if end <= now() {
        return false;
    }
    let want = token_mac(secret, l, end);
    // the same length always (base64 of 32 bytes); constant time
    want.len() == mac.len() && want.bytes().zip(mac.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0
}

/// The link of `key` when it is open to this request.
pub fn open(c: &Connection, key: &str, token: Option<&str>) -> Result<Result<Link, Closed>, String> {
    if !valid_key(key) {
        return Ok(Err(Closed::Gone));
    }
    let Some(l) = read(c, key)? else { return Ok(Err(Closed::Gone)) };
    if l.expires.is_some_and(|e| e <= now()) {
        return Ok(Err(Closed::Gone));
    }
    if l.pass_hash.is_some() && !token_ok(&secret(c)?, &l, token) {
        return Ok(Err(Closed::Locked));
    }
    Ok(Ok(l))
}

static TRIED: Mutex<Option<HashMap<String, (u32, Instant)>>> = Mutex::new(None);

/// `POST public/<key>/unlock`: the token for the cookie and its age in seconds.
pub fn unlock(c: &Connection, key: &str, password: &str) -> Result<Result<(String, i64), Closed>, String> {
    if !valid_key(key) {
        return Ok(Err(Closed::Gone));
    }
    let Some(l) = read(c, key)? else { return Ok(Err(Closed::Gone)) };
    if l.expires.is_some_and(|e| e <= now()) {
        return Ok(Err(Closed::Gone));
    }
    let Some(hash) = l.pass_hash.clone() else { return Ok(Ok((String::new(), 0))) };
    {
        let mut g = TRIED.lock().unwrap_or_else(|e| e.into_inner());
        let map = g.get_or_insert_with(HashMap::new);
        map.retain(|_, (_, at)| at.elapsed() < TRIES_WINDOW);
        if map.get(key).is_some_and(|(n, _)| *n >= TRIES) {
            return Ok(Err(Closed::Wait));
        }
    }
    use argon2::password_hash::PasswordVerifier;
    let ok = argon2::password_hash::phc::PasswordHash::new(&hash).is_ok_and(|h| argon2::Argon2::default().verify_password(password.as_bytes(), &h).is_ok());
    if !ok {
        let mut g = TRIED.lock().unwrap_or_else(|e| e.into_inner());
        let e = g.get_or_insert_with(HashMap::new).entry(key.to_string()).or_insert((0, Instant::now()));
        e.0 += 1;
        return Ok(Err(Closed::Locked));
    }
    let end = l.expires.map_or(now() + UNLOCK_SECS, |x| x.min(now() + UNLOCK_SECS));
    Ok(Ok((format!("{end}.{}", token_mac(&secret(c)?, &l, end)), end - now())))
}

/// The link's album as a timeline scope, read as its owner.
pub fn scope(c: &Connection, l: &Link) -> Result<Option<crate::timeline::Scope>, String> {
    crate::albums::cond(c, &l.owner, l.album)
}

/// The asset belongs to the link's album (as its owner sees it now).
pub fn holds(c: &Connection, l: &Link, id: i64) -> Result<bool, String> {
    let Some(s) = scope(c, l)? else { return Ok(false) };
    let cond = match &s {
        crate::timeline::Scope::Album(c) => c.clone(),
        crate::timeline::Scope::Rows(c) => format!("r.user IS NOT NULL AND ({c})"),
        crate::timeline::Scope::View(_) => return Ok(false),
    };
    c.query_row(
        &format!(
            "SELECT EXISTS (SELECT 1 FROM asset a
               LEFT JOIN library_reader r ON r.library_id = a.library_id AND r.user = ?1
               LEFT JOIN mark k ON k.user = ?1 AND k.asset_id = COALESCE(a.stack_id, a.id)
               WHERE a.id = ?2 AND ({cond}))"
        ),
        params![l.owner, id],
        |r| r.get(0),
    )
    .map_err(|e| e.to_string())
}

/// `GET public/<key>/info`.
pub fn info(c: &Connection, l: &Link, locked: bool) -> Result<PublicInfo, String> {
    let items = if locked {
        0
    } else {
        crate::albums::get(c, &l.owner, l.album)?.map_or(0, |a| a.items)
    };
    Ok(PublicInfo { name: l.name.clone(), items, allow_download: l.allow_download, show_location: l.show_location, expires: l.expires, locked })
}

/// An asset's details as a link shows them: no library, folder or owner's marks; no location
/// unless the link shows it.
pub fn public_asset(mut a: rynas_api_types::photos::AssetInfo, l: &Link) -> rynas_api_types::photos::AssetInfo {
    a.library = String::new();
    a.path = a.path.rsplit('/').next().unwrap_or("").to_string();
    for s in &mut a.stack {
        s.path = s.path.rsplit('/').next().unwrap_or("").to_string();
    }
    a.favorite = false;
    a.archived = false;
    a.editable = false;
    a.edited = false;
    if !l.show_location {
        a.lat = None;
        a.lon = None;
        a.place = None;
    }
    a
}

/// Words of an XMP packet that says where a picture was taken.
const XMP_PLACE: [&[u8]; 6] = [b"GPS", b"Location", b":City", b":State", b":ProvinceState", b":Country"];

/// IPTC datasets (of the record 2) that say it: content location (code, name), city,
/// sublocation, province or state, country (code, name).
const IPTC_PLACE: [u8; 7] = [26, 27, 90, 92, 95, 100, 101];

/// Whether an XMP packet names a place.
fn xmp_place(b: &[u8]) -> bool {
    XMP_PLACE.iter().any(|w| b.windows(w.len()).any(|x| x == *w))
}

/// Whether an APP13 segment (an image editor's resources, the IPTC fields among them) names a
/// place: a dataset of [`IPTC_PLACE`], or an EXIF or XMP block of its own.
fn iptc_place(b: &[u8]) -> bool {
    b.windows(3).any(|w| w[..2] == [0x1C, 2] && IPTC_PLACE.contains(&w[2])) || b.windows(6).any(|w| w[..5] == *b"8BIM\x04" && matches!(w[5], 0x22 | 0x23)) || xmp_place(b)
}

/// The byte ranges of a JPEG's location, from its first bytes: the GPS IFD's entries, the
/// values they point to and the pointer to it, and the XMP and IPTC blocks when they name a
/// place (all their segments: a value can go on in the next one). `None` when it cannot be told
/// (not a JPEG, or its headers go on past `head`): then the file is not sent as it is.
pub fn jpeg_gps(head: &[u8]) -> Option<Vec<(u64, u64)>> {
    let mut out = Vec::new();
    // the XMP and the IPTC segments, and whether one of them names a place
    let (mut xmp, mut iptc) = ((Vec::new(), false), (Vec::new(), false));
    if !head.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut i = 2usize;
    loop {
        if *head.get(i)? != 0xFF {
            return None;
        }
        let marker = *head.get(i + 1)?;
        match marker {
            // a fill byte
            0xFF => {
                i += 1;
                continue;
            }
            0xDA | 0xD9 => {
                for (segments, place) in [xmp, iptc] {
                    if place {
                        out.extend(segments);
                    }
                }
                return Some(out);
            }
            // markers without a length
            0x01 | 0xD0..=0xD7 => {
                i += 2;
                continue;
            }
            _ => {}
        }
        let len = usize::from(u16::from_be_bytes([*head.get(i + 2)?, *head.get(i + 3)?]));
        let at = i + 4;
        let body = head.get(at..i + 2 + len)?;
        let whole = (at as u64, (at + body.len()) as u64);
        if marker == 0xED {
            iptc.0.push(whole);
            iptc.1 |= iptc_place(body);
        } else if marker == 0xE1 {
            if let Some(t) = body.strip_prefix(b"Exif\0\0") {
                // a block that cannot be followed goes whole
                let ranges = tiff_gps(t).unwrap_or_else(|| vec![(0, t.len())]);
                out.extend(ranges.into_iter().map(|(a, b)| ((at + 6 + a) as u64, (at + 6 + b) as u64)));
            } else if body.starts_with(b"http://ns.adobe.com/") {
                xmp.0.push(whole);
                xmp.1 |= xmp_place(body);
            }
        }
        i += 2 + len;
    }
}

/// GPS ranges inside a TIFF block (offsets in it), empty without any; `None` when it cannot
/// be followed.
fn tiff_gps(t: &[u8]) -> Option<Vec<(usize, usize)>> {
    let le = match t.get(0..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let u16_at = |o: usize| t.get(o..o + 2).map(|b| if le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) });
    let u32_at = |o: usize| t.get(o..o + 4).map(|b| if le { u32::from_le_bytes([b[0], b[1], b[2], b[3]]) } else { u32::from_be_bytes([b[0], b[1], b[2], b[3]]) });
    let ifd0 = u32_at(4)? as usize;
    let n = usize::from(u16_at(ifd0)?);
    let mut gps = None;
    let mut ranges = Vec::new();
    for e in 0..n.min(512) {
        let at = ifd0 + 2 + e * 12;
        if u16_at(at)? == 0x8825 {
            gps = Some(u32_at(at + 8)? as usize);
            // the pointer itself
            ranges.push((at + 8, at + 12));
        }
    }
    let Some(g) = gps else { return Some(ranges) };
    let gn = usize::from(u16_at(g)?);
    if gn > 256 {
        return None;
    }
    let size_of = |ty: u16| match ty {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 => 4,
        5 | 10 | 12 => 8,
        _ => 1,
    };
    for e in 0..gn {
        let at = g + 2 + e * 12;
        let (ty, count) = (u16_at(at + 2)?, u32_at(at + 4)? as usize);
        let bytes = count.saturating_mul(size_of(ty));
        if bytes > 4 {
            let off = u32_at(at + 8)? as usize;
            ranges.push((off, off.saturating_add(bytes).min(t.len())));
        }
    }
    ranges.push((g, (g + 2 + gn * 12 + 4).min(t.len())));
    Some(ranges)
}

/// The byte ranges of a JPEG file of `len` bytes that say where it was taken ([`jpeg_gps`]), those
/// of the further pictures inside it too (a camera's own preview, the other eye of a 3D camera:
/// each has its EXIF). `None` when it must not be sent as it is.
pub fn picture_location(f: &std::fs::File, len: u64) -> Option<Vec<(u64, u64)>> {
    use std::os::unix::fs::FileExt;
    let headers = |from: u64, to: u64| {
        // they fit in the first bytes, seldom in many more (embedded depth maps)
        [256u64 << 10, 8 << 20].into_iter().find_map(|size| {
            let mut head = vec![0u8; size.min(to - from) as usize];
            f.read_exact_at(&mut head, from).ok()?;
            let mask = jpeg_gps(&head)?;
            Some((head, mask))
        })
    };
    let (head, mut out) = headers(0, len)?;
    for (from, to) in more_pictures(&head) {
        let to = to.min(len);
        // an index left by an editor that dropped the pictures
        if from >= to {
            continue;
        }
        let mut start = [0u8; 2];
        f.read_exact_at(&mut start, from).ok()?;
        if start != [0xFF, 0xD8] {
            // it no longer says where they are
            return None;
        }
        match headers(from, to) {
            Some((_, mask)) => out.extend(mask.into_iter().map(|(a, b)| (from + a, from + b))),
            None => out.push((from, to)),
        }
    }
    Some(out)
}

/// Where the further pictures of a JPEG are in its file, from its multi-picture index (CIPA
/// DC-007: a TIFF block in an APP2 segment); at most 16.
fn more_pictures(head: &[u8]) -> Vec<(u64, u64)> {
    let mut i = 2usize;
    let (at, t) = loop {
        let (Some(&0xFF), Some(&marker)) = (head.get(i), head.get(i + 1)) else { return Vec::new() };
        match marker {
            0xFF => i += 1,
            0xDA | 0xD9 => return Vec::new(),
            0x01 | 0xD0..=0xD7 => i += 2,
            _ => {
                let Some(&[a, b]) = head.get(i + 2..i + 4) else { return Vec::new() };
                let next = i + 2 + usize::from(u16::from_be_bytes([a, b]));
                if marker == 0xE2
                    && let Some(t) = head.get(i + 4..next).and_then(|s| s.strip_prefix(b"MPF\0"))
                {
                    break (i + 8, t);
                }
                i = next;
            }
        }
    };
    let le = t.starts_with(b"II");
    let u16_at = |o: usize| t.get(o..o + 2).map(|b| if le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) });
    let u32_at = |o: usize| t.get(o..o + 4).map(|b| if le { u32::from_le_bytes([b[0], b[1], b[2], b[3]]) } else { u32::from_be_bytes([b[0], b[1], b[2], b[3]]) });
    let entries = || {
        let ifd = u32_at(4)? as usize;
        (0..usize::from(u16_at(ifd)?)).map(|e| ifd + 2 + e * 12).find(|&e| u16_at(e) == Some(0xB002)).and_then(|e| Some((u32_at(e + 4)? as usize / 16, u32_at(e + 8)? as usize)))
    };
    let Some((n, list)) = entries() else { return Vec::new() };
    (0..n.min(16))
        .filter_map(|k| Some((u64::from(u32_at(list + k * 16 + 4)?), u64::from(u32_at(list + k * 16 + 8)?))))
        // the first picture is the file's own, at 0; the others count from the block
        .filter(|&(_, offset)| offset != 0)
        .map(|(size, offset)| (at as u64 + offset, at as u64 + offset + size))
        .collect()
}

/// Most boxes looked at in a video: a recording in thousands of fragments is not sent as it is.
const MAX_BOXES: usize = 1024;

/// The byte ranges of a video that may say where it was taken, in the file's bytes `from..to`
/// (the whole file, or a clip inside a picture): the location itself (QuickTime `©xyz`, 3GPP
/// `loci`, any ISO 6709 string such as `+45.4642+009.1900/`) and what is not known to be
/// something else among the metadata. The boxes stay, so the video plays as before. `None` when it
/// cannot be told or blanked (not an MP4 / QuickTime file, a track with a camera's or a drone's
/// telemetry, subtitles with the position): the file must not be sent as it is.
pub fn video_location(f: &std::fs::File, from: u64, to: u64) -> Option<Vec<(u64, u64)>> {
    use std::os::unix::fs::FileExt;
    let mut out = Vec::new();
    let mut found = false;
    let mut at = from;
    // the top-level boxes
    for _ in 0..MAX_BOXES {
        if at >= to {
            return found.then_some(out);
        }
        let left = to - at;
        if left < 8 {
            out.push((at, to));
            return found.then_some(out);
        }
        let mut hdr = [0u8; 16];
        f.read_exact_at(&mut hdr[..8], at).ok()?;
        let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (mut size, head) = match u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) {
            0 => (left, 8),
            1 if left >= 16 => {
                f.read_exact_at(&mut hdr[8..16], at + 8).ok()?;
                (u64::from_be_bytes(hdr[8..16].try_into().ok()?), 16)
            }
            n => (u64::from(n), 8),
        };
        if size < head || size > left {
            if &kind == b"mdat" {
                // a recording cut short
                size = left;
            } else {
                // after the video, bytes that are no box (a phone's own trailer): no player reads them
                out.push((at, to));
                return found.then_some(out);
            }
        }
        match &kind {
            b"moov" => {
                // a moov over 64 MiB is not a phone's
                if size > 64 << 20 {
                    return None;
                }
                let mut moov = vec![0u8; size as usize];
                f.read_exact_at(&mut moov, at).ok()?;
                let more = moov_extras(&moov, head as usize)?;
                out.extend(moov_location(&moov).into_iter().chain(more).map(|(a, b)| (at + a as u64, at + b as u64)));
                found = true;
            }
            // what plays the video
            b"ftyp" | b"styp" | b"mdat" | b"moof" | b"mfra" | b"sidx" | b"ssix" | b"pdin" => {}
            // everything else (a camera's `uuid` or `meta`, an old `moov` left in a `free`)
            _ => out.push((at + head, at + size)),
        }
        at += size;
    }
    None
}

/// The boxes in `m[from..to]`: type, start and end of the body; `None` when they do not add up.
fn boxes(m: &[u8], from: usize, to: usize) -> Option<Vec<([u8; 4], usize, usize)>> {
    let mut out = Vec::new();
    let mut at = from;
    // (four zero bytes may end a list of user data)
    while at + 8 <= to {
        let h = m.get(at..at + 8)?;
        let (size, head) = match u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as usize {
            0 => (to - at, 8),
            1 => (usize::try_from(u64::from_be_bytes(m.get(at + 8..at + 16)?.try_into().ok()?)).ok()?, 16),
            n => (n, 8),
        };
        if size < head || size > to - at {
            return None;
        }
        out.push(([h[4], h[5], h[6], h[7]], at + head, at + size));
        at += size;
    }
    Some(out)
}

/// The first box of type `kind` of a list from [`boxes`].
fn first(list: &[([u8; 4], usize, usize)], kind: &[u8; 4]) -> Option<(usize, usize)> {
    list.iter().find(|b| &b.0 == kind).map(|b| (b.1, b.2))
}

/// What of a moov box (its body starts at `body`) may say where the video was taken besides
/// [`moov_location`]: the metadata not known to be something else. `None` when a track may.
fn moov_extras(m: &[u8], body: usize) -> Option<Vec<(usize, usize)>> {
    let mut out = Vec::new();
    let mut tracks = 0;
    for (kind, a, b) in boxes(m, body, m.len())? {
        match &kind {
            b"mvhd" | b"mvex" | b"iods" => {}
            b"udta" => user_data(m, a, b, &mut out),
            b"meta" => meta_items(m, a, b, &mut out),
            b"trak" => {
                tracks += 1;
                let track = boxes(m, a, b)?;
                if !plain_track(m, &track)? {
                    return None;
                }
                for &(kind, a, b) in &track {
                    match &kind {
                        b"udta" => user_data(m, a, b, &mut out),
                        b"meta" => meta_items(m, a, b, &mut out),
                        b"uuid" | b"free" | b"skip" => out.push((a, b)),
                        _ => {}
                    }
                }
            }
            _ => out.push((a, b)),
        }
    }
    (tracks > 0).then_some(out)
}

/// Whether a track (its boxes) is picture, sound, a time code, or timed metadata whose own
/// description says it is no position: what a phone writes about faces, orientation and still
/// images. `None` when its boxes do not add up.
fn plain_track(m: &[u8], track: &[([u8; 4], usize, usize)]) -> Option<bool> {
    let (a, b) = first(track, b"mdia")?;
    let media = boxes(m, a, b)?;
    let (a, b) = first(&media, b"hdlr")?;
    // version and flags, the component's type, then the handler
    match m.get(a + 8..b.min(a + 12))? {
        // (`odsm` and `sdsm`: the object descriptors of the first MP4 files)
        b"vide" | b"auxv" | b"soun" | b"tmcd" | b"odsm" | b"sdsm" => return Some(true),
        b"meta" => {}
        _ => return Some(false),
    }
    let (a, b) = first(&media, b"minf")?;
    let (a, b) = first(&boxes(m, a, b)?, b"stbl")?;
    let (a, b) = first(&boxes(m, a, b)?, b"stsd")?;
    // version and flags, the number of entries, then the entries
    let entries = boxes(m, a + 8, b)?;
    Some(
        !entries.is_empty()
            && entries.iter().all(|&(kind, a, b)| match &kind {
                // the names of its values are in the entry
                b"mebx" => !names_position(&m[a..b]),
                // a motion photo's description of its picture (`application/…-image-meta`)
                b"mett" => m[a..b].windows(11).any(|w| w == b"-image-meta"),
                _ => false,
            }),
    )
}

/// Whether the name of a metadata value (or the value itself) speaks of a position.
fn names_position(b: &[u8]) -> bool {
    [&b"location"[..], b"gps", b"latitude"].iter().any(|w| b.windows(w.len()).any(|x| x.eq_ignore_ascii_case(w)))
}

/// The parts of a `udta` box's body to blank: every value but the texts that are no position
/// (title, make, model, software, date…).
fn user_data(m: &[u8], from: usize, to: usize, out: &mut Vec<(usize, usize)>) {
    let Some(values) = boxes(m, from, to) else {
        out.push((from, to));
        return;
    };
    for (kind, a, b) in values {
        match &kind {
            b"\xA9xyz" => out.push((a, b)),
            &[0xA9, ..] | b"name" | b"titl" | b"cprt" | b"auth" => {}
            b"meta" => meta_items(m, a, b, out),
            _ => out.push((a, b)),
        }
    }
}

/// The parts of a `meta` box's body to blank: the values named after a position (`keys` and
/// `ilst`, or an `ilst` alone), and what is neither.
fn meta_items(m: &[u8], from: usize, to: usize, out: &mut Vec<(usize, usize)>) {
    // MP4 puts a version before the boxes, QuickTime does not
    let inner = [from, from + 4].into_iter().find_map(|a| boxes(m, a, to).filter(|v| v.first().is_some_and(|b| &b.0 == b"hdlr")));
    let Some(inner) = inner else {
        out.push((from, to));
        return;
    };
    let keys = first(&inner, b"keys").map(|(a, b)| boxes(m, a + 8, b).unwrap_or_default());
    for &(kind, a, b) in &inner {
        match &kind {
            b"hdlr" | b"keys" => {}
            b"ilst" => match boxes(m, a, b) {
                None => out.push((a, b)),
                Some(values) => {
                    for (kind, a, b) in values {
                        let position = match &keys {
                            // the value's type is the number of its key, from 1
                            Some(k) => k.get((u32::from_be_bytes(kind) as usize).wrapping_sub(1)).is_none_or(|k| names_position(&m[k.1..k.2])),
                            None => &kind == b"\xA9xyz" || names_position(&m[a..b]),
                        };
                        if position {
                            // after the `data` box's own header, its type and its language
                            out.push(((a + 16).min(b), b));
                        }
                    }
                }
            },
            _ => out.push((a, b)),
        }
    }
}

/// Location ranges inside a moov box's bytes.
fn moov_location(m: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    // atoms by their name: their whole payload
    for name in [&b"\xA9xyz"[..], b"loci"] {
        let mut from = 0;
        while let Some(p) = m[from..].windows(4).position(|w| w == name).map(|p| p + from) {
            if p >= 4 {
                let size = u32::from_be_bytes([m[p - 4], m[p - 3], m[p - 2], m[p - 1]]) as usize;
                if size >= 8 && p - 4 + size <= m.len() {
                    out.push((p + 4, p - 4 + size));
                }
            }
            from = p + 4;
        }
    }
    // ISO 6709 strings (the location key of the metadata items)
    let mut i = 0;
    while i < m.len() {
        if (m[i] == b'+' || m[i] == b'-')
            && let Some(n) = iso6709_len(&m[i..])
        {
            out.push((i, i + n));
            i += n;
            continue;
        }
        i += 1;
    }
    out
}

/// The length of an ISO 6709 point at the start of `s` (`±DD.d±DDD.d[±alt]/`), if it is one.
fn iso6709_len(s: &[u8]) -> Option<usize> {
    let num = |s: &[u8], int: usize| -> Option<usize> {
        let sign = *s.first()?;
        if sign != b'+' && sign != b'-' {
            return None;
        }
        let digits = s[1..].iter().take_while(|b| b.is_ascii_digit()).count();
        if digits != int || s.get(1 + digits) != Some(&b'.') {
            return None;
        }
        let frac = s[2 + digits..].iter().take_while(|b| b.is_ascii_digit()).count();
        (frac >= 1).then_some(2 + digits + frac)
    };
    let a = num(s, 2)?;
    let b = num(&s[a..], 3)?;
    let mut n = a + b;
    // an altitude, any number of digits
    if matches!(s.get(n), Some(b'+' | b'-')) {
        let digits = s[n + 1..].iter().take_while(|b| b.is_ascii_digit()).count().max(1);
        if let Some(c) = num(&s[n..], digits) {
            n += c;
        }
    }
    (s.get(n) == Some(&b'/')).then_some(n + 1)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rynas_api_types::photos::AlbumCreate;

    fn index() -> Connection {
        let dir = tempfile::tempdir().unwrap();
        let c = crate::db::open(&dir.path().join("i.db")).unwrap();
        std::mem::forget(dir);
        c.execute_batch(
            "INSERT INTO library (id, key, kind, name, root) VALUES (1, 'personal:ann', 'personal', 'ann', '/y'), (2, 'shared:F', 'shared', 'F', '/x');
             INSERT INTO library_reader (library_id, user, write) VALUES (1, 'ann', 1), (2, 'ann', 0), (2, 'bob', 0);
             INSERT INTO asset (id, library_id, rel_path, dev, ino, size, mtime, kind, taken_at_utc, lat, lon) VALUES
               (10, 1, 'Phone/IMG_1.jpg', 1, 10, 1, 1, 'photo', 1700000000, 45.1, 9.2),
               (11, 1, 'Phone/IMG_2.jpg', 1, 11, 1, 1, 'photo', 1700000100, NULL, NULL),
               (12, 2, 'x/IMG_3.jpg', 1, 12, 1, 1, 'photo', 1700000200, NULL, NULL);",
        )
        .unwrap();
        c
    }

    #[test]
    fn links_open_close_and_hold_only_their_album() {
        let c = index();
        let a = crate::albums::create(&c, "ann", &AlbumCreate { name: "Mare".into(), ids: vec![10], ..Default::default() }).unwrap();
        // only the owner makes links
        assert_eq!(create(&c, "bob", a.id, &ShareLinkCreate::default()).map(|_| ()), Err(Refused::Missing));
        let l = create(&c, "ann", a.id, &ShareLinkCreate { allow_download: true, ..Default::default() }).unwrap();
        assert!(valid_key(&l.key) && !l.has_password && !l.show_location);
        let link = open(&c, &l.key, None).unwrap().unwrap();
        assert!(holds(&c, &link, 10).unwrap());
        // another photo of the owner, of another library: not through this link
        assert!(!holds(&c, &link, 11).unwrap());
        assert!(!holds(&c, &link, 12).unwrap());
        assert_eq!(info(&c, &link, false).unwrap().items, 1);
        // no location in the details
        let d = public_asset(crate::timeline::asset(&c, "ann", 10).unwrap().unwrap(), &link);
        assert_eq!((d.lat, d.library.as_str(), d.path.as_str()), (None, "", "IMG_1.jpg"));
        // the owner loses the photo: so does the link
        c.execute("DELETE FROM library_reader WHERE library_id = 1", []).unwrap();
        assert!(!holds(&c, &link, 10).unwrap());
        // unknown, malformed, ended
        assert_eq!(open(&c, "AAAAAAAAAAAAAAAAAAAAAA", None).unwrap().unwrap_err(), Closed::Gone);
        assert_eq!(open(&c, "../x", None).unwrap().unwrap_err(), Closed::Gone);
        c.execute("UPDATE share_link SET expires = 1", []).unwrap();
        assert_eq!(open(&c, &l.key, None).unwrap().unwrap_err(), Closed::Gone);
        delete(&c, "ann", &l.key).unwrap();
        assert_eq!(list(&c, "ann", a.id).unwrap().links.len(), 0);
    }

    #[test]
    fn passwords_and_tokens() {
        let c = index();
        let a = crate::albums::create(&c, "ann", &AlbumCreate { name: "x".into(), ids: vec![10], ..Default::default() }).unwrap();
        assert!(matches!(create(&c, "ann", a.id, &ShareLinkCreate { password: Some("abc".into()), ..Default::default() }), Err(Refused::Bad("password", _))));
        let l = create(&c, "ann", a.id, &ShareLinkCreate { password: Some("segreto1".into()), ..Default::default() }).unwrap();
        assert!(l.has_password);
        assert_eq!(open(&c, &l.key, None).unwrap().unwrap_err(), Closed::Locked);
        assert_eq!(unlock(&c, &l.key, "sbagliata").unwrap().unwrap_err(), Closed::Locked);
        let (token, age) = unlock(&c, &l.key, "segreto1").unwrap().unwrap();
        assert!(age > 0 && age <= UNLOCK_SECS);
        assert!(open(&c, &l.key, Some(&token)).unwrap().is_ok());
        // a forged or stretched token
        let (end, mac) = token.split_once('.').unwrap();
        assert!(open(&c, &l.key, Some(&format!("{}.{mac}", end.parse::<i64>().unwrap() + 1000))).unwrap().is_err());
        assert!(open(&c, &l.key, Some("1.x")).unwrap().is_err());
        // too many wrong passwords: it waits
        for _ in 0..TRIES {
            let _ = unlock(&c, &l.key, "no");
        }
        assert_eq!(unlock(&c, &l.key, "segreto1").unwrap().unwrap_err(), Closed::Wait);
    }

    #[test]
    fn gps_ranges() {
        // a big-endian TIFF: IFD0 with the GPS pointer, a GPS IFD with a rational latitude
        let mut t = b"MM\0\x2A\0\0\0\x08".to_vec();
        t.extend([0, 1, 0x88, 0x25, 0, 4, 0, 0, 0, 1, 0, 0, 0, 26]);
        t.extend([0, 0, 0, 0]);
        // GPS IFD at 26: one entry, GPSLatitude (2), RATIONAL × 3 at 44
        t.extend([0, 1, 0, 2, 0, 5, 0, 0, 0, 3, 0, 0, 0, 44, 0, 0, 0, 0]);
        t.extend([0u8; 24]);
        let mut j = vec![0xFF, 0xD8, 0xFF, 0xE1];
        j.extend(((t.len() + 8) as u16).to_be_bytes());
        j.extend(b"Exif\0\0");
        j.extend(&t);
        j.extend([0xFF, 0xDA]);
        let r = jpeg_gps(&j).unwrap();
        let base = 12u64;
        assert!(r.contains(&(base + 18, base + 22)), "the pointer: {r:?}");
        assert!(r.contains(&(base + 44, base + 68)), "the latitude values: {r:?}");
        assert!(r.contains(&(base + 26, base + 44)), "the GPS IFD: {r:?}");
        assert_eq!(jpeg_gps(b"\x89PNG"), None, "never sent as it is");
        assert_eq!(jpeg_gps(&j[..j.len() - 2]), None, "the headers go on");
        // a fill byte before a segment, and a GPS pointer out of the block: all of it goes
        let mut bad = j.clone();
        bad.insert(2, 0xFF);
        let at = 13 + 18;
        bad[at..at + 4].copy_from_slice(&[0, 0, 0xFF, 0xF0]);
        assert_eq!(jpeg_gps(&bad).unwrap(), [(13, 13 + t.len() as u64)]);
        // coordinates in the XMP packet
        let seg = |x: &[u8]| {
            let mut j = vec![0xFF, 0xD8, 0xFF, 0xE1];
            j.extend(((x.len() + 2) as u16).to_be_bytes());
            j.extend(x);
            j.extend([0xFF, 0xDA]);
            j
        };
        let xmp = b"http://ns.adobe.com/xap/1.0/\0<x exif:GPSLatitude=\"45,1N\"/>";
        assert_eq!(jpeg_gps(&seg(xmp)).unwrap(), [(6, 6 + xmp.len() as u64)]);
        assert!(jpeg_gps(&seg(b"http://ns.adobe.com/xap/1.0/\0<x xmp:Rating=\"5\"/>")).unwrap().is_empty());
        // QuickTime and ISO 6709
        let mut m = b"\0\0\0\x20moov".to_vec();
        m.extend(b"\0\0\0\x14\xA9xyz+45.46+009.19/");
        m.extend(b"xx+12.3456-078.9012+123.4/yy");
        let r = moov_location(&m);
        assert!(r.contains(&(16, 28)), "{r:?}");
        assert!(r.iter().any(|&(a, b)| &m[a..b] == b"+12.3456-078.9012+123.4/"), "{r:?}");
        assert_eq!(iso6709_len(b"+1.0+2.0/"), None, "two digits of latitude");
    }

    #[test]
    fn iptc_names_a_place() {
        // a JPEG of the APP13 and APP1 segments given
        let jpeg = |segments: &[(u8, &[u8])]| {
            let mut j = vec![0xFF, 0xD8];
            for (marker, body) in segments {
                j.extend([0xFF, *marker]);
                j.extend(((body.len() + 2) as u16).to_be_bytes());
                j.extend(*body);
            }
            j.extend([0xFF, 0xDA]);
            j
        };
        let city = b"8BIM\x04\x04\0\0\0\0\0\x0A\x1C\x02\x5A\0\x05Milan";
        let caption = b"8BIM\x04\x04\0\0\0\0\0\x0A\x1C\x02\x78\0\x05Ciao!";
        let end = |b: &[u8]| 6 + b.len() as u64;
        assert_eq!(jpeg_gps(&jpeg(&[(0xED, city)])).unwrap(), [(6, end(city))]);
        assert!(jpeg_gps(&jpeg(&[(0xED, caption)])).unwrap().is_empty());
        // a value can go on in the next segment: both go
        assert_eq!(jpeg_gps(&jpeg(&[(0xED, city), (0xED, b"o")])).unwrap(), [(6, end(city)), (end(city) + 4, end(city) + 5)]);
        // the camera's EXIF kept by an editor among its resources
        assert_eq!(jpeg_gps(&jpeg(&[(0xED, b"8BIM\x04\x22\0\0")])).unwrap(), [(6, 14)]);
        // the region alone, in the XMP packet
        let xmp = b"http://ns.adobe.com/xap/1.0/\0<x photoshop:State=\"Lazio\"/>";
        assert_eq!(jpeg_gps(&jpeg(&[(0xE1, xmp)])).unwrap(), [(6, end(xmp))]);
    }

    #[test]
    fn pictures_inside_a_picture_lose_the_place_too() {
        let segment = |marker: u8, body: &[u8]| {
            let mut s = vec![0xFF, marker];
            s.extend(((body.len() + 2) as u16).to_be_bytes());
            s.extend(body);
            s
        };
        // a file of a picture whose index names another one `skip` bytes after its end
        let file = |second: &[u8], skip: u32| {
            // the index: one IFD entry (MPEntry, two pictures) and its two records at 26
            let block = |offset: u32| {
                let mut t = b"MPF\0II\x2A\0\x08\0\0\0\x01\0\x02\xB0\x07\0\x20\0\0\0\x1A\0\0\0\0\0\0\0".to_vec();
                for (size, offset) in [(0u32, 0u32), (second.len() as u32, offset)] {
                    t.extend([0u8; 4]);
                    t.extend(size.to_le_bytes());
                    t.extend(offset.to_le_bytes());
                    t.extend([0u8; 4]);
                }
                t
            };
            let picture = |offset: u32| [vec![0xFF, 0xD8], segment(0xE2, &block(offset)), vec![0xFF, 0xDA, 1, 2, 3, 0xFF, 0xD9]].concat();
            let len = picture(0).len();
            // offsets count from the block after its name: 2 + 4 + 4 bytes into the file
            let mut j = picture(len as u32 - 10 + skip);
            j.extend(second);
            let mut f = tempfile::tempfile().unwrap();
            std::io::Write::write_all(&mut f, &j).unwrap();
            (f, len as u64, j.len() as u64)
        };
        let xmp = b"http://ns.adobe.com/xap/1.0/\0<x exif:GPSLatitude=\"45,1N\"/>";
        let second = [vec![0xFF, 0xD8], segment(0xE1, xmp), vec![0xFF, 0xDA, 9, 9]].concat();
        let (f, at, len) = file(&second, 0);
        assert_eq!(picture_location(&f, len), Some(vec![(at + 6, at + 6 + xmp.len() as u64)]));
        // without a place: sent as it is
        let (f, _, len) = file(&[0xFF, 0xD8, 0xFF, 0xDA, 9], 0);
        assert_eq!(picture_location(&f, len), Some(Vec::new()));
        // headers that cannot be followed: that picture goes whole, the file's own stays
        let (f, at, len) = file(&[0xFF, 0xD8, 7, 7, 7], 0);
        assert_eq!(picture_location(&f, len), Some(vec![(at, len)]));
        // an index that no longer matches the file, and one whose pictures are gone
        let (f, _, len) = file(&second, 3);
        assert_eq!(picture_location(&f, len), None);
        let (f, _, len) = file(&second, 100_000);
        assert_eq!(picture_location(&f, len), Some(Vec::new()));
    }

    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend(kind);
        v.extend(body);
        v
    }

    /// A track: its handler and the entry that describes its samples.
    fn track(handler: &[u8; 4], entry: &[u8]) -> Vec<u8> {
        let hdlr = bx(b"hdlr", &[&[0u8; 8][..], handler, &[0u8; 13]].concat());
        let stsd = bx(b"stsd", &[&[0u8, 0, 0, 0, 0, 0, 0, 1][..], entry].concat());
        let minf = bx(b"minf", &bx(b"stbl", &stsd));
        bx(b"trak", &bx(b"mdia", &[hdlr, minf].concat()))
    }

    /// A video with a picture and a sound track, `tracks` and what else its `moov` holds.
    pub(crate) fn video(tracks: &[Vec<u8>], more: &[u8]) -> Vec<u8> {
        let mut moov = bx(b"mvhd", &[0; 100]);
        moov.extend(track(b"vide", &bx(b"avc1", &[0; 70])));
        moov.extend(track(b"soun", &bx(b"mp4a", &[0; 20])));
        moov.extend(tracks.concat());
        moov.extend(more);
        [bx(b"ftyp", b"isom\0\0\0\0isom"), bx(b"mdat", &[0xAA; 64]), bx(b"moov", &moov)].concat()
    }

    /// `v` as a link that hides the location sends it, `None` when it does not.
    fn sent(v: &[u8]) -> Option<Vec<u8>> {
        use std::io::Write;
        let mut f = tempfile::tempfile().unwrap();
        f.write_all(v).unwrap();
        let mut out = v.to_vec();
        for (a, b) in video_location(&f, 0, v.len() as u64)? {
            out[a as usize..b as usize].fill(0);
        }
        Some(out)
    }

    #[test]
    fn videos_whose_tracks_may_say_the_place_are_not_sent() {
        let plain = video(&[], &[]);
        assert_eq!(sent(&plain), Some(plain.clone()));
        // cameras' and drones' telemetry, subtitles, an unknown handler
        for t in [
            track(b"meta", &bx(b"gpmd", &[0; 8])),
            track(b"meta", &bx(b"rtmd", &[0; 8])),
            track(b"camm", &bx(b"camm", &[0; 8])),
            track(b"text", &bx(b"text", &[0; 8])),
            track(b"sbtl", &bx(b"tx3g", &[0; 8])),
            track(b"meta", &bx(b"mett", b"\0\0\0\0\0\0\0\x01\0application/gpx\0")),
            track(b"meta", &bx(b"mebx", &bx(b"keys", b"mdtacom.example.Location.ISO6709"))),
            track(b"meta", &[]),
            bx(b"trak", &[]),
        ] {
            assert_eq!(sent(&video(std::slice::from_ref(&t), &[])), None, "{}", String::from_utf8_lossy(&t));
        }
        // what a phone writes about its pictures, a time code
        for t in [
            track(b"meta", &bx(b"mebx", &bx(b"keys", b"mdtacom.example.video-orientation"))),
            track(b"meta", &bx(b"mett", b"\0\0\0\0\0\0\0\x01\0application/motionphoto-image-meta\0")),
            track(b"tmcd", &bx(b"tmcd", &[0; 8])),
        ] {
            let v = video(&[t], &[]);
            assert_eq!(sent(&v), Some(v.clone()));
        }
        // other containers, no tracks, nothing
        assert_eq!(sent(b"\x1A\x45\xDF\xA3\x01\0\0\0\0\0\0\x1F LOCATION +45.4642+009.1900/"), None);
        assert_eq!(sent(&[bx(b"ftyp", b"isom"), bx(b"moov", &bx(b"mvhd", &[0; 100]))].concat()), None);
        assert_eq!(sent(b""), None);
        // a recording cut short after its `moov`
        let mut cut = [plain, bx(b"mdat", &[0xAA; 64])].concat();
        cut.truncate(cut.len() - 10);
        assert_eq!(sent(&cut), Some(cut.clone()));
    }

    #[test]
    fn videos_lose_what_may_say_the_place() {
        let item = |kind: [u8; 4], text: &[u8]| bx(&kind, &bx(b"data", &[&[0u8, 0, 0, 1, 0, 0, 0, 0][..], text].concat()));
        let hdlr = bx(b"hdlr", &[0; 24]);
        let udta = bx(
            b"udta",
            &[
                bx(b"\xA9mak", b"\0\x05\x15\xC7Maker"),
                bx(b"\xA9xyz", b"\0\x12\x15\xC7+45.4642+009.1900/"),
                bx(b"PLCE", b"Piazza Duomo"),
                // MP4's own form: a version before the boxes, no keys
                bx(b"meta", &[&[0u8; 4][..], &hdlr, &bx(b"ilst", &[item(*b"\xA9too", b"Encoder 5"), item(*b"----", b"GPSPosition 9 E")].concat())].concat()),
                // the zeros that end a list
                vec![0; 4],
            ]
            .concat(),
        );
        let keys = [&[0u8, 0, 0, 0, 0, 0, 0, 2][..], &bx(b"mdta", b"com.example.model"), &bx(b"mdta", b"com.example.location.name")].concat();
        let list = [item(1u32.to_be_bytes(), b"Model 3"), item(2u32.to_be_bytes(), b"Milano"), item(9u32.to_be_bytes(), b"Unknown")].concat();
        let meta = bx(b"meta", &[hdlr.clone(), bx(b"keys", &keys), bx(b"ilst", &list)].concat());
        let v = [video(&[], &[udta, meta].concat()), bx(b"uuid", b"exif:GPSLatitude 45,27N"), b"SEFT 45.4642, 9.19".to_vec()].concat();
        let out = sent(&v).unwrap();
        assert_eq!(out.len(), v.len());
        let has = |w: &[u8]| out.windows(w.len()).any(|x| x == w);
        for kept in [&b"Maker"[..], b"Encoder 5", b"Model 3", b"uuid", b"PLCE", &[0xAAu8; 64]] {
            assert!(has(kept), "{}", String::from_utf8_lossy(kept));
        }
        for gone in [&b"45.46"[..], b"009.19", b"Piazza", b"9 E", b"Milano", b"Unknown", b"45,27", b"SEFT"] {
            assert!(!has(gone), "{}", String::from_utf8_lossy(gone));
        }
    }
}
