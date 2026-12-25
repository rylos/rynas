//! Writer, index, recovery and whole-recorder tests on temporary folders with synthetic
//! frames. No ffprobe on the build box: the files and the joined clips are checked with
//! `rynas_mp4::reader::scan` (fragment sequence numbers and decode times must continue
//! across a clip's files, as `api::recordings` serves them joined).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use rusqlite::Connection;
use rynas_api_types::surveillance::{ClipCause, EventKind, RecorderState, Settings, StreamRole, VideoCodec};
use tokio::sync::oneshot;

use super::files::{self, decode_frag_index};
use super::index::{self, IMsg};
use super::writer::{self, Common, WCmd};
use super::{RecordError, Recorder, RecoveryReport};
use crate::drivers::{NormalizedEvent, now_ms};
use crate::ingest::{HubItem, StreamHub};
use crate::media::{Frame, TICKS_PER_MS, VideoParams, ms_to_90k, now_90k};
use crate::storage::Storage;

/// A real H.264 configuration (baseline 1280x720, level 3.1).
fn params() -> Arc<VideoParams> {
    let sps = vec![0x67, 0x42, 0xc0, 0x1f, 0xda, 0x01, 0x40, 0x16, 0xe4];
    let pps = vec![0x68, 0xef, 0x0f, 0xcb];
    let c = rynas_mp4::h264::AvcConfig::new(vec![sps], vec![pps]).unwrap();
    Arc::new(VideoParams { codec: VideoCodec::H264, record: Bytes::from(c.record()), width: 1280, height: 720, rfc6381: c.codec_string() })
}

/// Frame `n` at 25 fps from `base`, a key frame every `gop` frames, ~1 kB of one NAL unit.
fn frame(p: &Arc<VideoParams>, base: u64, n: u64, gop: u64) -> Arc<Frame> {
    let mut data = vec![0, 0, 3, 0xe8, if n.is_multiple_of(gop) { 0x65 } else { 0x41 }];
    data.resize(1004, (n % 251) as u8);
    Arc::new(Frame { time_90k: base + n * 3600, key: n.is_multiple_of(gop), data: Bytes::from(data), params: p.clone() })
}

const BASE_MS: u64 = 1_765_791_045_000;

fn db_with_camera(dir: &Path, name: &str) -> Arc<Mutex<Connection>> {
    let c = crate::db::open(&dir.join(name)).unwrap();
    // retention off: the synthetic files are dated BASE_MS, a year ago
    c.execute_batch(
        "INSERT INTO camera (id, name, host, driver_events) VALUES (1, 'Door', 'cam.example.lan', 'isapi'); INSERT INTO stream (camera_id, role, url_path) VALUES (1, 'main', '/main');
         UPDATE setting_default SET keep_days = NULL;",
    )
    .unwrap();
    Arc::new(Mutex::new(c))
}

struct Bench {
    _d: tempfile::TempDir,
    dir: PathBuf,
    root: PathBuf,
    db: Arc<Mutex<Connection>>,
    idx: std::sync::mpsc::Sender<IMsg>,
    w: tokio::sync::mpsc::Sender<WCmd>,
}

fn bench() -> Bench {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().to_path_buf();
    let root = dir.join("rec");
    std::fs::create_dir(&root).unwrap();
    let db = db_with_camera(&dir, "surv.db");
    let storage = Arc::new(crate::storage::Storage::fixed(&root, "v"));
    let common = Arc::new(Common::default());
    let idx = index::spawn(db.clone(), storage.clone(), common.clone(), Arc::default());
    let w = writer::spawn(root.clone(), 1, storage, db.clone(), idx.clone(), common);
    Bench { _d: d, dir, root, db, idx, w }
}

impl Bench {
    fn open_clip(&self, key: u64, start_ms: u64) {
        self.idx
            .send(IMsg::ClipOpen { key, camera_id: 1, cause: ClipCause::Event, kind: EventKind::Motion, by_user: None, start_ms, triggers: 1, kinds: vec![EventKind::Motion], rec_start_ms: Some(start_ms) })
            .unwrap();
    }

    async fn frames(&self, clip: u64, p: &Arc<VideoParams>, range: std::ops::Range<u64>, gap_at: Option<u64>) {
        for n in range {
            let f = frame(p, ms_to_90k(BASE_MS), n, 50);
            self.w.send(WCmd::Frame { camera_id: 1, role: StreamRole::Main, clip, frame: f, gap: gap_at == Some(n), file_s: 600 }).await.unwrap();
        }
    }

    async fn end_clip(&self, clip: u64) {
        self.w.send(WCmd::EndClip { camera_id: 1, clip, end_ms: BASE_MS }).await.unwrap();
    }

    async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        self.w.send(WCmd::Flush { reply: tx }).await.unwrap();
        rx.await.unwrap();
    }

    fn rows(&self) -> Vec<Row> {
        rows(&self.db)
    }
}

/// file, start_90k, end_90k, bytes, open, gap_before, event_id, frag_index
type Row = (String, u64, u64, u64, bool, bool, Option<i64>, Vec<u8>);
/// cause, kind, source, by_user, triggers, rec_start_ms, rec_end_ms, start_ms
type ClipRow = (String, String, String, Option<String>, i64, Option<i64>, Option<i64>, i64);

fn rows(db: &Mutex<Connection>) -> Vec<Row> {
    let c = db.lock().unwrap();
    let mut st = c.prepare("SELECT file, start_90k, end_90k, bytes, open, gap_before, event_id, frag_index FROM recording ORDER BY start_90k").unwrap();
    st.query_map([], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64, r.get::<_, i64>(2)? as u64, r.get::<_, i64>(3)? as u64, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn scan(p: &Path) -> rynas_mp4::reader::FileIndex {
    rynas_mp4::reader::scan(&mut std::fs::File::open(p).unwrap()).unwrap()
}

/// A clip's files joined as `api::recordings` serves them: the first whole, the next without
/// their init segment.
fn join(root: &Path, files: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, f) in files.iter().enumerate() {
        let b = std::fs::read(root.join(f)).unwrap();
        let idx = scan(&root.join(f));
        let from = if i == 0 { 0 } else { idx.init.len as usize };
        out.extend_from_slice(&b[from..idx.valid_len as usize]);
    }
    out
}

/// The joined clip plays as one: one init, fragments numbered 1, 2, 3…, decode times from 0,
/// each fragment starting where the previous one ended (no gaps unless `gaps`).
fn check_joined(bytes: Vec<u8>, gaps: bool) -> rynas_mp4::reader::FileIndex {
    let len = bytes.len() as u64;
    let idx = rynas_mp4::reader::scan(&mut std::io::Cursor::new(bytes)).unwrap();
    assert_eq!(idx.valid_len, len, "every byte is part of a whole fragment");
    let v = idx.init.video_track().unwrap().id;
    let mut end = 0;
    for (i, f) in idx.fragments.iter().enumerate() {
        assert_eq!(f.sequence, i as u32 + 1, "sequence numbers continue");
        let t = f.track(v).unwrap();
        if gaps {
            assert!(t.start >= end);
        } else {
            assert_eq!(t.start, end, "fragment {i} starts where the last ended");
        }
        end = t.start + t.duration;
    }
    assert_eq!(idx.fragments[0].track(v).unwrap().start, 0, "tfdt 0 at the clip's first frame");
    idx
}

#[tokio::test]
async fn a_clip_is_written_in_files_of_at_most_60_s_that_join_into_one() {
    let b = bench();
    let p = params();
    b.open_clip(1, BASE_MS);
    // 150 s at 25 fps, GOP 2 s
    b.frames(1, &p, 0..3750, None).await;
    b.end_clip(1).await;
    b.flush().await;
    let rows = b.rows();
    assert_eq!(rows.len(), 3, "60 + 60 + 30 s");
    let base = ms_to_90k(BASE_MS);
    assert_eq!(rows[0].0, files::rel_path(1, StreamRole::Main, BASE_MS));
    assert_eq!((rows[0].1, rows[0].2), (base, base + 1500 * 3600));
    assert_eq!((rows[1].1, rows[1].2), (base + 1500 * 3600, base + 3000 * 3600));
    assert_eq!(rows[2].2, base + 3750 * 3600, "the last frame lasts one interval");
    for r in &rows {
        assert!(!r.4 && !r.5, "closed, no gap");
        let idx = scan(&b.root.join(&r.0));
        assert_eq!(idx.valid_len, r.3);
        assert_eq!(idx.valid_len, idx.file_len);
        // one fragment per GOP
        assert!(idx.fragments.iter().all(|f| f.tracks[0].keyframe));
        let fi = decode_frag_index(&r.7).unwrap();
        assert_eq!(fi.len(), idx.fragments.len());
        assert_eq!((fi[0].offset, fi[0].len, fi[0].start), (idx.fragments[0].offset, idx.fragments[0].len, idx.fragments[0].tracks[0].start));
    }
    let names: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    let j = check_joined(join(&b.root, &names), false);
    assert_eq!(j.fragments.len(), 75);
    assert_eq!(j.video_span(), Some((0, 3750 * 3600)));
    // the clip row: closed with its last frame, bytes kept
    let c = b.db.lock().unwrap();
    let (rec_end, bytes, kind, source, kinds): (i64, i64, String, String, String) =
        c.query_row("SELECT rec_end_ms, bytes, kind, source, kinds FROM event", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap();
    assert_eq!(rec_end as u64, (base + 3750 * 3600) / TICKS_PER_MS);
    assert_eq!(bytes as u64, rows.iter().map(|r| r.3).sum::<u64>());
    assert_eq!((kind.as_str(), source.as_str(), kinds.as_str()), ("motion", "isapi", "[\"motion\"]"));
    // the folder is fsynced and holds only the camera's tree
    assert!(b.root.join("1/main/2025/12/15").is_dir());
}

#[tokio::test]
async fn a_loss_starts_a_new_file_with_a_gap_in_the_same_clip() {
    let b = bench();
    let p = params();
    b.open_clip(1, BASE_MS);
    b.frames(1, &p, 0..50, None).await;
    // a replaced camera task's late close of its own (older) clip leaves this file open
    b.w.send(WCmd::CloseFile { camera_id: 1, clip: 7, end_90k: None }).await.unwrap();
    b.frames(1, &p, 50..100, None).await;
    b.w.send(WCmd::CloseFile { camera_id: 1, clip: 1, end_90k: None }).await.unwrap();
    // frames 100..149 never came; 150 is a key frame
    b.frames(1, &p, 150..300, Some(150)).await;
    b.end_clip(1).await;
    b.flush().await;
    let rows = b.rows();
    assert_eq!(rows.len(), 2);
    assert!(!rows[0].5 && rows[1].5, "gap_before on the second file");
    assert_eq!(rows[0].6, rows[1].6, "one clip");
    let j = check_joined(join(&b.root, &[&rows[0].0, &rows[1].0]), true);
    let v = j.init.video_track().unwrap().id;
    assert_eq!(j.fragments[2].track(v).unwrap().start, 150 * 3600, "the second file continues the clip's decode times");
}

#[tokio::test]
async fn fragments_reach_the_disk_as_soon_as_they_are_complete() {
    let b = bench();
    let p = params();
    b.open_clip(1, BASE_MS);
    b.frames(1, &p, 0..500, None).await;
    // not closed: what a killed process leaves (the page cache keeps written data)
    let mut ok = false;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let rows = b.rows();
        if let Some(r) = rows.first() {
            let idx = scan(&b.root.join(&r.0));
            if idx.video_span().is_some_and(|(_, e)| e >= 450 * 3600) {
                assert!(r.4, "the row says open");
                ok = true;
                break;
            }
        }
    }
    assert!(ok, "every whole GOP is in the file while it is open");
}

#[tokio::test]
async fn recovery_cuts_a_torn_fragment_and_closes_the_clip() {
    let b = bench();
    let p = params();
    b.open_clip(1, BASE_MS);
    b.frames(1, &p, 0..1700, None).await;
    b.end_clip(1).await;
    b.flush().await;
    let rows = b.rows();
    assert_eq!(rows.len(), 2);
    // as a crash leaves it: the last file open, its last fragment half written, the clip open
    let last = b.root.join(&rows[1].0);
    let len = std::fs::metadata(&last).unwrap().len();
    std::fs::OpenOptions::new().write(true).open(&last).unwrap().set_len(len - 500).unwrap();
    b.db.lock().unwrap().execute_batch("UPDATE recording SET open = 1, end_90k = start_90k, bytes = 0, frag_index = x'' WHERE id = 2; UPDATE event SET rec_end_ms = NULL, end_ms = NULL").unwrap();
    let storage = Arc::new(Storage::fixed(&b.root, "volume1"));
    let r = Recorder::new(b.db.clone(), storage.clone());
    let rep = r.recover().unwrap();
    assert_eq!(rep.truncated, 1);
    assert_eq!((rep.rebuilt, rep.dropped), (0, 0));
    let rows2 = b.rows();
    let idx = scan(&last);
    assert!(!idx.is_truncated() && idx.file_len == rows2[1].3 && rep.cut_bytes == len - 500 - idx.file_len, "{rep:?}");
    assert!(!rows2[1].4, "closed");
    assert_eq!(rows2[1].2, rows2[1].1 + idx.video_span().map(|(a, b)| b - a).unwrap());
    assert_eq!(decode_frag_index(&rows2[1].7).unwrap().len(), idx.fragments.len());
    let rec_end: i64 = b.db.lock().unwrap().query_row("SELECT rec_end_ms FROM event", [], |r| r.get(0)).unwrap();
    assert_eq!(rec_end as u64, rows2[1].2 / TICKS_PER_MS);
    assert!(files::read_meta(&b.root).unwrap().is_some(), "the folder now names this index");
    // the clip still joins and plays
    check_joined(join(&b.root, &[&rows2[0].0, &rows2[1].0]), false);
    // a second start: nothing to do, nothing written
    drop(r);
    let r = Recorder::new(b.db.clone(), storage);
    let before = b.db.lock().unwrap().total_changes();
    assert_eq!(r.recover().unwrap(), RecoveryReport::default());
    assert_eq!(b.db.lock().unwrap().total_changes(), before, "no write when nothing needs recovering");
    // a file gone: its row dropped, the clip kept with its other file
    std::fs::remove_file(&last).unwrap();
    drop(r);
    let r = Recorder::new(b.db.clone(), Arc::new(Storage::fixed(&b.root, "volume1")));
    assert_eq!(r.recover().unwrap().dropped, 1);
    assert_eq!(b.rows().len(), 1);
}

#[tokio::test]
async fn a_lost_index_is_rebuilt_from_the_files() {
    let b = bench();
    let p = params();
    b.open_clip(1, BASE_MS);
    b.frames(1, &p, 0..2000, None).await;
    b.end_clip(1).await;
    b.open_clip(2, BASE_MS + 200_000);
    b.frames(2, &p, 5000..5200, None).await;
    b.end_clip(2).await;
    b.flush().await;
    let before = b.rows();
    assert_eq!(before.len(), 3);
    // the first index claims the folder, then is lost
    {
        let storage = Arc::new(Storage::fixed(&b.root, "volume1"));
        Recorder::new(b.db.clone(), storage).recover().unwrap();
    }
    assert!(files::read_meta(&b.root).unwrap().is_some());
    let db2 = db_with_camera(&b.dir, "new.db");
    let r = Recorder::new(db2.clone(), Arc::new(Storage::fixed(&b.root, "volume1")));
    let rep = r.recover().unwrap();
    assert_eq!(rep.rebuilt, 3, "{rep:?}");
    let after = rows(&db2);
    for (a, b) in before.iter().zip(&after) {
        assert_eq!((&a.0, a.1, a.2, a.3, a.4), (&b.0, b.1, b.2, b.3, b.4));
        assert_eq!(decode_frag_index(&a.7), decode_frag_index(&b.7));
    }
    let c = db2.lock().unwrap();
    let clips: Vec<(String, i64)> = c
        .prepare("SELECT cause, (SELECT count(*) FROM recording r WHERE r.event_id = e.id) FROM event e ORDER BY start_ms")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(clips, [("unknown".to_string(), 2), ("unknown".to_string(), 1)], "one clip per run of files of one origin");
    assert_eq!(files::read_meta(&b.root).unwrap().unwrap().index, files::db_meta(&c, files::INDEX_UUID).unwrap());
}

#[test]
fn an_empty_folder_and_no_storage_recover_without_writing() {
    let d = tempfile::tempdir().unwrap();
    let db = db_with_camera(d.path(), "surv.db");
    let root = d.path().join("rec");
    std::fs::create_dir(&root).unwrap();
    let before = db.lock().unwrap().total_changes();
    let r = Recorder::new(db.clone(), Arc::new(Storage::fixed(&root, "v")));
    assert_eq!(r.recover().unwrap(), RecoveryReport::default());
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0, "no meta file");
    // only the first reading of the clocks, by the cleanup that follows (`clock.rs`)
    let c = db.lock().unwrap();
    assert_eq!(c.total_changes(), before + 1);
    assert!(files::db_meta(&c, "clock").is_some() && files::db_meta(&c, files::INDEX_UUID).is_none());
    drop(c);
    let r = Recorder::new(db, Arc::new(Storage::default()));
    assert_eq!(r.recover().unwrap(), RecoveryReport::default());
}

// --- the whole recorder on a hub ------------------------------------------------------------

fn ev(kind: EventKind, active: bool) -> NormalizedEvent {
    NormalizedEvent { camera: 1, kind, active, topic: String::new(), raw: String::new(), received_at_ms: now_ms(), camera_time: None, pulse: false }
}

async fn until(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..200 {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {what}");
}

struct Live {
    _d: tempfile::TempDir,
    root: PathBuf,
    db: Arc<Mutex<Connection>>,
    rec: Recorder,
    hub: Arc<StreamHub>,
    p: Arc<VideoParams>,
    base: u64,
    n: u64,
}

impl Live {
    fn new(settings: &Settings) -> Self {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("rec");
        std::fs::create_dir(&root).unwrap();
        let db = db_with_camera(d.path(), "surv.db");
        let rec = Recorder::new(db.clone(), Arc::new(Storage::fixed(&root, "v")));
        let hub = StreamHub::new(1, StreamRole::Main, settings.pre_s);
        // frames from 4 s ago on, GOP 1 s
        let base = now_90k() - 4 * 90_000;
        let mut l = Self { _d: d, root, db, rec, hub, p: params(), base, n: 0 };
        l.push(100);
        l
    }

    fn push(&mut self, k: u64) {
        for _ in 0..k {
            self.hub.push(HubItem::Frame(frame(&self.p, self.base, self.n, 25)));
            self.n += 1;
        }
    }

    fn clips(&self) -> Vec<ClipRow> {
        let c = self.db.lock().unwrap();
        let mut st = c.prepare("SELECT cause, kind, source, by_user, triggers, rec_start_ms, rec_end_ms, start_ms FROM event ORDER BY id").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))).unwrap().collect::<Result<_, _>>().unwrap()
    }
}

fn quick() -> Settings {
    Settings { pre_s: 1, post_s: 0, merge_gap_s: 0, ..Settings::default() }
}

#[tokio::test]
async fn an_event_records_its_pre_roll_and_closes_its_clip() {
    let s = quick();
    let mut l = Live::new(&s);
    l.rec.attach(1, l.hub.clone(), s.clone());
    tokio::time::sleep(Duration::from_millis(50)).await;
    l.push(10);
    tokio::time::sleep(Duration::from_millis(50)).await;
    // idle: nothing written, not even the meta file
    assert_eq!(std::fs::read_dir(&l.root).unwrap().count(), 0);
    assert_eq!(l.rec.now(1).state, RecorderState::Idle);
    let e = ev(EventKind::Motion, true);
    let trigger = e.received_at_ms;
    l.rec.event(1, &e);
    until("recording", || l.rec.now(1).state == RecorderState::Recording).await;
    l.push(30);
    l.rec.event(1, &ev(EventKind::Pir, true));
    tokio::time::sleep(Duration::from_millis(50)).await;
    l.rec.event(1, &ev(EventKind::Pir, false));
    l.rec.event(1, &ev(EventKind::Motion, false));
    until("idle", || l.rec.now(1).state == RecorderState::Idle && l.rec.now(1).last_end_ms.is_some()).await;
    l.rec.shutdown(Duration::from_secs(5)).await;
    let clips = l.clips();
    assert_eq!(clips.len(), 1);
    let (cause, kind, source, by, triggers, rec_start, rec_end, start) = clips[0].clone();
    assert_eq!((cause.as_str(), kind.as_str(), source.as_str(), by, triggers), ("event", "motion", "isapi", None, 2));
    assert_eq!(start as u64, trigger);
    let rec_start = rec_start.unwrap() as u64;
    assert!(rec_start <= trigger - 1000 && trigger - 1000 - rec_start <= 1000 + 50, "pre-roll from the key frame before trigger − 1 s: {rec_start} vs {trigger}");
    assert!(rec_end.unwrap() as u64 > trigger);
    let kinds: String = l.db.lock().unwrap().query_row("SELECT kinds FROM event", [], |r| r.get(0)).unwrap();
    assert_eq!(kinds, r#"["motion","pir"]"#);
    let rows = rows(&l.db);
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].4);
    check_joined(join(&l.root, &[&rows[0].0]), false);
    assert!(files::read_meta(&l.root).unwrap().is_some(), "the first clip claimed the folder");
    // the camera is deleted: its folder goes
    l.db.lock().unwrap().execute("DELETE FROM camera WHERE id = 1", []).unwrap();
    l.rec.forget(1);
    until("the camera's folder removed", || !l.root.join("1").exists()).await;
}

#[tokio::test]
async fn a_manual_recording_runs_until_stopped() {
    let s = quick();
    let mut l = Live::new(&s);
    assert_eq!(l.rec.manual_start(1, "alice", None).await.unwrap_err(), RecordError::NotRunning);
    l.rec.attach(1, l.hub.clone(), s.clone());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(l.rec.manual_stop(1).unwrap_err(), RecordError::NoManual);
    let m = l.rec.manual_start(1, "alice", None).await.unwrap();
    assert!(m.clip_id > 0 && m.by_user == "alice" && m.until_ms.is_none(), "{m:?}");
    let now = l.rec.now(1);
    assert_eq!((now.state, now.clip_id), (RecorderState::Recording, Some(m.clip_id)));
    l.push(30);
    // an event in the window is counted, its end stops nothing
    l.rec.event(1, &ev(EventKind::Motion, true));
    l.rec.event(1, &ev(EventKind::Motion, false));
    let later = now_ms() + 3_600_000;
    let m2 = l.rec.manual_set_until(1, Some(later)).unwrap();
    assert_eq!((m2.until_ms, m2.clip_id), (Some(later), m.clip_id));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(l.rec.now(1).state, RecorderState::Recording);
    l.push(10);
    l.rec.manual_stop(1).unwrap();
    until("closed", || l.rec.now(1).state == RecorderState::Idle && l.rec.now(1).last_end_ms.is_some()).await;
    l.rec.shutdown(Duration::from_secs(5)).await;
    let clips = l.clips();
    assert_eq!(clips.len(), 1);
    let (cause, kind, source, by, triggers, ..) = clips[0].clone();
    assert_eq!((cause.as_str(), kind.as_str(), source.as_str(), by.as_deref(), triggers), ("manual", "other", "manual", Some("alice"), 1));
    assert_eq!(rows(&l.db).len(), 1);
}

#[tokio::test]
async fn continuous_mode_records_from_the_start_and_a_detach_closes_the_clip() {
    let s = Settings { record_mode: rynas_api_types::surveillance::RecordMode::Continuous, ..quick() };
    let mut l = Live::new(&s);
    l.rec.attach(1, l.hub.clone(), s.clone());
    until("recording", || l.rec.now(1).state == RecorderState::Recording).await;
    l.push(50);
    tokio::time::sleep(Duration::from_millis(100)).await;
    l.rec.detach(1);
    until("detached", || l.rec.now(1).state == RecorderState::Idle).await;
    l.rec.shutdown(Duration::from_secs(5)).await;
    let clips = l.clips();
    assert_eq!(clips.len(), 1);
    assert_eq!((clips[0].0.as_str(), clips[0].2.as_str()), ("continuous", "continuous"));
    assert!(clips[0].6.is_some(), "closed");
    let rows = rows(&l.db);
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].4);
}

#[tokio::test]
async fn every_event_of_a_clip_leaves_a_pulse() {
    let s = Settings { post_s: 5, ..quick() };
    let mut l = Live::new(&s);
    l.rec.attach(1, l.hub.clone(), s.clone());
    tokio::time::sleep(Duration::from_millis(50)).await;
    let e = ev(EventKind::Motion, true);
    let trigger = e.received_at_ms;
    l.rec.event(1, &e);
    until("recording", || l.rec.now(1).state == RecorderState::Recording).await;
    l.push(10);
    l.rec.event(1, &ev(EventKind::Pir, true));
    l.rec.event(1, &ev(EventKind::Pir, false));
    l.rec.event(1, &ev(EventKind::Motion, true));
    l.rec.event(1, &ev(EventKind::Io, true));
    tokio::time::sleep(Duration::from_millis(50)).await;
    l.rec.shutdown(Duration::from_secs(5)).await;
    let c = l.db.lock().unwrap();
    let mut st = c.prepare("SELECT t_ms, kind FROM event_pulse ORDER BY rowid").unwrap();
    let pulses: Vec<(i64, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<Result<_, _>>().unwrap();
    assert_eq!(pulses.iter().map(|p| p.1.as_str()).collect::<Vec<_>>(), ["motion", "pir", "io"], "the trigger, then each new kind (a repeat is no trigger)");
    assert_eq!(pulses[0].0 as u64, trigger);
    let ev_id: i64 = c.query_row("SELECT id FROM event", [], |r| r.get(0)).unwrap();
    drop(st);
    c.execute("DELETE FROM event WHERE id = ?1", [ev_id]).unwrap();
    assert_eq!(c.query_row("SELECT count(*) FROM event_pulse", [], |r| r.get::<_, i64>(0)).unwrap(), 0, "pulses go with their clip");
}

/// The NAS clock set back while a clip records (a wrong clock corrected after the boot): the
/// recording goes on in a new clip instead of waiting until the clock is there again.
#[tokio::test]
async fn a_clock_set_back_starts_a_new_clip() {
    let s = Settings { record_mode: rynas_api_types::surveillance::RecordMode::Continuous, ..quick() };
    let mut l = Live::new(&s);
    l.rec.attach(1, l.hub.clone(), s.clone());
    until("recording", || l.rec.now(1).state == RecorderState::Recording).await;
    l.push(50);
    // what the session does (`Drift::Ahead`): a loss, then the times of the corrected clock
    l.hub.push(HubItem::Lost { at_ms: now_ms() });
    l.base -= 3600 * 90_000;
    l.n = 0;
    l.push(50);
    until("the second clip", || l.clips().len() == 2).await;
    l.rec.shutdown(Duration::from_secs(5)).await;
    let clips = l.clips();
    assert!(clips.iter().all(|c| c.0 == "continuous" && c.6.is_some()), "{clips:?}");
    let rows = rows(&l.db);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].1, l.base, "recorded from the first key frame after the step");
    assert_eq!(rows[0].2 - rows[0].1, 50 * 3600);
}

/// A recording whose folder is missing when it starts begins once the folder is there, not at
/// the next clip.
#[tokio::test]
async fn a_clip_that_could_not_open_is_tried_again() {
    let s = Settings { record_mode: rynas_api_types::surveillance::RecordMode::Continuous, ..quick() };
    let mut l = Live::new(&s);
    std::fs::remove_dir(&l.root).unwrap();
    assert_eq!(l.rec.recover().unwrap(), RecoveryReport::default(), "nothing to read yet");
    l.rec.attach(1, l.hub.clone(), s.clone());
    until("the error", || l.rec.now(1).error.is_some()).await;
    l.push(50);
    assert!(matches!(l.rec.manual_start(1, "alice", None).await, Err(RecordError::NoStorage(_))));
    assert!(l.clips().is_empty() && l.rec.now(1).manual.is_none());
    std::fs::create_dir(&l.root).unwrap();
    for _ in 0..100 {
        l.push(25);
        tokio::time::sleep(Duration::from_millis(30)).await;
        if !l.clips().is_empty() {
            break;
        }
    }
    l.rec.shutdown(Duration::from_secs(5)).await;
    assert_eq!(l.clips().len(), 1);
    assert!(!rows(&l.db).is_empty());
}

/// A folder removed in rynasd and added again at the same place gets a new id: what is
/// recorded from then on carries it (rows of the old id are dropped by the next cleanup).
#[tokio::test]
async fn a_folder_added_again_records_under_its_new_id() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("rec");
    std::fs::create_dir(&root).unwrap();
    let db = db_with_camera(d.path(), "surv.db");
    let file = d.path().join("storage.json");
    let set = |id: u64| {
        let f = rynas_api_types::surveillance::StorageFolder { id, volume: "v".into(), path: root.display().to_string(), ..Default::default() };
        let f = rynas_api_types::surveillance::internal::StorageFile { revision: id, path: f.path.clone(), volume: "v".into(), folders: vec![f] };
        std::fs::write(&file, serde_json::to_vec(&f).unwrap()).unwrap();
    };
    let storage = Arc::new(Storage::default());
    storage.set_path(file.clone());
    set(1);
    storage.reload().unwrap();
    let rec = Recorder::new(db.clone(), storage.clone());
    let p = params();
    for (id, from) in [(1u64, 0u64), (2, 500)] {
        set(id);
        storage.reload().unwrap();
        rec.cleanup();
        let w = rec.sh.writer(0).unwrap();
        for n in from..from + 100 {
            w.send(WCmd::Frame { camera_id: 1, role: StreamRole::Main, clip: id, frame: frame(&p, ms_to_90k(BASE_MS), n, 50), gap: false, file_s: 600 }).await.unwrap();
        }
        let (tx, rx) = oneshot::channel();
        w.send(WCmd::Flush { reply: tx }).await.unwrap();
        rx.await.unwrap();
        let last: i64 = db.lock().unwrap().query_row("SELECT folder_id FROM recording ORDER BY id DESC LIMIT 1", [], |r| r.get(0)).unwrap();
        assert_eq!(last as u64, id);
    }
    rec.cleanup();
    assert_eq!(rows(&db).len(), 1, "only the first folder's row went");
}

/// A file the index never heard of (its row was lost with the last seconds before a power
/// cut) is indexed at the next start; without a row nothing would ever delete it.
#[tokio::test]
async fn a_file_without_its_row_is_indexed_again() {
    let b = bench();
    let p = params();
    b.open_clip(1, BASE_MS);
    b.frames(1, &p, 0..1700, None).await;
    b.end_clip(1).await;
    b.flush().await;
    let before = b.rows();
    let storage = Arc::new(Storage::fixed(&b.root, "volume1"));
    Recorder::new(b.db.clone(), storage.clone()).recover().unwrap();
    b.db.lock().unwrap().execute("DELETE FROM recording WHERE id = 2", []).unwrap();
    let r = Recorder::new(b.db.clone(), storage);
    let rep = r.recover().unwrap();
    assert_eq!((rep.rebuilt, rep.dropped, rep.truncated), (1, 0, 0));
    let after = b.rows();
    assert_eq!(after.len(), 2);
    assert_eq!((&after[1].0, after[1].1, after[1].2, after[1].3, after[1].4), (&before[1].0, before[1].1, before[1].2, before[1].3, false));
    assert_eq!(r.recover().unwrap(), RecoveryReport::default(), "once");
}

/// What the index refuses while the system volume is full is written later: a close lost
/// would leave a file that counts as open, which nothing deletes.
#[tokio::test]
async fn a_failed_commit_is_tried_again() {
    let b = bench();
    let p = params();
    b.open_clip(1, BASE_MS);
    b.frames(1, &p, 0..100, None).await;
    b.flush().await;
    b.db.lock().unwrap().execute_batch("PRAGMA query_only = ON").unwrap();
    b.frames(1, &p, 100..200, None).await;
    b.end_clip(1).await;
    b.open_clip(2, BASE_MS + 60_000);
    b.frames(2, &p, 1500..1600, None).await;
    b.end_clip(2).await;
    b.flush().await;
    assert_eq!(b.rows().len(), 1, "nothing written");
    b.db.lock().unwrap().execute_batch("PRAGMA query_only = OFF").unwrap();
    b.flush().await;
    let rows = b.rows();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|r| !r.4 && r.3 > 0), "all closed");
    let ev: Vec<Option<i64>> = rows.iter().map(|r| r.6).collect();
    assert!(ev[0].is_some() && ev[0] == ev[1] && ev[2].is_some() && ev[2] != ev[0], "{ev:?}");
    let open: i64 = b.db.lock().unwrap().query_row("SELECT count(*) FROM event WHERE rec_end_ms IS NULL", [], |r| r.get(0)).unwrap();
    assert_eq!(open, 0);
}
