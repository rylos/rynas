//! # rynas-mp4
//!
//! A small fragmented-MP4 writer and reader for the surveillance plugin
//! (`docs/surveillance/01-architecture.md` §6, §7, §9; decisions D-SV-FORMAT and D-SV-MP4).
//!
//! Recording files are fMP4 of at most ~60 s: an init segment (`ftyp` + `moov` with
//! `mvex`/`trex`) and then one fragment (`moof` + `mdat`) per GOP. The same init segment and
//! fragments, cut per frame, feed live MSE over WebSocket; HLS VOD segments are byte ranges of
//! the stored fragments.
//!
//! ## Writing
//!
//! - Track configuration: [`h264::AvcConfig`] (`avc1` + `avcC`), [`h265::HevcConfig`]
//!   (`hvc1` + `hvcC`, parameter sets out of band as Safari wants), [`audio::AacConfig`]
//!   (`mp4a` + `esds`) and G.711 (`ulaw`/`alaw`), gathered as [`Track`]s.
//! - [`init_segment`] builds `ftyp` + `moov`; [`mime_type`] gives
//!   `video/mp4; codecs="avc1.640028, mp4a.40.2"` for `MediaSource.isTypeSupported`.
//! - [`Fragmenter`] groups timestamped frames ([`FragmentMode::PerGop`] for files,
//!   [`FragmentMode::PerFrame`] for live) and owns them until written; or build fragments
//!   directly with [`fragment::fragment_header`] / [`fragment::write_fragment`].
//! - Zero copy: only the boxes are built in memory; sample bytes go from the caller's buffers to
//!   the writer through vectored writes. Video samples are 4-byte length-prefixed NAL units, as
//!   retina delivers them; Annex B input is converted once with [`nal::annexb_to_sample`]
//!   ([`nal::annexb_access_units`] splits a raw elementary stream).
//! - Timescales: video 90 kHz ([`VIDEO_TIMESCALE`]), audio its sampling rate. `tfdt` is
//!   64-bit and taken as given: the caller picks the origin.
//!
//! ## Reading
//!
//! [`reader::scan`] rebuilds the per-fragment index of a file (offset, length, start, duration,
//! key frame per track) and reports where the valid data ends, so a file left open by a crash
//! is truncated to its last complete fragment ([`reader::FileIndex::valid_len`]).
//! [`reader::read_fragment`] gives each sample's offset and time, to cut inside a GOP or build a
//! progressive `view.mp4`.
//!
//! ## Codec strings
//!
//! [`h264::parse_sps`] and [`h265::parse_sps`] (own bit reader, [`bits`]) give width, height,
//! profile and level; codec strings follow RFC 6381 / ISO/IEC 14496-15 annex E
//! (`avc1.640028`, `hvc1.1.6.L120.B0`).
//!
//! ## G.711
//!
//! G.711 is stored as a QuickTime-style `ulaw`/`alaw` sample entry (no codec boxes), one MP4
//! sample per RTP packet with duration = its byte count at 8 kHz. ffmpeg/ffprobe read and
//! decode it; browsers' MSE do not accept it (no `isTypeSupported` codec string exists), so
//! the live path must leave G.711 out of the MSE init segment (or transcode it to AAC/Opus),
//! and exports through ffmpeg keep it.
//!
//! No `unsafe`, no async, no dependencies; I/O only through `std::io::Write` and
//! `Read + Seek`.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod audio;
pub mod bits;
pub mod boxes;
mod error;
pub mod fragment;
pub mod fragmenter;
pub mod h264;
pub mod h265;
mod init;
pub mod nal;
pub mod reader;

pub use error::{Error, Result};
pub use fragmenter::{FragmentMode, Fragmenter, ReadyFragment};
pub use init::{Track, TrackKind, VIDEO_TIMESCALE, VideoConfig, init_segment, mime_type};
