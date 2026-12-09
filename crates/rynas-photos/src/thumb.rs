//! The `thumb` stage: two renditions per photo or video, kept in the cache by the BLAKE3 of
//! the original (`docs/photos/01-architecture.md` §4, D-PH-THUMB, D-PH-DECODE, D-PH-CACHE).
//!
//! - thumb: short side 360 px (long side at most 1440), preview: short side 1440 px (long side
//!   at most 4096); never upscaled, nothing cropped; JPEG quality 80, 4:2:0, baseline, upright
//!   pixels, no metadata but the source's ICC profile when it is at most 8 KiB (larger ones are
//!   dropped; pixels are never converted). A thumbhash of the thumb is stored on the asset.
//! - JPEG: decoded with DCT scaling (1/8, 1/4, 1/2, always leaving at least 2x for the resize),
//!   CMYK/YCCK converted, at most 150 MP (50 MP progressive: its coefficients stay in memory)
//!   and 256 scans. PNG/WebP/GIF/TIFF: the first frame, at most 50 MP (25 MP at 16 bits);
//!   16 bits resized, then reduced to 8;
//!   alpha flattened onto #808080 (readable on light and dark backgrounds). EXIF orientation
//!   (from the metadata stage) applied after the resize.
//! - RAW: the largest embedded JPEG preview ([`crate::raw`]), turned as the RAW says.
//! - HEIC/HEIF/AVIF: `heif-dec` to a full-size JPEG in the private /tmp (grids, `irot`/`imir`,
//!   10 bits; 0.5 s for 12 MP on a J4125), then the JPEG path; EXIF orientation is never
//!   applied on top. Video: one ffmpeg keyframe 1 s in (autorotated; PQ/HLG tone mapped).
//! - The thumbnails another NAS left in `@eaDir` are the source when they qualify
//!   ([`eadir_usable`]): the original is then not read at all.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use fast_image_resize::images::{Image, ImageRef, TypedImage, TypedImageRef};
use fast_image_resize::pixels::U16x3;
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::ImageDecoder;

use crate::child::{self, FFMPEG, FFPROBE, HEIF_DEC};
use crate::scan::{self, Media};
use crate::{fsafe, raw};

/// The version of the recipe: bumped when the renditions are made differently (the cached
/// files carry it in their names; older ones are swept).
pub const RECIPE: i64 = 1;

pub const THUMB_SHORT: u32 = 360;
pub const THUMB_LONG: u32 = 4 * THUMB_SHORT;
pub const PREVIEW_SHORT: u32 = 1440;
pub const PREVIEW_LONG: u32 = 4096;
const QUALITY: u8 = 80;
/// Larger ICC profiles are not embedded.
const MAX_ICC: usize = 8 << 10;
/// Pixel budgets, checked from the header before decoding.
const MAX_PIXELS: u64 = 150_000_000;
const MAX_PROGRESSIVE_PIXELS: u64 = 50_000_000;
const MAX_SCANS: usize = 256;
/// PNG/WebP/GIF/TIFF are decoded whole: 50 MP (25 MP at 16 bits).
const MAX_IMAGE_PIXELS: u64 = 50_000_000;
/// Larger files are not read into memory for decoding.
const MAX_FILE: u64 = 256 << 20;
/// Allocation cap of the `image` decoders.
const MAX_ALLOC: u64 = 512 << 20;
/// What a poster PNG on ffmpeg's stdout may weigh.
const MAX_POSTER: usize = 128 << 20;
/// The background of transparent pixels.
const GRAY: u8 = 0x80;
/// A thumbnail in `@eaDir` qualifies from this short side.
pub const EADIR_MIN_SHORT: u32 = 1280;
const EADIR_XL: &str = "SYNOPHOTO_THUMB_XL.jpg";

pub const HEIF_MISSING: &str = "heif-dec not installed";
pub const FFMPEG_MISSING: &str = "ffmpeg not installed";

/// Which rendition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Which {
    Thumb,
    Preview,
}

impl Which {
    fn dir(self) -> &'static str {
        match self {
            Which::Thumb => "t",
            Which::Preview => "p",
        }
    }
    fn letter(self) -> char {
        match self {
            Which::Thumb => 't',
            Which::Preview => 'p',
        }
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

/// `<cache>/t/<h0h1>/<hash>-r<recipe>.jpg` (and `p/` for previews).
pub fn cache_path(cache: &Path, which: Which, hash: &[u8; 32]) -> PathBuf {
    let h = hex(hash);
    cache.join(which.dir()).join(&h[..2]).join(format!("{h}-r{RECIPE}.jpg"))
}

/// The entity tag of a rendition: the content never changes for a hash, a recipe and a turn.
pub fn etag(hash: &[u8; 32], which: Which, turn: u8) -> String {
    match turn {
        0 => format!("\"{}-r{RECIPE}-{}\"", hex(hash), which.letter()),
        t => format!("\"{}-r{RECIPE}-{}-t{t}\"", hex(hash), which.letter()),
    }
}

/// Quarter turns clockwise, 0 to 3, of any count (negative: counterclockwise).
pub fn quarter(turn: i64) -> u8 {
    turn.rem_euclid(4) as u8
}

/// The EXIF orientation that turns a picture by `turn` quarter turns clockwise.
pub fn turn_orientation(turn: u8) -> u8 {
    match turn % 4 {
        1 => 6,
        2 => 3,
        3 => 8,
        _ => 1,
    }
}

/// Where a rendition turned by `turn` is kept: next to the upright one, `-t<turn>` added.
pub fn turned_path(cache: &Path, which: Which, hash: &[u8; 32], turn: u8) -> PathBuf {
    let p = cache_path(cache, which, hash);
    match turn % 4 {
        0 => p,
        t => {
            let name = p.file_name().map(|n| n.to_string_lossy().replace(".jpg", &format!("-t{t}.jpg"))).unwrap_or_default();
            p.with_file_name(name)
        }
    }
}

/// The rendition of `hash` turned by `turn` quarter turns: the upright one turned and encoded
/// again on the first request, then kept (swept with it). `None` while the upright one is not
/// made; `Err` when it cannot be read.
pub fn turned(cache: &Path, which: Which, hash: &[u8; 32], turn: u8) -> Result<Option<PathBuf>, String> {
    let out = turned_path(cache, which, hash, turn);
    if turn.is_multiple_of(4) || out.is_file() {
        return Ok(out.is_file().then_some(out));
    }
    let data = match std::fs::read(cache_path(cache, which, hash)) {
        Ok(d) => d,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let src = decode_jpeg(&data, 1).map_err(|(Error::Retry(e) | Error::Fail(e))| e)?;
    let Px::Rgb8(rgb) = src.px else { return Err("JPEG: not 8 bits".into()) };
    let (rgb, w, h) = orient(rgb, src.w, src.h, turn_orientation(turn));
    let jpeg = encode(&rgb, w, h, src.icc.as_deref()).map_err(|(Error::Retry(e) | Error::Fail(e))| e)?;
    store(&out, &jpeg).map_err(|e| e.to_string())?;
    Ok(Some(out))
}

/// A thumbhash turned by `turn` quarter turns clockwise; `None` when it cannot be read.
pub fn turn_thumbhash(hash: &[u8], turn: i64) -> Option<Vec<u8>> {
    let o = turn_orientation(quarter(turn));
    if o == 1 {
        return Some(hash.to_vec());
    }
    let (w, h, rgba) = thumbhash::thumb_hash_to_rgba(hash).ok()?;
    let rgb: Vec<u8> = rgba.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect();
    let (rgb, w, h) = orient(rgb, w as u32, h as u32, o);
    let rgba: Vec<u8> = rgb.as_chunks::<3>().0.iter().flat_map(|p| [p[0], p[1], p[2], 255]).collect();
    Some(thumbhash::rgba_to_thumb_hash(w as usize, h as usize, &rgba))
}

/// The private temporary folder of the helper programs' output.
fn tmp_dir(cache: &Path) -> PathBuf {
    cache.join("tmp")
}

/// Empties the temporary folder (what a stopped daemon left).
pub fn clean_tmp(cache: &Path) {
    if let Ok(rd) = std::fs::read_dir(tmp_dir(cache)) {
        for e in rd.flatten() {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Thumb jobs running at once: half the cores (at least one), one on a machine with less
/// than 3 GiB of memory (big images allocate a lot).
pub fn slots() -> usize {
    let cores = (std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) / 2).max(1);
    // SAFETY: zeroed out-parameter of sysinfo(2) (/proc/meminfo is hidden by ProcSubset=pid)
    let mem = unsafe {
        let mut si: libc::sysinfo = std::mem::zeroed();
        if libc::sysinfo(&mut si) == 0 { si.totalram as u64 * u64::from(si.mem_unit.max(1)) } else { 0 }
    };
    if mem > 0 && mem < 3 << 30 { 1 } else { cores }
}

/// What a thumb job is given.
#[derive(Debug, Clone)]
pub struct Input {
    pub rel: String,
    pub orientation: Option<u8>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_ms: Option<i64>,
    pub mtime: i64,
    pub hash: [u8; 32],
}

/// The renditions are in the cache.
#[derive(Debug, Clone, PartialEq)]
pub struct Made {
    pub thumbhash: Vec<u8>,
    pub thumb: (u32, u32),
    pub preview: (u32, u32),
}

/// How a job ended: made, or failed for good (the reason goes to `thumb_error`).
#[derive(Debug)]
pub enum Outcome {
    Made(Made),
    Failed(String),
}

/// Why a step stopped: worth another attempt (I/O) or not (the file cannot be rendered).
#[derive(Debug)]
pub(crate) enum Error {
    Retry(String),
    Fail(String),
}

fn fail(e: impl std::fmt::Display) -> Error {
    Error::Fail(e.to_string())
}

fn retry(e: impl std::fmt::Display) -> Error {
    Error::Retry(e.to_string())
}

/// Decoded pixels, RGB, alpha flattened.
pub(crate) struct Src {
    w: u32,
    h: u32,
    px: Px,
    icc: Option<Vec<u8>>,
}

pub(crate) enum Px {
    Rgb8(Vec<u8>),
    Rgb16(Vec<u16>),
}

/// Whether an EXIF orientation swaps width and height.
pub fn swaps(o: u8) -> bool {
    (5..=8).contains(&o)
}

/// The size as shown.
pub fn upright(w: u32, h: u32, o: u8) -> (u32, u32) {
    if swaps(o) { (h, w) } else { (w, h) }
}

/// `w`x`h` scaled to a short side of `short`, the long side at most `long`; never upscaled.
pub fn fit(w: u32, h: u32, short: u32, long: u32) -> (u32, u32) {
    let (s, l) = (f64::from(w.min(h).max(1)), f64::from(w.max(h).max(1)));
    let k = (f64::from(short) / s).min(f64::from(long) / l).min(1.0);
    (((f64::from(w) * k).round() as u32).max(1), ((f64::from(h) * k).round() as u32).max(1))
}

/// The DCT scaling denominator for a shrink factor (the libvips rule: the decoder halves at
/// most until 2x is left for the resize).
pub fn dct_denominator(shrink: f64) -> u32 {
    if shrink >= 16.0 {
        8
    } else if shrink >= 8.0 {
        4
    } else if shrink >= 4.0 {
        2
    } else {
        1
    }
}

/// The scans of a JPEG (SOS markers), counting up to `limit` + 1.
pub(crate) fn count_scans(d: &[u8], limit: usize) -> usize {
    let mut i = 2;
    let mut n = 0;
    while i + 4 <= d.len() {
        if d[i] != 0xFF {
            i += 1;
            continue;
        }
        let m = d[i + 1];
        match m {
            0xFF => i += 1,
            0x01 | 0xD0..=0xD8 => i += 2,
            0xD9 => break,
            _ => {
                let len = usize::from(u16::from_be_bytes([d[i + 2], d[i + 3]]));
                i += 2 + len;
                if m == 0xDA {
                    n += 1;
                    if n > limit {
                        break;
                    }
                    // the entropy-coded data, up to the next marker
                    while i + 1 < d.len() && !(d[i] == 0xFF && d[i + 1] != 0 && !(0xD0..=0xD7).contains(&d[i + 1])) {
                        i += 1;
                    }
                }
            }
        }
    }
    n
}

/// Decodes a JPEG for renditions turned by `o`: DCT-scaled for the preview's size.
pub(crate) fn decode_jpeg(data: &[u8], o: u8) -> Result<Src, Error> {
    let mut d = jpeg_decoder::Decoder::new(data);
    d.read_info().map_err(|e| fail(format!("JPEG: {e}")))?;
    let info = d.info().ok_or_else(|| fail("JPEG: no frame"))?;
    let (w, h) = (u32::from(info.width), u32::from(info.height));
    let pixels = u64::from(w) * u64::from(h);
    let progressive = info.coding_process == jpeg_decoder::CodingProcess::DctProgressive;
    if pixels > MAX_PIXELS || (progressive && pixels > MAX_PROGRESSIVE_PIXELS) {
        return Err(fail(format!("JPEG of {w}x{h}: too large")));
    }
    if progressive && count_scans(data, MAX_SCANS) > MAX_SCANS {
        return Err(fail("JPEG: too many scans"));
    }
    let (uw, uh) = upright(w, h, o);
    let (pw, ph) = fit(uw, uh, PREVIEW_SHORT, PREVIEW_LONG);
    let (tw, th) = if swaps(o) { (ph, pw) } else { (pw, ph) };
    let shrink = (f64::from(w) / f64::from(tw)).min(f64::from(h) / f64::from(th));
    let denom = dct_denominator(shrink);
    if denom > 1 {
        d.scale(w.div_ceil(denom) as u16, h.div_ceil(denom) as u16).map_err(|e| fail(format!("JPEG: {e}")))?;
    }
    d.set_max_decoding_buffer_size((MAX_PIXELS * 4) as usize);
    let px = d.decode().map_err(|e| fail(format!("JPEG: {e}")))?;
    let info = d.info().ok_or_else(|| fail("JPEG: no frame"))?;
    let (w, h) = (u32::from(info.width), u32::from(info.height));
    let n = w as usize * h as usize;
    let rgb = match info.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => px,
        jpeg_decoder::PixelFormat::L8 => px.iter().take(n).flat_map(|&v| [v, v, v]).collect(),
        // the decoder gives ink amounts (Adobe's inverted CMYK and YCCK undone)
        jpeg_decoder::PixelFormat::CMYK32 => px
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| {
                let k = 255 - u32::from(p[3]);
                [0, 1, 2].map(|i| ((255 - u32::from(p[i])) * k / 255) as u8)
            })
            .collect(),
        jpeg_decoder::PixelFormat::L16 => return Err(fail("JPEG: 12-bit samples not supported")),
    };
    if rgb.len() < n * 3 {
        return Err(fail("JPEG: short pixel data"));
    }
    Ok(Src { w, h, px: Px::Rgb8(rgb), icc: d.icc_profile() })
}

/// The size of a JPEG from its header only.
fn jpeg_size(data: &[u8]) -> Option<(u32, u32)> {
    let mut d = jpeg_decoder::Decoder::new(data);
    d.read_info().ok()?;
    d.info().map(|i| (u32::from(i.width), u32::from(i.height)))
}

/// Alpha over [`GRAY`], 8 bits.
fn flatten8(rgba: &[u8]) -> Vec<u8> {
    let g = u32::from(GRAY);
    rgba.as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| {
            let a = u32::from(p[3]);
            [0, 1, 2].map(|i| ((u32::from(p[i]) * a + g * (255 - a) + 127) / 255) as u8)
        })
        .collect()
}

/// Alpha over [`GRAY`], 16 bits.
fn flatten16(rgba: &[u16]) -> Vec<u16> {
    let g = u64::from(GRAY) * 257;
    rgba.as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| {
            let a = u64::from(p[3]);
            [0, 1, 2].map(|i| ((u64::from(p[i]) * a + g * (65535 - a) + 32767) / 65535) as u16)
        })
        .collect()
}

/// PNG, WebP, GIF or TIFF through the `image` crate (first frame).
pub(crate) fn decode_image<R: io::BufRead + io::Seek>(reader: R, format: Option<image::ImageFormat>) -> Result<Src, Error> {
    let mut r = image::ImageReader::new(reader);
    match format {
        Some(f) => r.set_format(f),
        None => r = r.with_guessed_format().map_err(retry)?,
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(65535);
    limits.max_image_height = Some(65535);
    limits.max_alloc = Some(MAX_ALLOC);
    r.limits(limits);
    let mut dec = r.into_decoder().map_err(fail)?;
    let (w, h) = dec.dimensions();
    // decoded whole and converted once: tighter than JPEG's budget, tighter still at 16 bits
    let ct = dec.color_type();
    let cap = if ct.bits_per_pixel() / u16::from(ct.channel_count().max(1)) > 8 { MAX_IMAGE_PIXELS / 2 } else { MAX_IMAGE_PIXELS };
    if u64::from(w) * u64::from(h) > cap {
        return Err(fail(format!("image of {w}x{h}: too large")));
    }
    let icc = dec.icc_profile().ok().flatten();
    let img = image::DynamicImage::from_decoder(dec).map_err(fail)?;
    let (w, h) = (img.width(), img.height());
    let c = img.color();
    let deep = c.bits_per_pixel() / u16::from(c.channel_count().max(1)) > 8;
    let px = if deep {
        Px::Rgb16(flatten16(&img.into_rgba16().into_raw()))
    } else if c.has_alpha() {
        Px::Rgb8(flatten8(&img.into_rgba8().into_raw()))
    } else {
        Px::Rgb8(img.into_rgb8().into_raw())
    };
    Ok(Src { w, h, px, icc })
}

fn resize_options() -> ResizeOptions {
    ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3))
}

/// RGB 8 bits to `tw`x`th`.
fn resize8(buf: &[u8], w: u32, h: u32, tw: u32, th: u32) -> Result<Vec<u8>, Error> {
    if (w, h) == (tw, th) {
        return Ok(buf.to_vec());
    }
    let src = ImageRef::new(w, h, buf, PixelType::U8x3).map_err(fail)?;
    let mut dst = Image::new(tw, th, PixelType::U8x3);
    Resizer::new().resize(&src, &mut dst, &resize_options()).map_err(fail)?;
    Ok(dst.into_vec())
}

/// RGB 16 bits to `tw`x`th`, then 8 bits.
fn resize16(buf: &[u16], w: u32, h: u32, tw: u32, th: u32) -> Result<Vec<u8>, Error> {
    let px: Vec<U16x3> = buf.as_chunks::<3>().0.iter().map(|c| U16x3::new(*c)).collect();
    let src = TypedImageRef::new(w, h, &px[..]).map_err(fail)?;
    let mut dst = TypedImage::<U16x3>::new(tw, th);
    Resizer::new().resize_typed(&src, &mut dst, &resize_options()).map_err(fail)?;
    Ok(dst.pixels().iter().flat_map(|p| p.0.map(|v| ((u32::from(v) * 255 + 32767) / 65535) as u8)).collect())
}

/// Applies EXIF orientation `o` to RGB pixels: the 8 values, mirrored ones included.
pub fn orient(buf: Vec<u8>, w: u32, h: u32, o: u8) -> (Vec<u8>, u32, u32) {
    if !(2..=8).contains(&o) {
        return (buf, w, h);
    }
    let (dw, dh) = upright(w, h, o);
    let (w, h) = (w as usize, h as usize);
    let mut out = vec![0u8; buf.len()];
    for y in 0..dh as usize {
        for x in 0..dw as usize {
            let (sx, sy) = match o {
                2 => (w - 1 - x, y),
                3 => (w - 1 - x, h - 1 - y),
                4 => (x, h - 1 - y),
                5 => (y, x),
                6 => (y, h - 1 - x),
                7 => (w - 1 - y, h - 1 - x),
                _ => (w - 1 - y, x),
            };
            let s = (sy * w + sx) * 3;
            let d = (y * dw as usize + x) * 3;
            out[d..d + 3].copy_from_slice(&buf[s..s + 3]);
        }
    }
    (out, dw, dh)
}

/// The thumbhash of RGB pixels, from a downscale that fits 100x100.
pub fn thumbhash_of(rgb: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
    let k = (100.0 / f64::from(w.max(1))).min(100.0 / f64::from(h.max(1))).min(1.0);
    let (sw, sh) = (((f64::from(w) * k).round() as u32).clamp(1, 100), ((f64::from(h) * k).round() as u32).clamp(1, 100));
    let small = match resize8(rgb, w, h, sw, sh) {
        Ok(s) => s,
        Err(Error::Retry(e) | Error::Fail(e)) => return Err(e),
    };
    let rgba: Vec<u8> = small.as_chunks::<3>().0.iter().flat_map(|p| [p[0], p[1], p[2], 255]).collect();
    Ok(thumbhash::rgba_to_thumb_hash(sw as usize, sh as usize, &rgba))
}

/// A baseline JPEG, quality 80, 4:2:0, the ICC profile when small.
fn encode(rgb: &[u8], w: u32, h: u32, icc: Option<&[u8]>) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    let mut e = jpeg_encoder::Encoder::new(&mut out, QUALITY);
    e.set_sampling_factor(jpeg_encoder::SamplingFactor::F_2_2);
    if let Some(p) = icc.filter(|p| !p.is_empty() && p.len() <= MAX_ICC) {
        e.add_icc_profile(p).map_err(fail)?;
    }
    e.encode(rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb).map_err(fail)?;
    Ok(out)
}

/// Both renditions encoded.
pub(crate) struct Rendered {
    preview: Vec<u8>,
    thumb: Vec<u8>,
    made: Made,
}

/// Source pixels to both renditions, turned by `o` after the resize.
pub(crate) fn render(src: Src, o: u8) -> Result<Rendered, Error> {
    let (uw, uh) = upright(src.w, src.h, o);
    let (pw, ph) = fit(uw, uh, PREVIEW_SHORT, PREVIEW_LONG);
    let (tw, th) = fit(uw, uh, THUMB_SHORT, THUMB_LONG);
    let (rw, rh) = if swaps(o) { (ph, pw) } else { (pw, ph) };
    let stored = match &src.px {
        Px::Rgb8(b) => resize8(b, src.w, src.h, rw, rh)?,
        Px::Rgb16(b) => resize16(b, src.w, src.h, rw, rh)?,
    };
    drop(src.px);
    let (preview, pw, ph) = orient(stored, rw, rh, o);
    let thumb = resize8(&preview, pw, ph, tw, th)?;
    let thumbhash = thumbhash_of(&thumb, tw, th).map_err(Error::Fail)?;
    let icc = src.icc.as_deref();
    Ok(Rendered {
        preview: encode(&preview, pw, ph, icc)?,
        thumb: encode(&thumb, tw, th, icc)?,
        made: Made { thumbhash, thumb: (tw, th), preview: (pw, ph) },
    })
}

/// Reads a whole file, at most [`MAX_FILE`].
fn read_all(f: &File) -> Result<Vec<u8>, Error> {
    let len = f.metadata().map_err(retry)?.len();
    if len > MAX_FILE {
        return Err(fail("file too large to render"));
    }
    let mut data = Vec::with_capacity(len as usize);
    f.take(MAX_FILE).read_to_end(&mut data).map_err(retry)?;
    Ok(data)
}

/// Whether a thumbnail found in `@eaDir` may stand for the original: written after it (the
/// format of `SYNOINDEX_MEDIA_INFO` is not known, so its modification time is what tells), the
/// aspect ratio of the upright original within 2% (a video's either way round: its stored
/// size may be before rotation), and a short side of at least [`EADIR_MIN_SHORT`].
pub fn eadir_usable(orig: Option<(u32, u32)>, video: bool, orig_mtime: i64, xl: (u32, u32), xl_mtime: i64) -> bool {
    let Some((ow, oh)) = orig else { return false };
    if xl_mtime <= orig_mtime || xl.0.min(xl.1) < EADIR_MIN_SHORT || ow == 0 || oh == 0 {
        return false;
    }
    if video {
        return raw::same_aspect((ow, oh), xl);
    }
    let (a, b) = (f64::from(xl.0) / f64::from(xl.1.max(1)), f64::from(ow) / f64::from(oh));
    (a - b).abs() / b <= 0.02
}

/// `<dir>/@eaDir/<name>/SYNOPHOTO_THUMB_XL.jpg` of `<dir>/<name>`.
fn eadir_rel(rel: &str) -> String {
    match rel.rsplit_once('/') {
        Some((dir, name)) => format!("{dir}/@eaDir/{name}/{EADIR_XL}"),
        None => format!("@eaDir/{rel}/{EADIR_XL}"),
    }
}

/// The `@eaDir` thumbnail as the source, when it qualifies (opened beneath the root, no links).
fn eadir_source(root: &OwnedFd, job: &Input, video: bool) -> Option<Src> {
    let f = fsafe::open_beneath(root.as_fd(), &eadir_rel(&job.rel)).ok()?;
    let mtime = f.metadata().ok()?.mtime();
    let data = read_all(&f).ok()?;
    let xl = jpeg_size(&data)?;
    let orig = match (job.width, job.height) {
        (Some(w), Some(h)) if video => Some((w, h)),
        (Some(w), Some(h)) => Some(upright(w, h, job.orientation.unwrap_or(1))),
        _ => None,
    };
    if !eadir_usable(orig, video, job.mtime, xl, mtime) {
        return None;
    }
    decode_jpeg(&data, 1).ok()
}


/// Removes a file when dropped.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn tid() -> i64 {
    // SAFETY: a plain syscall
    unsafe { libc::syscall(libc::SYS_gettid) }
}

fn heif(f: &File, cache: &Path, job: &Input) -> Result<Src, Error> {
    if !child::installed(HEIF_DEC) {
        return Err(fail(HEIF_MISSING));
    }
    // the full-size JPEG in /tmp: the unit's private /tmp, in memory on Debian 13 (tmpfs)
    let _ = cache;
    let out = TempFile(std::env::temp_dir().join(format!("rynas-photos-{}-{}-{}.jpg", &hex(&job.hash)[..16], std::process::id(), tid())));
    let r = child::run(HEIF_DEC, &child::heif_args(&out.0), f, child::PHOTO_TIMEOUT, 64 << 10).map_err(retry)?;
    if r.timed_out {
        return Err(retry(r.why(HEIF_DEC)));
    }
    if !r.ok {
        return Err(fail(r.why(HEIF_DEC)));
    }
    let data = std::fs::read(&out.0).map_err(retry)?;
    // upright already (heif-dec applies irot/imir and writes orientation 1)
    decode_jpeg(&data, 1)
}

fn video(f: &File, job: &Input) -> Result<Src, Error> {
    if !child::installed(FFMPEG) {
        return Err(fail(FFMPEG_MISSING));
    }
    let probe = if child::installed(FFPROBE) {
        child::run(FFPROBE, &child::ffprobe_args(), f, child::VIDEO_TIMEOUT, 4096)
            .ok()
            .filter(|r| r.ok)
            .map(|r| child::probe(&String::from_utf8_lossy(&r.stdout)))
            .unwrap_or_default()
    } else {
        child::Probe::default()
    };
    let hdr = probe.hdr;
    let at = child::poster_time(job.duration_ms);
    // tone mapping and the seek dropped in turn when they give nothing
    let mut tries = vec![(at, hdr)];
    if hdr {
        tries.push((at, false));
    }
    if at > 0.0 {
        tries.push((0.0, hdr));
        if hdr {
            tries.push((0.0, false));
        }
    }
    let mut why = String::from("ffmpeg: no frame");
    for (t, tonemap) in tries {
        let r = child::run(FFMPEG, &child::ffmpeg_args(t, tonemap, probe.color_fix.as_deref()), f, child::VIDEO_TIMEOUT, MAX_POSTER).map_err(retry)?;
        if r.timed_out {
            return Err(retry(r.why(FFMPEG)));
        }
        if r.ok && !r.stdout.is_empty() {
            return decode_image(io::Cursor::new(r.stdout), Some(image::ImageFormat::Png));
        }
        if !r.ok {
            why = r.why(FFMPEG);
        }
    }
    Err(fail(why))
}

/// A picture the in-process decoder refuses, through ffmpeg (a damaged JPEG: what it can
/// read); `why` stays the reason when ffmpeg gives nothing either.
fn still(f: &File, why: String) -> Result<Src, Error> {
    if !child::installed(FFMPEG) {
        return Err(Error::Fail(why));
    }
    let r = child::run(FFMPEG, &child::ffmpeg_still_args(), f, child::PHOTO_TIMEOUT, MAX_POSTER).map_err(retry)?;
    if r.timed_out {
        return Err(retry(r.why(FFMPEG)));
    }
    if r.ok && !r.stdout.is_empty() {
        return decode_image(io::Cursor::new(r.stdout), Some(image::ImageFormat::Png));
    }
    Err(Error::Fail(why))
}

/// Writes a cache file all at once (temporary name, then rename), 0600.
fn store(path: &Path, data: &[u8]) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    std::fs::DirBuilder::new().mode(0o700).recursive(true).create(dir)?;
    let tmp = path.with_extension(format!("jpg.tmp{}-{}", std::process::id(), tid()));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .and_then(|mut f| f.write_all(data))
        .and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Both files already in the cache (the same content elsewhere, or made before): their sizes
/// and the thumbhash, from the small file.
fn from_cache(cache: &Path, hash: &[u8; 32]) -> Option<Made> {
    let t = std::fs::read(cache_path(cache, Which::Thumb, hash)).ok()?;
    let p = File::open(cache_path(cache, Which::Preview, hash)).ok()?;
    let preview = raw::jpeg_frame(&p, 0, p.metadata().ok()?.len())?;
    let src = decode_jpeg(&t, 1).ok()?;
    let Px::Rgb8(rgb) = &src.px else { return None };
    let thumbhash = thumbhash_of(rgb, src.w, src.h).ok()?;
    Some(Made { thumbhash, thumb: (src.w, src.h), preview })
}

/// Makes (or finds) the renditions of the file `rel` below `root`. `Err` is worth a retry.
pub fn make(root: &OwnedFd, cache: &Path, job: &Input) -> Result<Outcome, String> {
    if let Some(m) = from_cache(cache, &job.hash) {
        return Ok(Outcome::Made(m));
    }
    let name = job.rel.rsplit('/').next().unwrap_or(&job.rel);
    let Some(media) = scan::media(name) else { return Ok(Outcome::Failed("not a photo or a video".into())) };
    let ext = scan::ext(name).unwrap_or_default();
    let o = job.orientation.unwrap_or(1);
    let made = (|| -> Result<Rendered, Error> {
        if let Some(src) = eadir_source(root, job, media == Media::Video) {
            return render(src, 1);
        }
        let f = fsafe::open_beneath(root.as_fd(), &job.rel).map_err(|e| retry(format!("{}: {e}", job.rel)))?;
        match media {
            Media::Video => render(video(&f, job)?, 1),
            Media::Raw => {
                let sensor = job.width.zip(job.height);
                let data = raw::preview(&f, sensor, THUMB_SHORT).map_err(Error::Fail)?;
                render(decode_jpeg(&data, o)?, o)
            }
            Media::Photo => {
                // by content, not by name: a HEIC exported as .jpg is still a HEIC, a JPEG
                // named .png still a JPEG
                let mut head = [0u8; 64];
                let n = std::os::unix::fs::FileExt::read_at(&f, &mut head, 0).unwrap_or(0);
                let sniffed = crate::meta::sniff(&head[..n]);
                if sniffed.map_or(matches!(ext.as_str(), "heic" | "heif" | "avif"), crate::meta::is_heif) {
                    return render(heif(&f, cache, job)?, 1);
                }
                let data = read_all(&f)?;
                if sniffed == Some("image/jpeg") {
                    match decode_jpeg(&data, o) {
                        Ok(src) => render(src, o),
                        // damaged data after a sound header (not one refused for its size): what
                        // ffmpeg can read of it
                        Err(Error::Fail(why)) if jpeg_size(&data).is_some_and(|(w, h)| u64::from(w) * u64::from(h) <= MAX_PROGRESSIVE_PIXELS) => {
                            render(still(&f, why)?, o)
                        }
                        Err(e) => Err(e),
                    }
                } else {
                    render(decode_image(io::Cursor::new(data), None)?, o)
                }
            }
        }
    })();
    match made {
        Ok(r) => {
            store(&cache_path(cache, Which::Preview, &job.hash), &r.preview).map_err(|e| format!("cache: {e}"))?;
            store(&cache_path(cache, Which::Thumb, &job.hash), &r.thumb).map_err(|e| format!("cache: {e}"))?;
            Ok(Outcome::Made(r.made))
        }
        Err(Error::Retry(e)) => Err(e),
        Err(Error::Fail(e)) => Ok(Outcome::Failed(e)),
    }
}

/// Deletes the cache files no asset needs any more: of a hash not in `keep`, or of another
/// recipe; leftover temporary files. Files newer than a minute before `started` stay (a job
/// may have just written them). At most `budget` entries are looked at. Returns how many
/// files were removed.
pub fn sweep(cache: &Path, keep: &HashSet<[u8; 32]>, started: SystemTime, budget: usize) -> usize {
    fn rm(p: &Path) -> usize {
        usize::from(std::fs::remove_file(p).is_ok())
    }
    let young = started - Duration::from_secs(60);
    let stale_tmp = started - Duration::from_secs(3600);
    let mut seen = 0;
    let mut removed = 0;
    for which in [Which::Thumb, Which::Preview] {
        let Ok(top) = std::fs::read_dir(cache.join(which.dir())) else { continue };
        for sub in top.flatten() {
            let Ok(rd) = std::fs::read_dir(sub.path()) else { continue };
            for e in rd.flatten() {
                seen += 1;
                if seen > budget {
                    return removed;
                }
                let Ok(md) = e.metadata() else { continue };
                if !md.is_file() {
                    continue;
                }
                let modified = md.modified().unwrap_or(started);
                let name = e.file_name();
                let name = name.to_string_lossy();
                if name.contains(".tmp") {
                    if modified < stale_tmp {
                        removed += rm(&e.path());
                    }
                    continue;
                }
                if modified >= young {
                    continue;
                }
                // a turned rendition goes with its upright one
                let wanted = name
                    .strip_suffix(".jpg")
                    .map(|s| s.strip_suffix("-t1").or_else(|| s.strip_suffix("-t2")).or_else(|| s.strip_suffix("-t3")).unwrap_or(s))
                    .and_then(|s| s.split_once("-r"))
                    .and_then(|(h, r)| Some((unhex(h)?, r.parse::<i64>().ok()?)))
                    .is_some_and(|(h, r)| r == RECIPE && keep.contains(&h));
                if !wanted {
                    removed += rm(&e.path());
                }
            }
        }
    }
    if let Ok(rd) = std::fs::read_dir(tmp_dir(cache)) {
        for e in rd.flatten() {
            if e.metadata().and_then(|m| m.modified()).is_ok_and(|m| m < stale_tmp) {
                removed += rm(&e.path());
            }
        }
    }
    removed
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A JPEG of `w`x`h`: the left half red, the right half blue.
    pub(crate) fn halves_jpeg(w: u16, h: u16) -> Vec<u8> {
        let mut rgb = Vec::with_capacity(usize::from(w) * usize::from(h) * 3);
        for _y in 0..h {
            for x in 0..w {
                rgb.extend(if x < w / 2 { [255, 0, 0] } else { [0, 0, 255] });
            }
        }
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, 90).encode(&rgb, w, h, jpeg_encoder::ColorType::Rgb).unwrap();
        out
    }

    fn rgb8(src: &Src) -> &[u8] {
        match &src.px {
            Px::Rgb8(b) => b,
            Px::Rgb16(_) => panic!("8 bits expected"),
        }
    }

    fn near(a: &[u8], b: [u8; 3]) -> bool {
        a.iter().zip(b).all(|(x, y)| (i32::from(*x) - i32::from(y)).abs() < 40)
    }

    #[test]
    fn sizes_and_scaling() {
        assert_eq!(fit(4000, 3000, PREVIEW_SHORT, PREVIEW_LONG), (1920, 1440));
        assert_eq!(fit(4000, 3000, THUMB_SHORT, THUMB_LONG), (480, 360));
        // never upscaled, nothing cropped: a panorama is capped by its long side
        assert_eq!(fit(200, 100, THUMB_SHORT, THUMB_LONG), (200, 100));
        assert_eq!(fit(10000, 1000, THUMB_SHORT, THUMB_LONG), (1440, 144));
        assert_eq!(upright(4000, 3000, 6), (3000, 4000));
        assert_eq!((dct_denominator(20.0), dct_denominator(9.0), dct_denominator(4.0), dct_denominator(3.9)), (8, 4, 2, 1));
        // a 24 MP JPEG for a 1440 preview: 4000/1440 = 2.8, decoded at full size
        assert_eq!(dct_denominator(4000.0 / 1440.0), 1);
    }

    #[test]
    fn decodes_turns_and_renders_a_jpeg() {
        let j = halves_jpeg(200, 100);
        assert_eq!(count_scans(&j, 10), 1);
        let src = decode_jpeg(&j, 6).unwrap();
        assert_eq!((src.w, src.h), (200, 100));
        // orientation 6: turned a quarter clockwise, the left (red) half on top
        let (px, w, h) = orient(rgb8(&src).to_vec(), 200, 100, 6);
        assert_eq!((w, h), (100, 200));
        assert!(near(&px[(10 * 100 + 50) * 3..][..3], [255, 0, 0]), "top is red");
        assert!(near(&px[(190 * 100 + 50) * 3..][..3], [0, 0, 255]), "bottom is blue");
        let r = render(src, 6).unwrap();
        assert_eq!((r.made.preview, r.made.thumb), ((100, 200), (100, 200)));
        assert!(!r.made.thumbhash.is_empty());
        let back = decode_jpeg(&r.thumb, 1).unwrap();
        assert_eq!((back.w, back.h), (100, 200));
        assert!(near(&rgb8(&back)[(10 * 100 + 50) * 3..][..3], [255, 0, 0]));
        // mirrored values: 2 swaps left and right, 5 transposes
        let (px, ..) = orient(vec![1, 1, 1, 2, 2, 2], 2, 1, 2);
        assert_eq!(px, [2, 2, 2, 1, 1, 1]);
        let (px, w, h) = orient(vec![1, 1, 1, 2, 2, 2], 2, 1, 5);
        assert_eq!((px, w, h), (vec![1, 1, 1, 2, 2, 2], 1, 2));
        let (px, ..) = orient(vec![1, 1, 1, 2, 2, 2], 2, 1, 8);
        assert_eq!(px, [2, 2, 2, 1, 1, 1], "8: the right column on top");
    }

    #[test]
    fn flattens_alpha_and_reduces_16_bits() {
        let img = image::RgbaImage::from_raw(2, 1, vec![255, 0, 0, 255, 0, 0, 0, 0]).unwrap();
        let mut png = io::Cursor::new(Vec::new());
        img.write_to(&mut png, image::ImageFormat::Png).unwrap();
        png.set_position(0);
        let src = decode_image(png, None).unwrap();
        assert_eq!(rgb8(&src), [255, 0, 0, GRAY, GRAY, GRAY]);

        let img = image::ImageBuffer::<image::Rgba<u16>, Vec<u16>>::from_raw(2, 2, [65535, 0, 0, 65535].repeat(4)).unwrap();
        let mut png = io::Cursor::new(Vec::new());
        img.write_to(&mut png, image::ImageFormat::Png).unwrap();
        png.set_position(0);
        let src = decode_image(png, Some(image::ImageFormat::Png)).unwrap();
        assert!(matches!(src.px, Px::Rgb16(_)));
        let r = render(src, 1).unwrap();
        assert_eq!(r.made.thumb, (2, 2));
        let back = decode_jpeg(&r.thumb, 1).unwrap();
        assert!(near(&rgb8(&back)[..3], [255, 0, 0]));
    }

    #[test]
    fn cache_names_carry_the_recipe() {
        let h = [0xabu8; 32];
        let p = cache_path(Path::new("/c"), Which::Thumb, &h);
        assert_eq!(p, PathBuf::from(format!("/c/t/ab/{}-r{RECIPE}.jpg", "ab".repeat(32))));
        assert!(cache_path(Path::new("/c"), Which::Preview, &h).starts_with("/c/p/ab"));
        assert_eq!(etag(&h, Which::Preview, 0), format!("\"{}-r{RECIPE}-p\"", "ab".repeat(32)));
        assert_eq!(etag(&h, Which::Preview, 3), format!("\"{}-r{RECIPE}-p-t3\"", "ab".repeat(32)));
        assert_eq!(turned_path(Path::new("/c"), Which::Thumb, &h, 1), PathBuf::from(format!("/c/t/ab/{}-r{RECIPE}-t1.jpg", "ab".repeat(32))));
        assert_eq!(turned_path(Path::new("/c"), Which::Thumb, &h, 0), p);
        assert_eq!(unhex(&hex(&h)), Some(h));
        assert_eq!((quarter(-1), quarter(5), quarter(0)), (3, 1, 0));
        assert_eq!((turn_orientation(1), turn_orientation(2), turn_orientation(3), turn_orientation(0)), (6, 3, 8, 1));
    }

    #[test]
    fn turned_renditions_are_made_once_and_swept_with_theirs() {
        let d = tempfile::tempdir().unwrap();
        let cache = d.path();
        let h = [7u8; 32];
        assert_eq!(turned(cache, Which::Thumb, &h, 1).unwrap(), None, "the upright one is not made yet");
        // 40x20: the left half red, the right half blue
        store(&cache_path(cache, Which::Thumb, &h), &halves_jpeg(40, 20)).unwrap();
        let p = turned(cache, Which::Thumb, &h, 1).unwrap().unwrap();
        assert_eq!(p, turned_path(cache, Which::Thumb, &h, 1));
        let src = decode_jpeg(&std::fs::read(&p).unwrap(), 1).unwrap();
        // a quarter clockwise: 20x40, red on top
        assert_eq!((src.w, src.h), (20, 40));
        assert!(near(&rgb8(&src)[..3], [255, 0, 0]));
        let last = (src.w * src.h * 3) as usize;
        assert!(near(&rgb8(&src)[last - 3..], [0, 0, 255]));
        // the thumbhash turns too: its picture swaps width and height
        let th = thumbhash_of(&[0u8; 40 * 20 * 3], 40, 20).unwrap();
        let (w0, h0, _) = thumbhash::thumb_hash_to_rgba(&th).unwrap();
        let (w1, h1, _) = thumbhash::thumb_hash_to_rgba(&turn_thumbhash(&th, 1).unwrap()).unwrap();
        assert!(w0 > h0 && w1 < h1, "{w0}x{h0} then {w1}x{h1}");
        // swept with its upright one, kept while that is wanted
        let old = SystemTime::now() + Duration::from_secs(3600);
        assert_eq!(sweep(cache, &HashSet::from([h]), old, 100), 0);
        assert!(p.is_file());
        assert_eq!(sweep(cache, &HashSet::new(), old, 100), 2);
        assert!(!p.is_file());
    }

    #[test]
    fn eadir_rules() {
        let orig = Some((4000, 3000));
        assert!(eadir_usable(orig, false, 100, (1707, 1280), 200));
        assert!(!eadir_usable(orig, false, 100, (1707, 1280), 100), "not newer");
        assert!(!eadir_usable(orig, false, 100, (1280, 960), 200), "too small");
        assert!(!eadir_usable(orig, false, 100, (1280, 1707), 200), "turned the other way");
        assert!(!eadir_usable(None, false, 100, (1707, 1280), 200), "original size unknown");
        assert!(eadir_usable(Some((1080, 1920)), true, 100, (2276, 1280), 200), "a video either way round");
        assert_eq!(eadir_rel("2024/a.jpg"), "2024/@eaDir/a.jpg/SYNOPHOTO_THUMB_XL.jpg");
        assert_eq!(eadir_rel("a.jpg"), "@eaDir/a.jpg/SYNOPHOTO_THUMB_XL.jpg");
    }

    #[test]
    fn makes_finds_and_sweeps() {
        let d = tempfile::tempdir().unwrap();
        let lib = d.path().join("lib");
        let cache = d.path().join("cache");
        std::fs::create_dir_all(lib.join("2024")).unwrap();
        std::fs::write(lib.join("2024/a.jpg"), halves_jpeg(800, 600)).unwrap();
        std::fs::write(lib.join("2024/b.cr3"), b"not a tiff").unwrap();
        let root = fsafe::open_root(&lib).unwrap();
        let job = Input {
            rel: "2024/a.jpg".into(),
            orientation: Some(8),
            width: Some(800),
            height: Some(600),
            duration_ms: None,
            mtime: 1,
            hash: [7; 32],
        };
        let Outcome::Made(m) = make(&root, &cache, &job).unwrap() else { panic!("made") };
        assert_eq!((m.preview, m.thumb), ((600, 800), (360, 480)));
        assert!(cache_path(&cache, Which::Thumb, &job.hash).is_file());
        assert!(cache_path(&cache, Which::Preview, &job.hash).is_file());
        // the same content again: found in the cache, the original not even opened
        let again = Input { rel: "2024/gone.jpg".into(), ..job.clone() };
        let Outcome::Made(m2) = make(&root, &cache, &again).unwrap() else { panic!("found") };
        assert_eq!((m2.preview, m2.thumb), (m.preview, m.thumb));
        assert!(!m2.thumbhash.is_empty());
        // a RAW without a preview fails for good
        let raw = Input { rel: "2024/b.cr3".into(), hash: [8; 32], ..job.clone() };
        assert!(matches!(make(&root, &cache, &raw).unwrap(), Outcome::Failed(_)));
        // a missing original is worth a retry
        let gone = Input { rel: "2024/none.jpg".into(), hash: [9; 32], ..job.clone() };
        assert!(make(&root, &cache, &gone).is_err());

        // young files stay; old unreferenced ones go
        let later = SystemTime::now() + Duration::from_secs(120);
        assert_eq!(sweep(&cache, &HashSet::new(), SystemTime::now(), 1000), 0);
        assert_eq!(sweep(&cache, &HashSet::from([[7u8; 32]]), later, 1000), 0);
        assert_eq!(sweep(&cache, &HashSet::new(), later, 1000), 2);
        assert!(!cache_path(&cache, Which::Thumb, &job.hash).exists());
    }
}
