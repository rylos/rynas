//! Public links (M4, D-PH-LINK): an album shown to whoever has the link's key, without signing
//! in, with what the album's owner reads now. The owner makes and removes them; a link may have
//! a password (argon2), an end, downloads allowed or not, and the location shown or not (not by
//! default: no coordinates or place names in the answers, the GPS of downloaded originals and
//! clips sent as zeros, pictures whose GPS cannot be blanked downloaded as their preview).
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

/// The byte ranges of a JPEG's GPS data (the GPS IFD's entries and the values they point to,
/// and the pointer to it), from its first bytes; empty without any.
pub fn jpeg_gps(head: &[u8]) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    if !head.starts_with(&[0xFF, 0xD8]) {
        return out;
    }
    let mut i = 2usize;
    while i + 4 <= head.len() && head[i] == 0xFF {
        let marker = head[i + 1];
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        let len = usize::from(u16::from_be_bytes([head[i + 2], head[i + 3]]));
        let body = i + 4;
        if marker == 0xE1 && head.get(body..body + 6) == Some(b"Exif\0\0") {
            let t = body + 6;
            if let Some(r) = tiff_gps(&head[t..(i + 2 + len).min(head.len())]) {
                out.extend(r.into_iter().map(|(a, b)| ((t + a) as u64, (t + b) as u64)));
            }
        }
        i += 2 + len;
    }
    out
}

/// GPS ranges inside a TIFF block (offsets in it).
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
    let g = gps?;
    let gn = usize::from(u16_at(g)?);
    let size_of = |ty: u16| match ty {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 => 4,
        5 | 10 | 12 => 8,
        _ => 1,
    };
    for e in 0..gn.min(256) {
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

/// The byte ranges of a video's location (QuickTime `©xyz`, 3GPP `loci`, and any ISO 6709
/// string such as `+45.4642+009.1900/` in its `moov`), from the whole `moov` box found in the
/// file's bytes `from..to` (the whole file, or a clip inside a picture); empty without one.
pub fn video_location(f: &std::fs::File, from: u64, to: u64) -> Vec<(u64, u64)> {
    use std::os::unix::fs::FileExt;
    let len = to;
    let mut at = from;
    let mut hdr = [0u8; 16];
    // the top-level boxes, to the moov
    while at + 8 <= len {
        if f.read_exact_at(&mut hdr[..8], at).is_err() {
            return Vec::new();
        }
        let mut size = u64::from(u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]));
        let head = if size == 1 {
            if f.read_exact_at(&mut hdr[8..16], at + 8).is_err() {
                return Vec::new();
            }
            size = u64::from_be_bytes(hdr[8..16].try_into().unwrap_or_default());
            16
        } else {
            8
        };
        if size == 0 {
            size = len - at;
        }
        if size < head {
            return Vec::new();
        }
        if &hdr[4..8] == b"moov" {
            // a moov over 64 MiB is not a phone's
            if size > 64 << 20 {
                return Vec::new();
            }
            let mut moov = vec![0u8; size as usize];
            if f.read_exact_at(&mut moov, at).is_err() {
                return Vec::new();
            }
            return moov_location(&moov).into_iter().map(|(a, b)| (at + a as u64, at + b as u64)).collect();
        }
        at += size;
    }
    Vec::new()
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
mod tests {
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
        let r = jpeg_gps(&j);
        let base = 12u64;
        assert!(r.contains(&(base + 18, base + 22)), "the pointer: {r:?}");
        assert!(r.contains(&(base + 44, base + 68)), "the latitude values: {r:?}");
        assert!(r.contains(&(base + 26, base + 44)), "the GPS IFD: {r:?}");
        assert!(jpeg_gps(b"\x89PNG").is_empty());
        // QuickTime and ISO 6709
        let mut m = b"\0\0\0\x20moov".to_vec();
        m.extend(b"\0\0\0\x14\xA9xyz+45.46+009.19/");
        m.extend(b"xx+12.3456-078.9012+123.4/yy");
        let r = moov_location(&m);
        assert!(r.contains(&(16, 28)), "{r:?}");
        assert!(r.iter().any(|&(a, b)| &m[a..b] == b"+12.3456-078.9012+123.4/"), "{r:?}");
        assert_eq!(iso6709_len(b"+1.0+2.0/"), None, "two digits of latitude");
    }
}
