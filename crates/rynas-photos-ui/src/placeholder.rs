//! What a tile shows before its thumbnail arrives: the photo's thumbhash (a few dozen bytes the
//! timeline sends with every photo) drawn as a blurred picture of its colours, so a fast
//! scroll shows the shapes and colours at once instead of empty cells; the thumbnail then
//! covers it. Drawn once per photo into a small BMP `data:` URL (no canvas, no decoder work
//! in the browser beyond an uncompressed bitmap), kept in a bounded cache.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// Placeholders kept; past this the cache starts again (a few KiB each).
const MAX: usize = 3000;

thread_local! {
    static CACHE: RefCell<HashMap<i64, Rc<str>>> = RefCell::new(HashMap::new());
}

/// The placeholder of photo `id` whose thumbhash is `b64` (standard base64), or `None` when
/// it has none yet or it is damaged.
pub fn url(id: i64, b64: &str) -> Option<Rc<str>> {
    if b64.is_empty() {
        return None;
    }
    if let Some(u) = CACHE.with(|c| c.borrow().get(&id).cloned()) {
        return Some(u);
    }
    let hash = decode_b64(b64)?;
    let (w, h, rgba) = thumbhash::thumb_hash_to_rgba(&hash).ok()?;
    let u: Rc<str> = Rc::from(format!("data:image/bmp;base64,{}", encode_b64(&bmp(w, h, &rgba))));
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() >= MAX {
            c.clear();
        }
        c.insert(id, u.clone());
    });
    Some(u)
}

/// A 32-bit BMP (BITMAPINFOHEADER, rows bottom-up, BGRA) of `w`×`h` RGBA pixels.
pub fn bmp(w: usize, h: usize, rgba: &[u8]) -> Vec<u8> {
    let data = w * h * 4;
    let mut out = Vec::with_capacity(54 + data);
    let le32 = |v: u32| v.to_le_bytes();
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&le32((54 + data) as u32));
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&le32(54));
    out.extend_from_slice(&le32(40));
    out.extend_from_slice(&le32(w as u32));
    out.extend_from_slice(&le32(h as u32));
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&[0; 24]);
    for y in (0..h).rev() {
        for x in 0..w {
            let p = &rgba[(y * w + x) * 4..][..4];
            out.extend_from_slice(&[p[2], p[1], p[0], 255]);
        }
    }
    out
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn encode_b64(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                s.push(ALPHABET[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

fn decode_b64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for ch in s.bytes().take_while(|&c| c != b'=') {
        let v = ALPHABET.iter().position(|&a| a == ch)? as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_both_ways() {
        for b in [&b""[..], b"f", b"fo", b"foo", b"foob", b"fooba", b"foobar"] {
            assert_eq!(decode_b64(&encode_b64(b)).unwrap(), b);
        }
        assert_eq!(encode_b64(b"foobar"), "Zm9vYmFy");
        assert_eq!(encode_b64(b"fo"), "Zm8=");
        assert!(decode_b64("a*b").is_none());
    }

    #[test]
    fn a_thumbhash_becomes_a_bitmap() {
        let rgba: Vec<u8> = (0..16 * 9).flat_map(|i| [(i * 7) as u8, 90, 200, 255]).collect();
        let hash = thumbhash::rgba_to_thumb_hash(16, 9, &rgba);
        let (w, h, px) = thumbhash::thumb_hash_to_rgba(&hash).unwrap();
        let b = bmp(w, h, &px);
        assert_eq!(&b[..2], b"BM");
        assert_eq!(b.len(), 54 + w * h * 4);
        assert!(w > h, "keeps the shape: {w}x{h}");
    }
}
