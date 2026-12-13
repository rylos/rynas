//! Golden tests: real encoder output (tests/fixtures, made with ffmpeg: libx264/libx265
//! 166x94, 10 frames at 10 fps, GOP 5, no B-frames; AAC LC 8 kHz ADTS) written as fMP4,
//! read back with the crate's reader, and checked with ffprobe/ffmpeg when they are installed
//! (`cargo test -p rynas-mp4 -- --ignored`).

use std::io::Cursor;
use std::path::PathBuf;
use std::process::Command;

use rynas_mp4::audio::{AacConfig, AudioConfig, G711Law, parse_adts};
use rynas_mp4::h264::AvcConfig;
use rynas_mp4::h265::HevcConfig;
use rynas_mp4::nal::{ParameterSets, VideoCodec, annexb_access_units};
use rynas_mp4::reader::{read_fragment, scan};
use rynas_mp4::{FragmentMode, Fragmenter, Track, VideoConfig, init_segment, mime_type};

const H264: &[u8] = include_bytes!("fixtures/h264-166x94.h264");
const H265: &[u8] = include_bytes!("fixtures/h265-166x94.h265");
const AAC: &[u8] = include_bytes!("fixtures/aac-8k.adts");
const FRAME_TICKS: u64 = 9000; // 10 fps at 90 kHz

fn out_dir() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("rynas-mp4");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Video samples (length-prefixed) and key flags of an Annex B fixture, plus its config.
fn video(codec: VideoCodec, stream: &[u8]) -> (VideoConfig, Vec<(Vec<u8>, bool)>) {
    let aus = annexb_access_units(codec, stream);
    assert_eq!(aus.len(), 10);
    let ps = ParameterSets::collect(codec, aus[0].nalus.iter().copied());
    let config = match codec {
        VideoCodec::H264 => VideoConfig::H264(AvcConfig::new(ps.sps, ps.pps).unwrap()),
        VideoCodec::H265 => VideoConfig::H265(HevcConfig::new(ps.vps, ps.sps, ps.pps).unwrap()),
    };
    let frames = aus
        .iter()
        .map(|au| (au.to_sample(codec), au.keyframe))
        .collect();
    (config, frames)
}

fn aac_frames() -> (AacConfig, Vec<Vec<u8>>) {
    let mut rest = AAC;
    let mut frames = Vec::new();
    let mut config = None;
    while !rest.is_empty() {
        let h = parse_adts(rest).unwrap();
        frames.push(rest[h.header_len..h.frame_len].to_vec());
        config.get_or_insert(h.config);
        rest = &rest[h.frame_len..];
    }
    (config.unwrap(), frames)
}

enum Audio {
    None,
    Aac,
    G711,
}

/// Builds a recording file: init + one fragment per GOP.
fn build(
    codec: VideoCodec,
    stream: &[u8],
    audio: Audio,
    mode: FragmentMode,
) -> (Vec<u8>, Vec<Track>) {
    let (config, frames) = video(codec, stream);
    let mut tracks = vec![Track::video(1, config)];
    let mut fragmenter = Fragmenter::new(1, mode);
    let mut audio_frames: Vec<(Vec<u8>, u64, u32)> = Vec::new();
    match audio {
        Audio::None => {}
        Audio::Aac => {
            let (cfg, raw) = aac_frames();
            fragmenter = fragmenter.with_audio(2, cfg.sample_rate);
            audio_frames = raw
                .into_iter()
                .enumerate()
                .map(|(i, f)| (f, i as u64 * 1024, 1024))
                .collect();
            tracks.push(Track::audio(2, AudioConfig::Aac(cfg)));
        }
        Audio::G711 => {
            fragmenter = fragmenter.with_audio(2, 8000);
            // 20 ms packets of µ-law (160 bytes) for the whole second, a ramp of values
            audio_frames = (0..50u64)
                .map(|i| ((0..160).map(|j| (i * 3 + j) as u8).collect(), i * 160, 160))
                .collect();
            tracks.push(Track::audio(
                2,
                AudioConfig::G711 {
                    law: G711Law::MuLaw,
                    sample_rate: 8000,
                    channels: 1,
                },
            ));
        }
    }
    for (data, time, duration) in audio_frames {
        fragmenter.push_audio(data, time, duration).unwrap();
    }
    let mut file = init_segment(&tracks).unwrap();
    for (i, (data, key)) in frames.into_iter().enumerate() {
        if let Some(f) = fragmenter
            .push_video(data, i as u64 * FRAME_TICKS, key)
            .unwrap()
        {
            f.write_to(&mut file).unwrap();
        }
    }
    let last = fragmenter.finish(Some(10 * FRAME_TICKS)).unwrap().unwrap();
    last.write_to(&mut file).unwrap();
    (file, tracks)
}

fn files() -> Vec<(&'static str, Vec<u8>)> {
    let gop = FragmentMode::PerGop { max_duration: None };
    vec![
        (
            "h264.mp4",
            build(VideoCodec::H264, H264, Audio::None, gop).0,
        ),
        (
            "h264-aac.mp4",
            build(VideoCodec::H264, H264, Audio::Aac, gop).0,
        ),
        (
            "h265-aac.mp4",
            build(VideoCodec::H265, H265, Audio::Aac, gop).0,
        ),
        (
            "h264-ulaw.mp4",
            build(VideoCodec::H264, H264, Audio::G711, gop).0,
        ),
        (
            "h264-live.mp4",
            build(VideoCodec::H264, H264, Audio::None, FragmentMode::PerFrame).0,
        ),
    ]
}

#[test]
fn writer_reader_round_trip() {
    let (file, tracks) = build(
        VideoCodec::H264,
        H264,
        Audio::Aac,
        FragmentMode::PerGop { max_duration: None },
    );
    assert_eq!(
        mime_type(&tracks),
        "video/mp4; codecs=\"avc1.64000a, mp4a.40.2\""
    );
    let idx = scan(&mut Cursor::new(&file)).unwrap();
    assert!(!idx.is_truncated());
    assert_eq!(idx.init.mime_type(), mime_type(&tracks));
    let v = idx.init.video_track().unwrap();
    assert_eq!((v.width, v.height), (166, 94));
    assert_eq!(idx.fragments.len(), 2);
    for (n, f) in idx.fragments.iter().enumerate() {
        let t = f.track(1).unwrap();
        assert_eq!(
            (t.start, t.duration, t.samples, t.keyframe),
            (n as u64 * 45000, 45000, 5, true)
        );
    }
    let audio_samples: u32 = idx
        .fragments
        .iter()
        .filter_map(|f| f.track(2))
        .map(|t| t.samples)
        .sum();
    assert_eq!(audio_samples as usize, aac_frames().1.len());
    assert_eq!(idx.video_span(), Some((0, 90000)));

    // every sample's bytes are where the reader says
    let (_, frames) = video(VideoCodec::H264, H264);
    let mut n = 0;
    for f in &idx.fragments {
        let moof = read_fragment(&mut Cursor::new(&file), f, &idx.init).unwrap();
        for s in &moof.trafs.iter().find(|t| t.track_id == 1).unwrap().samples {
            let bytes = &file[s.offset as usize..s.offset as usize + s.size as usize];
            assert_eq!(bytes, &frames[n].0[..]);
            assert_eq!(s.keyframe, frames[n].1);
            assert_eq!(s.decode_time, n as u64 * FRAME_TICKS);
            n += 1;
        }
    }
    assert_eq!(n, 10);

    // crash recovery: a torn second fragment is cut away
    let torn = &file[..file.len() - 10];
    let idx2 = scan(&mut Cursor::new(torn)).unwrap();
    assert!(idx2.is_truncated());
    assert_eq!(idx2.valid_len, idx.fragments[1].offset);
}

#[test]
fn h265_and_live_files_index() {
    let (file, tracks) = build(
        VideoCodec::H265,
        H265,
        Audio::None,
        FragmentMode::PerGop { max_duration: None },
    );
    assert_eq!(tracks[0].codec_string(), "hvc1.1.6.L30.90");
    let idx = scan(&mut Cursor::new(&file)).unwrap();
    assert_eq!(&idx.init.tracks[0].sample_entry, b"hvc1");
    assert_eq!(
        idx.init.tracks[0].codec_string().unwrap(),
        "hvc1.1.6.L30.90"
    );
    assert_eq!(idx.fragments.len(), 2);

    let (live, _) = build(VideoCodec::H264, H264, Audio::None, FragmentMode::PerFrame);
    let idx = scan(&mut Cursor::new(&live)).unwrap();
    assert_eq!(idx.fragments.len(), 10);
    let keys: Vec<bool> = idx
        .fragments
        .iter()
        .map(|f| f.track(1).unwrap().keyframe)
        .collect();
    assert_eq!(
        keys,
        [
            true, false, false, false, false, true, false, false, false, false
        ]
    );
    assert!(
        idx.fragments
            .iter()
            .all(|f| f.track(1).unwrap().duration == FRAME_TICKS)
    );
}

#[test]
fn writes_golden_files() {
    let dir = out_dir();
    for (name, data) in files() {
        std::fs::write(dir.join(name), &data).unwrap();
    }
}

fn tool(name: &str) -> bool {
    Command::new(name)
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
}

#[test]
#[ignore = "needs ffprobe and ffmpeg"]
fn ffprobe_accepts_the_files() {
    if !tool("ffprobe") || !tool("ffmpeg") {
        eprintln!("ffprobe/ffmpeg not installed: skipped");
        return;
    }
    let dir = out_dir();
    for (name, data) in files() {
        let path = dir.join(name);
        std::fs::write(&path, &data).unwrap();
        let out = Command::new("ffprobe")
            .args(["-v", "error", "-count_frames", "-show_entries"])
            .arg("stream=codec_name,width,height,nb_read_frames,sample_rate")
            .args(["-of", "compact"])
            .arg(&path)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success() && stderr.trim().is_empty(),
            "{name}: {stderr}"
        );
        let video = if name.starts_with("h265") {
            "codec_name=hevc"
        } else {
            "codec_name=h264"
        };
        assert!(stdout.contains(video), "{name}: {stdout}");
        assert!(stdout.contains("width=166|height=94"), "{name}: {stdout}");
        assert!(stdout.contains("nb_read_frames=10"), "{name}: {stdout}");
        if name.contains("aac") {
            assert!(stdout.contains("codec_name=aac"), "{name}: {stdout}");
        }
        if name.contains("ulaw") {
            assert!(stdout.contains("codec_name=pcm_mulaw"), "{name}: {stdout}");
        }
        // full decode without a single warning
        let out = Command::new("ffmpeg")
            .args(["-v", "warning", "-i"])
            .arg(&path)
            .args(["-f", "null", "-"])
            .output()
            .unwrap();
        // the QuickTime-style G.711 entry has no channel layout box: ffmpeg says it guessed mono
        let stderr = String::from_utf8_lossy(&out.stderr);
        let warnings: Vec<&str> = stderr
            .lines()
            .filter(|l| !l.contains("Guessed Channel Layout"))
            .collect();
        assert!(
            out.status.success() && warnings.is_empty(),
            "{name} decode: {stderr}"
        );
    }
}
