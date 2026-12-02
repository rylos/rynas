//! The metadata stage: EXIF/XMP of photos and the QuickTime/Matroska tags of videos read
//! with `nom-exif`, and the date a photo was taken.
//!
//! The date, in order: `DateTimeOriginal` (with `OffsetTimeOriginal` when present; without
//! it, the offset is guessed from the GPS time when there is one), the GPS date and time
//! (UTC), a date in the file name, the modification time. `taken_at_utc` is seconds since
//! 1970; with `taken_tz` (minutes east of UTC) it is the real instant. Without `taken_tz` it
//! is the camera's wall clock read as UTC (EXIF without an offset, a file name), except for
//! `taken_src` `track` (a video container's date) and `mtime`, which are instants.

use std::fs::File;

use nom_exif::{EntryValue, ExifTag, GPSInfo, MediaKind, MediaParser, MediaSource, TrackInfoTag};

/// What the metadata stage stores on an asset.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Meta {
    pub mime: Option<&'static str>,
    /// As stored in the file: [`Meta::orientation`] 5 to 8 means the picture shows turned.
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub orientation: Option<u8>,
    pub taken_at_utc: i64,
    pub taken_tz: Option<i32>,
    /// `exif`, `gps`, `track`, `name`, `modified` or `mtime`.
    pub taken_src: &'static str,
    /// EXIF `ModifyDate` (`DateTime`): the last edit, a date of last resort after the name.
    pub modified: Option<(i64, Option<i32>)>,
    pub duration_ms: Option<u64>,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub lens: Option<String>,
    pub iso: Option<u32>,
    pub fnum: Option<f64>,
    pub exposure: Option<f64>,
    pub focal: Option<f64>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    /// The clip of a motion photo inside the file (crate::motion).
    pub motion: Option<crate::motion::Clip>,
    /// Rating and description of the XMP inside the file (a sidecar's wins: crate::work).
    pub xmp: crate::xmp::Xmp,
}

/// The MIME type of a media extension (lower case).
pub fn mime(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "tif" | "tiff" => "image/tiff",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "avif" => "image/avif",
        "dng" => "image/x-adobe-dng",
        "cr2" => "image/x-canon-cr2",
        "cr3" => "image/x-canon-cr3",
        "nef" => "image/x-nikon-nef",
        "arw" => "image/x-sony-arw",
        "orf" => "image/x-olympus-orf",
        "rw2" => "image/x-panasonic-rw2",
        "raf" => "image/x-fuji-raf",
        "srw" => "image/x-samsung-srw",
        "pef" => "image/x-pentax-pef",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "m4v" => "video/x-m4v",
        "3gp" => "video/3gpp",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mts" | "m2ts" => "video/mp2t",
        "webm" => "video/webm",
        _ => return None,
    })
}

/// The picture type of a file's first bytes (its first 64 are enough), `None` when they say
/// none: a picture saved under another extension (a HEIC exported as `.jpg`) is read and
/// served as what it is.
pub fn sniff(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if head.starts_with(b"II*\0") || head.starts_with(b"MM\0*") {
        return Some("image/tiff");
    }
    // ISO BMFF: `ftyp`, then the major brand, the minor version and the compatible brands
    if head.len() >= 16 && &head[4..8] == b"ftyp" {
        let size = (u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize).clamp(16, head.len());
        let major = [head[8], head[9], head[10], head[11]];
        let brands: Vec<[u8; 4]> = std::iter::once(major).chain(head[16..size].as_chunks::<4>().0.iter().copied()).collect();
        let has = |list: &[&[u8; 4]]| brands.iter().any(|b| list.contains(&b));
        if has(&[b"avif", b"avis"]) {
            return Some("image/avif");
        }
        if has(&[b"heic", b"heix", b"heim", b"heis", b"hevc", b"hevx", b"hevm", b"hevs"]) {
            return Some("image/heic");
        }
        if has(&[b"mif1", b"msf1"]) {
            return Some("image/heif");
        }
    }
    None
}

/// A HEIF or AVIF picture by its MIME type.
pub fn is_heif(mime: &str) -> bool {
    matches!(mime, "image/heic" | "image/heif" | "image/avif")
}

/// Days from 1970-01-01 to a date of the proleptic Gregorian calendar.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Seconds since 1970 of a date and time read as UTC, when every field is in range.
fn civil(y: i64, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> Option<i64> {
    let ok = (1990..=2100).contains(&y) && (1..=12).contains(&mo) && (1..=31).contains(&d) && h < 24 && mi < 60 && s < 61;
    ok.then(|| days_from_civil(y, mo, d) * 86_400 + (h * 3600 + mi * 60 + s.min(59)) as i64)
}

fn num(s: &[u8]) -> Option<u32> {
    std::str::from_utf8(s).ok()?.parse().ok()
}

/// A date in a file name, as the camera's wall clock read as UTC: `IMG_20240101_123456`,
/// `20240101_123456`, `PXL_20240101_123456789`, `VID_…`, `…BURST20240101123456789`,
/// `Screenshot_2024-01-01-12-34-56`, `2024-01-01 12.34.56`; a date alone (`IMG-20240101-WA0001`)
/// gives midnight, with `true` (date only).
pub fn date_from_name(name: &str) -> Option<(i64, bool)> {
    let b = name.as_bytes();
    let digits = |i: usize| b[i..].iter().take_while(|c| c.is_ascii_digit()).count();
    let mut date_only = None;
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_digit() || (i > 0 && b[i - 1].is_ascii_digit()) {
            i += 1;
            continue;
        }
        let run = digits(i);
        let r = &b[i..i + run];
        if run >= 14 {
            // YYYYMMDDHHMMSS[ms]
            if let Some(t) = civil(num(&r[0..4])? as i64, num(&r[4..6])?, num(&r[6..8])?, num(&r[8..10])?, num(&r[10..12])?, num(&r[12..14])?) {
                return Some((t, false));
            }
        } else if run == 8 {
            let (y, mo, d) = (num(&r[0..4])? as i64, num(&r[4..6])?, num(&r[6..8])?);
            let j = i + 8;
            // YYYYMMDD_HHMMSS[ms] or YYYYMMDD-HHMMSS
            if j + 1 < b.len() && matches!(b[j], b'_' | b'-') && digits(j + 1) >= 6 {
                let t = &b[j + 1..j + 7];
                if let Some(t) = civil(y, mo, d, num(&t[0..2])?, num(&t[2..4])?, num(&t[4..6])?) {
                    return Some((t, false));
                }
            }
            if date_only.is_none() {
                date_only = civil(y, mo, d, 0, 0, 0);
            }
        } else if run == 4 && i + 10 <= b.len() && b[i + 4] == b'-' && digits(i + 5) == 2 && b[i + 7] == b'-' && digits(i + 8) == 2 {
            // YYYY-MM-DD, then [-_ ]HH[-.:]MM[-.:]SS
            let (y, mo, d) = (num(&b[i..i + 4])? as i64, num(&b[i + 5..i + 7])?, num(&b[i + 8..i + 10])?);
            let t = &b[i + 10..];
            let time = t.len() >= 9
                && matches!(t[0], b'-' | b'_' | b' ')
                && t[1..3].iter().all(u8::is_ascii_digit)
                && matches!(t[3], b'-' | b'.' | b':')
                && t[4..6].iter().all(u8::is_ascii_digit)
                && matches!(t[6], b'-' | b'.' | b':')
                && t[7..9].iter().all(u8::is_ascii_digit);
            if time && let Some(v) = civil(y, mo, d, num(&t[1..3])?, num(&t[4..6])?, num(&t[7..9])?) {
                return Some((v, false));
            }
            if date_only.is_none() {
                date_only = civil(y, mo, d, 0, 0, 0);
            }
        }
        i += run.max(1);
    }
    date_only.map(|t| (t, true))
}

fn text(v: Option<&EntryValue>) -> Option<String> {
    let s = v?.as_str()?.trim().trim_matches('\0').trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn number(v: Option<&EntryValue>) -> Option<f64> {
    let v = v?;
    v.as_urational()
        .and_then(|r| r.to_f64())
        .or_else(|| v.as_irational().and_then(|r| r.to_f64()))
        .or_else(|| v.as_f64())
        .or_else(|| v.as_u32().map(f64::from))
        .or_else(|| v.as_u16().map(f64::from))
        .or_else(|| v.as_u64().map(|n| n as f64))
        .or_else(|| v.as_i32().map(f64::from))
        .filter(|n| n.is_finite())
}

/// A date of a tag: (seconds read as UTC, offset in minutes when the file gives one).
fn when(v: Option<&EntryValue>) -> Option<(i64, Option<i32>)> {
    use nom_exif::ExifDateTime;
    let (t, tz) = match v?.as_datetime()? {
        ExifDateTime::Aware(d) => (d.timestamp(), Some(d.offset().local_minus_utc() / 60)),
        ExifDateTime::Naive(d) => (d.and_utc().timestamp(), None),
    };
    // MP4 counts from 1904 and a clock never set says 1970: not dates
    (t > 631_152_000).then_some((t, tz))
}

fn gps(g: &GPSInfo) -> Option<(f64, f64)> {
    let deg = |l: &nom_exif::LatLng| Some(l.degrees.to_f64()? + l.minutes.to_f64()? / 60.0 + l.seconds.to_f64()? / 3600.0);
    let lat = deg(&g.latitude)? * g.latitude_ref.sign();
    let lon = deg(&g.longitude)? * g.longitude_ref.sign();
    // 0,0 is what a phone writes when it had no fix
    (lat.is_finite() && lon.is_finite() && lat.abs() <= 90.0 && lon.abs() <= 180.0 && (lat != 0.0 || lon != 0.0)).then_some((lat, lon))
}

/// GPS date and time, UTC.
fn gps_time(e: &nom_exif::Exif) -> Option<i64> {
    let date = text(e.get(ExifTag::GPSDateStamp))?;
    let mut p = date.split([':', '-']).map(|s| s.trim().parse::<u32>().ok());
    let (y, mo, d) = (p.next()??, p.next()??, p.next()??);
    let hms = e.get(ExifTag::GPSTimeStamp)?.as_urational_slice()?;
    let f = |i: usize| hms.get(i).and_then(|r| r.to_f64()).filter(|v| v.is_finite() && *v >= 0.0);
    civil(y as i64, mo, d, f(0)? as u32, f(1)? as u32, f(2)? as u32)
}

/// Reads what is known of a photo or video. `name` is its file name, `mtime` its
/// modification time (the last resort for the date).
pub fn read(file: File, name: &str, mtime: i64) -> Meta {
    let ext = crate::scan::ext(name).unwrap_or_default();
    // a picture is what its first bytes say, whatever its extension ([`sniff`])
    let sniffed = if crate::scan::media(name) == Some(crate::scan::Media::Photo) {
        let mut head = [0u8; 64];
        let n = std::os::unix::fs::FileExt::read_at(&file, &mut head, 0).unwrap_or(0);
        sniff(&head[..n])
    } else {
        None
    };
    let mut m = Meta { mime: sniffed.or_else(|| mime(&ext)), ..Default::default() };
    // a JPEG's XMP packet sits in its first segments
    if m.mime == Some("image/jpeg") {
        let mut head = vec![0u8; 256 << 10];
        let n = std::os::unix::fs::FileExt::read_at(&file, &mut head, 0).unwrap_or(0);
        head.truncate(n);
        m.xmp = crate::xmp::from_jpeg(&head).map(crate::xmp::parse).unwrap_or_default();
    }
    let mut taken: Option<(i64, Option<i32>, &'static str)> = None;
    // a HEIF whose metadata the library cannot reach (written after the image data) is read
    // again through its `meta` box (crate::heif)
    let heif = sniffed.map_or(matches!(ext.as_str(), "heic" | "heif" | "hif" | "avif"), is_heif);
    // an MP4 / QuickTime video: its boxes are read by hand when the library gives no
    // duration or size (crate::mp4)
    let iso = matches!(ext.as_str(), "mp4" | "m4v" | "mov" | "3gp" | "3g2");
    let spare = if heif { file.try_clone().ok() } else { None };
    let spare_video = if iso { file.try_clone().ok() } else { None };
    // a picture whose metadata gives no size (no EXIF: messaging apps, screenshots): its
    // header has it
    let spare_image = if !heif && !iso { file.try_clone().ok() } else { None };
    // a motion photo's clip inside the picture (crate::motion)
    let spare_motion = if heif || m.mime == Some("image/jpeg") { file.try_clone().ok() } else { None };
    let mut found = false;
    if let Ok(ms) = MediaSource::seekable(file) {
        let mut parser = MediaParser::new();
        match ms.kind() {
            MediaKind::Image => {
                if let Ok(iter) = parser.parse_exif(ms) {
                    taken = exif(&nom_exif::Exif::from(iter), &mut m);
                    found = true;
                }
            }
            MediaKind::Track => {
                if let Ok(t) = parser.parse_track(ms) {
                    taken = track(&t, &mut m);
                    found = true;
                }
            }
        }
    }
    if !found
        && let Some(mut f) = spare
        && let Some(tiff) = crate::heif::exif_tiff(&mut f)
        && let Ok(ms) = MediaSource::seekable(std::io::Cursor::new(tiff))
        && let Ok(iter) = MediaParser::new().parse_exif(ms)
    {
        taken = exif(&nom_exif::Exif::from(iter), &mut m);
    }
    if (m.duration_ms.is_none() || m.width.is_none())
        && let Some(mut f) = spare_video
        && let Some(i) = crate::mp4::probe(&mut f)
    {
        m.duration_ms = m.duration_ms.or(i.duration_ms);
        if m.width.is_none() || m.height.is_none() {
            (m.width, m.height) = (i.width, i.height);
        }
        if taken.is_none() {
            taken = i.created.map(|c| (c, None, "track"));
        }
    }
    if (m.width.is_none() || m.height.is_none())
        && let Some(f) = spare_image
        && let Some((w, h)) = header_size(f)
    {
        (m.width, m.height) = (Some(w), Some(h));
    }
    let taken = taken
        .or_else(|| name_date(name, mtime, now_s()))
        .or_else(|| m.modified.take().map(|(t, tz)| (t, tz, "modified")))
        .unwrap_or((mtime, None, "mtime"));
    (m.taken_at_utc, m.taken_tz, m.taken_src) = taken;
    m.motion = spare_motion.and_then(crate::motion::find);
    m
}

/// Width and height from an image file's header (as stored: the orientation is applied
/// later, as for the EXIF size); `None` for what the image library does not know.
fn header_size(mut f: File) -> Option<(u32, u32)> {
    use std::io::{Seek, SeekFrom};
    // the clone shares the position the metadata reader left
    use std::io::Read;
    f.seek(SeekFrom::Start(0)).ok()?;
    let mut magic = [0u8; 2];
    f.read_exact(&mut magic).ok()?;
    f.seek(SeekFrom::Start(0)).ok()?;
    if magic == [0xff, 0xd8] {
        // JPEG (the image library is built without it: the thumbnailer's decoder reads it)
        let mut d = jpeg_decoder::Decoder::new(std::io::BufReader::new(f));
        d.read_info().ok()?;
        let i = d.info()?;
        return (i.width > 0 && i.height > 0).then(|| (u32::from(i.width), u32::from(i.height)));
    }
    let r = image::ImageReader::new(std::io::BufReader::new(f)).with_guessed_format().ok()?;
    r.format()?;
    r.into_dimensions().ok().filter(|&(w, h)| w > 0 && h > 0)
}

fn now_s() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// The date of a file name, when plausible (1990 to tomorrow): Pixel names (`PXL_…`) are UTC;
/// a date without a time (`IMG-20240102-WA0001`) takes the time of `mtime` when it falls on
/// that day (a messenger's copy keeps its arrival time), else midnight.
fn name_date(name: &str, mtime: i64, now: i64) -> Option<(i64, Option<i32>, &'static str)> {
    let (t, date_only) = date_from_name(name).filter(|(t, _)| (631_152_000..=now + 86_400).contains(t))?;
    if date_only {
        return Some(if mtime.div_euclid(86_400) == t.div_euclid(86_400) { (mtime, None, "name") } else { (t, None, "name") });
    }
    let utc = name.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("pxl_"));
    Some((t, utc.then_some(0), "name"))
}

fn dim(v: Option<f64>) -> Option<u32> {
    v.filter(|n| *n >= 1.0 && *n <= u32::MAX as f64).map(|n| n as u32)
}

fn exif(e: &nom_exif::Exif, m: &mut Meta) -> Option<(i64, Option<i32>, &'static str)> {
    m.camera_make = text(e.get(ExifTag::Make));
    m.camera_model = text(e.get(ExifTag::Model));
    m.lens = text(e.get(ExifTag::LensModel));
    m.iso = number(e.get(ExifTag::ISOSpeedRatings)).filter(|n| *n > 0.0).map(|n| n as u32);
    m.fnum = number(e.get(ExifTag::FNumber)).filter(|n| *n > 0.0);
    m.exposure = number(e.get(ExifTag::ExposureTime)).filter(|n| *n > 0.0);
    m.focal = number(e.get(ExifTag::FocalLength)).filter(|n| *n > 0.0);
    m.width = dim(number(e.get(ExifTag::ExifImageWidth)).or_else(|| number(e.get(ExifTag::ImageWidth))));
    m.height = dim(number(e.get(ExifTag::ExifImageHeight)).or_else(|| number(e.get(ExifTag::ImageHeight))));
    m.orientation = number(e.get(ExifTag::Orientation)).filter(|o| (1.0..=8.0).contains(o)).map(|o| o as u8);
    if let Some((lat, lon)) = e.gps_info().and_then(gps) {
        (m.lat, m.lon) = (Some(lat), Some(lon));
    }
    let gps_utc = gps_time(e);
    // the capture date; `ModifyDate` is the last edit (kept apart, used after the file name)
    m.modified = when(e.get(ExifTag::ModifyDate));
    let original = when(e.get(ExifTag::DateTimeOriginal)).or_else(|| when(e.get(ExifTag::CreateDate)));
    match (original, gps_utc) {
        (Some((t, Some(tz))), _) => Some((t, Some(tz), "exif")),
        // a wall clock and the GPS instant: the difference is the zone, to the quarter hour
        (Some((t, None)), Some(g)) if (t - g).abs() <= 14 * 3600 => {
            let tz = ((t - g) as f64 / 900.0).round() as i32 * 15;
            Some((t - tz as i64 * 60, Some(tz), "exif"))
        }
        (Some((t, None)), _) => Some((t, None, "exif")),
        (None, Some(g)) => Some((g, Some(0), "gps")),
        (None, None) => None,
    }
}

fn track(t: &nom_exif::TrackInfo, m: &mut Meta) -> Option<(i64, Option<i32>, &'static str)> {
    m.camera_make = text(t.get(TrackInfoTag::Make));
    m.camera_model = text(t.get(TrackInfoTag::Model));
    m.duration_ms = number(t.get(TrackInfoTag::DurationMs)).filter(|d| *d > 0.0).map(|d| d as u64);
    m.width = dim(number(t.get(TrackInfoTag::Width)));
    m.height = dim(number(t.get(TrackInfoTag::Height)));
    if let Some((lat, lon)) = t.gps_info().and_then(gps) {
        (m.lat, m.lon) = (Some(lat), Some(lon));
    }
    // QuickTime dates are UTC: an instant, the zone unknown unless the file gives one
    when(t.get(TrackInfoTag::CreateDate)).map(|(s, tz)| (s, tz.filter(|z| *z != 0), "track"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn at(y: i64, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> i64 {
        days_from_civil(y, mo, d) * 86_400 + (h * 3600 + mi * 60 + s) as i64
    }

    #[test]
    fn civil_days() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(at(2024, 1, 1, 0, 0, 0), 1_704_067_200);
    }

    #[test]
    fn dates_in_file_names() {
        let t = at(2024, 1, 2, 12, 34, 56);
        for n in [
            "IMG_20240102_123456.jpg",
            "20240102_123456.jpg",
            "20240102_123456_001.jpg",
            "PXL_20240102_123456789.jpg",
            "PXL_20240102_123456789.MP.jpg",
            "VID_20240102_123456.mp4",
            "00000IMG_00000_BURST20240102123456789_COVER.jpg",
            "Screenshot_2024-01-02-12-34-56-789_com.app.png",
            "Screenshot 2024-01-02 12.34.56.png",
            "signal-2024-01-02-12-34-56-123.jpg",
            "IMG-20240102-123456.jpg",
        ] {
            assert_eq!(date_from_name(n), Some((t, false)), "{n}");
        }
        assert_eq!(date_from_name("IMG-20240102-WA0001.jpg"), Some((at(2024, 1, 2, 0, 0, 0), true)));
        assert_eq!(date_from_name("2024-01-02.jpg"), Some((at(2024, 1, 2, 0, 0, 0), true)));
        let now = at(2026, 11, 30, 12, 0, 0);
        // Pixel names are UTC; other names a wall clock with no zone
        assert_eq!(name_date("PXL_20240102_123456789.jpg", 0, now), Some((t, Some(0), "name")));
        assert_eq!(name_date("IMG_20240102_123456.jpg", 0, now), Some((t, None, "name")));
        // a messenger's date alone takes the file's time on that day, else midnight
        let arrived = at(2024, 1, 2, 18, 30, 0);
        assert_eq!(name_date("IMG-20240102-WA0001.jpg", arrived, now), Some((arrived, None, "name")));
        assert_eq!(name_date("IMG-20240102-WA0001.jpg", at(2024, 3, 1, 0, 0, 0), now), Some((at(2024, 1, 2, 0, 0, 0), None, "name")));
        // implausible: before 1990, after tomorrow
        assert_eq!(name_date("IMG_19800102_123456.jpg", 0, now), None);
        assert_eq!(name_date("IMG_20300102_123456.jpg", 0, now), None);
        for n in ["IMG_1234.JPG", "DSC01234.ARW", "20241399_123456.jpg", "12345678901234567890.jpg", "IMG_20241301_000000.jpg", "a.jpg"] {
            assert_eq!(date_from_name(n), None, "{n}");
        }
    }

    /// A JPEG with only an EXIF block: Make, Model, DateTimeOriginal and OffsetTimeOriginal.
    pub(crate) fn jpeg_with_exif(make: &str, model: &str, taken: &str, offset: &str) -> Vec<u8> {
        fn ascii(s: &str) -> Vec<u8> {
            let mut v = s.as_bytes().to_vec();
            v.push(0);
            v
        }
        // (tag, ASCII value)
        let ifd0: Vec<(u16, Vec<u8>)> = vec![(0x010f, ascii(make)), (0x0110, ascii(model))];
        let exif_ifd: Vec<(u16, Vec<u8>)> = vec![(0x9003, ascii(taken)), (0x9011, ascii(offset))];
        let mut t = Vec::new();
        t.extend_from_slice(b"II\x2a\x00\x08\x00\x00\x00");
        // IFD0: its entries, the pointer to the Exif IFD, then their data
        let ifd0_len = 2 + (ifd0.len() + 1) * 12 + 4;
        let mut data_at = 8 + ifd0_len;
        let mut data = Vec::new();
        let mut entries = Vec::new();
        for (tag, v) in &ifd0 {
            entries.push((*tag, 2u16, v.len() as u32, (data_at + data.len()) as u32));
            data.extend_from_slice(v);
        }
        if data.len() % 2 == 1 {
            data.push(0);
        }
        let exif_at = data_at + data.len();
        entries.push((0x8769, 4u16, 1, exif_at as u32));
        t.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for (tag, ty, n, off) in &entries {
            t.extend_from_slice(&tag.to_le_bytes());
            t.extend_from_slice(&ty.to_le_bytes());
            t.extend_from_slice(&n.to_le_bytes());
            t.extend_from_slice(&off.to_le_bytes());
        }
        t.extend_from_slice(&0u32.to_le_bytes());
        t.extend_from_slice(&data);
        // the Exif IFD
        let exif_len = 2 + exif_ifd.len() * 12 + 4;
        data_at = exif_at + exif_len;
        let mut data = Vec::new();
        t.extend_from_slice(&(exif_ifd.len() as u16).to_le_bytes());
        for (tag, v) in &exif_ifd {
            t.extend_from_slice(&tag.to_le_bytes());
            t.extend_from_slice(&2u16.to_le_bytes());
            t.extend_from_slice(&(v.len() as u32).to_le_bytes());
            t.extend_from_slice(&((data_at + data.len()) as u32).to_le_bytes());
            data.extend_from_slice(v);
        }
        t.extend_from_slice(&0u32.to_le_bytes());
        t.extend_from_slice(&data);
        let mut app1 = b"Exif\0\0".to_vec();
        app1.extend_from_slice(&t);
        let mut j = vec![0xff, 0xd8, 0xff, 0xe1];
        j.extend_from_slice(&((app1.len() + 2) as u16).to_be_bytes());
        j.extend_from_slice(&app1);
        // a comment so the file is longer than the header the parser sniffs
        let pad = vec![b' '; 256];
        j.extend_from_slice(&[0xff, 0xfe]);
        j.extend_from_slice(&((pad.len() + 2) as u16).to_be_bytes());
        j.extend_from_slice(&pad);
        j.extend_from_slice(&[0xff, 0xd9]);
        j
    }

    #[test]
    fn a_picture_without_metadata_takes_the_size_of_its_header() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("photo_2024-01-02.jpg");
        let mut jpg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpg, 80).encode(&vec![0u8; 64 * 36 * 3], 64, 36, jpeg_encoder::ColorType::Rgb).unwrap();
        std::fs::write(&p, jpg).unwrap();
        let m = read(File::open(&p).unwrap(), "photo_2024-01-02.jpg", 5);
        assert_eq!((m.width, m.height), (Some(64), Some(36)));
        let p = d.path().join("Screenshot.png");
        image::RgbImage::new(30, 50).save_with_format(&p, image::ImageFormat::Png).unwrap();
        let m = read(File::open(&p).unwrap(), "Screenshot.png", 5);
        assert_eq!((m.width, m.height), (Some(30), Some(50)));
    }

    #[test]
    fn reads_exif_with_offset_then_falls_back() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("DSC_0001.JPG");
        std::fs::write(&p, jpeg_with_exif("Canon", "EOS R6", "2024:05:06 07:08:09", "+02:00")).unwrap();
        let m = read(File::open(&p).unwrap(), "DSC_0001.JPG", 5);
        assert_eq!(m.mime, Some("image/jpeg"));
        assert_eq!((m.camera_make.as_deref(), m.camera_model.as_deref()), (Some("Canon"), Some("EOS R6")));
        assert_eq!((m.taken_at_utc, m.taken_tz, m.taken_src), (at(2024, 5, 6, 5, 8, 9), Some(120), "exif"));

        // no EXIF: the name, else the modification time
        let p = d.path().join("IMG_20230102_030405.jpg");
        std::fs::write(&p, b"not really a jpeg").unwrap();
        let m = read(File::open(&p).unwrap(), "IMG_20230102_030405.jpg", 5);
        assert_eq!((m.taken_at_utc, m.taken_tz, m.taken_src), (at(2023, 1, 2, 3, 4, 5), None, "name"));
        let m = read(File::open(&p).unwrap(), "IMG_1.jpg", 1_700_000_000);
        assert_eq!((m.taken_at_utc, m.taken_src), (1_700_000_000, "mtime"));
    }

    /// A phone's HEIC with its metadata after the image data: read through the `meta` box.
    #[test]
    fn reads_heic_with_meta_at_the_end() {
        let jpeg = jpeg_with_exif("samsung", "Galaxy S25", "2026:11:26 15:35:12", "+01:00");
        // the TIFF bytes of the JPEG's APP1: after SOI, the marker, the length and "Exif\0\0"
        let app1 = u16::from_be_bytes([jpeg[4], jpeg[5]]) as usize;
        let tiff = &jpeg[12..4 + app1];
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("20261126_153513.heic");
        std::fs::write(&p, crate::heif::tests::heic_with_tiff(tiff)).unwrap();
        let m = read(File::open(&p).unwrap(), "20261126_153513.heic", 5);
        assert_eq!((m.camera_make.as_deref(), m.camera_model.as_deref()), (Some("samsung"), Some("Galaxy S25")));
        assert_eq!((m.taken_at_utc, m.taken_tz, m.taken_src), (at(2026, 11, 26, 14, 35, 12), Some(60), "exif"));
    }

    #[test]
    fn pictures_known_by_their_first_bytes() {
        let ftyp = |major: &[u8; 4], compat: &[&[u8; 4]]| {
            let mut v = Vec::new();
            v.extend_from_slice(&((16 + 4 * compat.len()) as u32).to_be_bytes());
            v.extend_from_slice(b"ftyp");
            v.extend_from_slice(major);
            v.extend_from_slice(&[0; 4]);
            for c in compat {
                v.extend_from_slice(*c);
            }
            v.extend_from_slice(b"\0\0\0\x08meta");
            v
        };
        assert_eq!(sniff(&ftyp(b"heic", &[b"mif1", b"heic"])), Some("image/heic"));
        assert_eq!(sniff(&ftyp(b"mif1", &[b"heic"])), Some("image/heic"));
        assert_eq!(sniff(&ftyp(b"mif1", &[b"miaf", b"MA1B"])), Some("image/heif"));
        assert_eq!(sniff(&ftyp(b"avif", &[b"mif1", b"miaf"])), Some("image/avif"));
        assert_eq!(sniff(&ftyp(b"mif1", &[b"avif"])), Some("image/avif"));
        // a video's brands, and brands beyond the box's size, say nothing
        assert_eq!(sniff(&ftyp(b"isom", &[b"mp42"])), None);
        let mut short = ftyp(b"isom", &[]);
        short.extend_from_slice(b"heic");
        assert_eq!(sniff(&short), None);
        assert_eq!(sniff(&[0xFF, 0xD8, 0xFF, 0xE1]), Some("image/jpeg"));
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\n...."), Some("image/png"));
        assert_eq!(sniff(b"GIF89a"), Some("image/gif"));
        assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff(b"MM\0*\0\0\0\x08"), Some("image/tiff"));
        assert_eq!(sniff(b"hello"), None);
        assert_eq!(sniff(&[]), None);
        assert!(is_heif("image/avif") && !is_heif("image/jpeg"));
    }

    #[test]
    fn a_heic_named_jpg_is_a_heic() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("IMG_0001.jpg");
        let mut data = Vec::new();
        data.extend_from_slice(&24u32.to_be_bytes());
        data.extend_from_slice(b"ftypheic\0\0\0\0mif1heic");
        std::fs::write(&p, &data).unwrap();
        let m = read(File::open(&p).unwrap(), "IMG_0001.jpg", 0);
        assert_eq!(m.mime, Some("image/heic"));
        // a video keeps the type of its extension
        let v = dir.path().join("clip.mp4");
        std::fs::write(&v, &data).unwrap();
        assert_eq!(read(File::open(&v).unwrap(), "clip.mp4", 0).mime, Some("video/mp4"));
    }
}
