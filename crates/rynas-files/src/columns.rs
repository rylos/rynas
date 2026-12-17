//! The list's optional Resolution and Duration columns: asked by the interface only while
//! they are shown, for the rows in view, a batch at a time (`media/columns`).
//!
//! Pictures are read from their header alone (PNG, GIF, BMP, WebP, JPEG up to its first
//! frame header, HEIF from its boxes); videos from their tracks (MP4, MOV, MKV, WebM); WAV
//! and FLAC from their headers. Anything else that plays goes to ffmpeg when it is
//! installed, else stays empty.

use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use serde_json::{Map, Value, json};

/// The most segments of a JPEG walked before its frame header.
const JPEG_SEGMENTS: usize = 256;
/// The most chunks of a WAV walked before its `data`.
const WAV_CHUNKS: usize = 64;

/// `{w, h, d}` for a file, each one only when known (d in seconds).
pub fn basics(path: &Path) -> Value {
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
    let mut out = Map::new();
    fn size(out: &mut Map<String, Value>, wh: Option<(u64, u64)>) {
        if let Some((w, h)) = wh.filter(|(w, h)| *w > 0 && *h > 0) {
            out.insert("w".into(), json!(w));
            out.insert("h".into(), json!(h));
        }
    }
    match ext {
        "png" | "apng" | "gif" | "bmp" | "webp" | "jpg" | "jpeg" | "jpe" | "jfif" => size(&mut out, open(path).ok().and_then(|mut f| image_size(&mut f).ok().flatten())),
        _ if crate::thumbs::is_heif(ext) => size(&mut out, crate::thumbs::heif_size(path)),
        "wav" | "flac" => {
            if let Some(d) = open(path).ok().and_then(|mut f| if ext == "wav" { wav_duration(&mut f) } else { flac_duration(&mut f) }.ok().flatten()) {
                out.insert("d".into(), json!(round(d)));
            }
        }
        "mp4" | "m4v" | "mov" | "3gp" | "mkv" | "webm" | "m4a" => {
            let mut got = crate::media::track_basics(path);
            if !got.contains_key("duration") {
                got = crate::media::ffmpeg_basics(path);
            }
            from_media(&got, &mut out);
        }
        "mp3" | "ogg" | "oga" | "opus" | "aac" | "wma" | "aif" | "aiff" | "ape" | "wv" | "avi" | "wmv" | "flv" | "mpg" | "mpeg" | "ts" | "mts" | "m2ts" | "vob" | "ogv" => {
            from_media(&crate::media::ffmpeg_basics(path), &mut out);
        }
        _ => {}
    }
    Value::Object(out)
}

fn from_media(m: &Map<String, Value>, out: &mut Map<String, Value>) {
    if let (Some(w), Some(h)) = (m.get("width").and_then(Value::as_u64), m.get("height").and_then(Value::as_u64))
        && w > 0
        && h > 0
    {
        out.insert("w".into(), json!(w));
        out.insert("h".into(), json!(h));
    }
    if let Some(d) = m.get("duration").and_then(Value::as_f64).filter(|d| *d > 0.0) {
        out.insert("d".into(), json!(round(d)));
    }
}

fn round(d: f64) -> f64 {
    (d * 100.0).round() / 100.0
}

fn open(path: &Path) -> io::Result<io::BufReader<std::fs::File>> {
    let f = crate::confine::open(path)?;
    if !f.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(io::BufReader::with_capacity(16 * 1024, f))
}

fn u16be(b: &[u8]) -> u64 {
    u64::from(u16::from_be_bytes([b[0], b[1]]))
}
fn u16le(b: &[u8]) -> u64 {
    u64::from(u16::from_le_bytes([b[0], b[1]]))
}
fn u24le(b: &[u8]) -> u64 {
    u64::from(b[0]) | u64::from(b[1]) << 8 | u64::from(b[2]) << 16
}
fn u32be(b: &[u8]) -> u64 {
    u64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}
fn u32le(b: &[u8]) -> u64 {
    u64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Reads as much of `n` bytes as there are.
fn head(f: &mut impl Read, n: usize) -> io::Result<Vec<u8>> {
    let mut b = Vec::with_capacity(n);
    f.take(n as u64).read_to_end(&mut b)?;
    Ok(b)
}

/// A picture's width and height from its header, by its signature (not its name).
pub(crate) fn image_size<R: Read + Seek>(f: &mut R) -> io::Result<Option<(u64, u64)>> {
    let b = head(f, 32)?;
    if b.len() >= 24 && b.starts_with(b"\x89PNG\r\n\x1a\n") && &b[12..16] == b"IHDR" {
        return Ok(Some((u32be(&b[16..]), u32be(&b[20..]))));
    }
    if b.len() >= 10 && (b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a")) {
        return Ok(Some((u16le(&b[6..]), u16le(&b[8..]))));
    }
    if b.len() >= 26 && b.starts_with(b"BM") {
        let dib = u32le(&b[14..]);
        return Ok(Some(if dib == 12 {
            (u16le(&b[18..]), u16le(&b[20..]))
        } else {
            let w = i32::from_le_bytes([b[18], b[19], b[20], b[21]]);
            let h = i32::from_le_bytes([b[22], b[23], b[24], b[25]]);
            (u64::from(w.unsigned_abs()), u64::from(h.unsigned_abs()))
        }));
    }
    if b.len() >= 30 && b.starts_with(b"RIFF") && &b[8..12] == b"WEBP" {
        return Ok(match &b[12..16] {
            b"VP8 " => Some((u16le(&b[26..]) & 0x3fff, u16le(&b[28..]) & 0x3fff)),
            b"VP8L" => {
                let (b0, b1, b2, b3) = (u64::from(b[21]), u64::from(b[22]), u64::from(b[23]), u64::from(b[24]));
                Some((1 + (((b1 & 0x3f) << 8) | b0), 1 + (((b3 & 0x0f) << 10) | (b2 << 2) | ((b1 & 0xc0) >> 6))))
            }
            b"VP8X" => Some((1 + u24le(&b[24..]), 1 + u24le(&b[27..]))),
            _ => None,
        });
    }
    if b.len() >= 4 && b[0] == 0xff && b[1] == 0xd8 {
        f.seek(SeekFrom::Start(2))?;
        return jpeg_size(f);
    }
    Ok(None)
}

/// Walks a JPEG's segments up to its first frame header (SOF0…SOF15, not DHT/JPG/DAC).
fn jpeg_size<R: Read + Seek>(f: &mut R) -> io::Result<Option<(u64, u64)>> {
    let mut byte = [0u8; 1];
    for _ in 0..JPEG_SEGMENTS {
        f.read_exact(&mut byte)?;
        if byte[0] != 0xff {
            return Ok(None);
        }
        // fill bytes before a marker
        let mut marker = 0xff;
        while marker == 0xff {
            f.read_exact(&mut byte)?;
            marker = byte[0];
        }
        match marker {
            // markers without a length
            0x01 | 0xd0..=0xd7 => continue,
            0xd9 | 0xda => return Ok(None),
            _ => {}
        }
        let mut len = [0u8; 2];
        f.read_exact(&mut len)?;
        let len = u16be(&len);
        if len < 2 {
            return Ok(None);
        }
        if (0xc0..=0xcf).contains(&marker) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
            let mut sof = [0u8; 5];
            f.read_exact(&mut sof)?;
            return Ok(Some((u16be(&sof[3..]), u16be(&sof[1..]))));
        }
        f.seek(SeekFrom::Current(len as i64 - 2))?;
    }
    Ok(None)
}

/// A WAV's duration: the `data` chunk's bytes over the `fmt ` chunk's byte rate.
fn wav_duration<R: Read + Seek>(f: &mut R) -> io::Result<Option<f64>> {
    let b = head(f, 12)?;
    if b.len() < 12 || !b.starts_with(b"RIFF") || &b[8..12] != b"WAVE" {
        return Ok(None);
    }
    let mut rate = 0u64;
    for _ in 0..WAV_CHUNKS {
        let c = head(f, 8)?;
        if c.len() < 8 {
            return Ok(None);
        }
        let size = u32le(&c[4..]);
        match &c[..4] {
            b"fmt " => {
                let fmt = head(f, 16)?;
                if fmt.len() < 16 {
                    return Ok(None);
                }
                rate = u32le(&fmt[8..]);
                f.seek(SeekFrom::Current(size as i64 + (size & 1) as i64 - 16))?;
            }
            b"data" => return Ok((rate > 0).then(|| size as f64 / rate as f64)),
            _ => {
                f.seek(SeekFrom::Current(size as i64 + (size & 1) as i64))?;
            }
        }
    }
    Ok(None)
}

/// A FLAC's duration from its STREAMINFO: total samples over the sample rate.
fn flac_duration(f: &mut impl Read) -> io::Result<Option<f64>> {
    let b = head(f, 26)?;
    if b.len() < 26 || !b.starts_with(b"fLaC") || b[4] & 0x7f != 0 {
        return Ok(None);
    }
    let rate = (u64::from(b[18]) << 12) | (u64::from(b[19]) << 4) | (u64::from(b[20]) >> 4);
    let samples = (u64::from(b[21] & 0x0f) << 32) | u32be(&b[22..]);
    Ok((rate > 0 && samples > 0).then(|| samples as f64 / rate as f64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn size(b: &[u8]) -> Option<(u64, u64)> {
        image_size(&mut Cursor::new(b.to_vec())).ok().flatten()
    }

    #[test]
    fn picture_headers() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend_from_slice(&640u32.to_be_bytes());
        png.extend_from_slice(&480u32.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]);
        assert_eq!(size(&png), Some((640, 480)));
        assert_eq!(size(b"GIF89a\x20\x03\x58\x02\0\0"), Some((800, 600)));
        let mut bmp = vec![0u8; 26];
        bmp[..2].copy_from_slice(b"BM");
        bmp[14] = 40;
        bmp[18..22].copy_from_slice(&100i32.to_le_bytes());
        bmp[22..26].copy_from_slice(&(-50i32).to_le_bytes());
        assert_eq!(size(&bmp), Some((100, 50)));
        let mut webp = vec![0u8; 30];
        webp[..4].copy_from_slice(b"RIFF");
        webp[8..16].copy_from_slice(b"WEBPVP8X");
        webp[24..27].copy_from_slice(&[0x1f, 0x03, 0]); // 800 - 1
        webp[27..30].copy_from_slice(&[0x57, 0x02, 0]); // 600 - 1
        assert_eq!(size(&webp), Some((800, 600)));
        // a JPEG with an APP1 before its baseline frame header
        let mut jpg = vec![0xff, 0xd8, 0xff, 0xe1, 0x00, 0x06, 1, 2, 3, 4, 0xff, 0xc4, 0x00, 0x03, 0, 0xff, 0xc0, 0x00, 0x11, 8];
        jpg.extend_from_slice(&[0x04, 0x38, 0x07, 0x80]);
        jpg.extend_from_slice(&[0u8; 12]);
        assert_eq!(size(&jpg), Some((1920, 1080)));
        assert_eq!(size(b"not a picture at all, sorry....."), None);
    }

    #[test]
    fn sound_headers() {
        let mut wav = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0".to_vec();
        wav.extend_from_slice(&[1, 0, 2, 0]);
        wav.extend_from_slice(&44100u32.to_le_bytes());
        wav.extend_from_slice(&176_400u32.to_le_bytes());
        wav.extend_from_slice(&[4, 0, 16, 0]);
        wav.extend_from_slice(b"LIST\x02\0\0\0ab");
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&352_800u32.to_le_bytes());
        assert_eq!(wav_duration(&mut Cursor::new(wav)).unwrap(), Some(2.0));
        let mut flac = b"fLaC\0\0\0\x22".to_vec();
        flac.extend_from_slice(&[0u8; 10]);
        // 44100 Hz (0x0AC44), 2 channels, 16 bits, 441000 samples
        flac.extend_from_slice(&[0x0a, 0xc4, 0x42, 0xf0, 0x00, 0x06, 0xba, 0xa8]);
        assert_eq!(flac_duration(&mut Cursor::new(flac)).unwrap(), Some(10.0));
    }
}
