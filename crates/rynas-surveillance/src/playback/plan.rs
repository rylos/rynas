//! `view.mp4` plans (package P step 5): init + rebuilt fragments of a range, with the total
//! length known before the first byte. The plan keeps per fragment only where it is and how
//! long its rebuilt header is; the header is built again (identically) while streaming, so a
//! plan of days stays small. Plans live in a small RAM LRU for the `Range` requests that
//! follow ([`Plans`]); a [`PlanReader`] reads any byte range of one. A range with a file still
//! being written gets a new ETag with every fragment: its last plan is kept by range too, for
//! the `Range` requests that go on with it.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rynas_mp4::reader::InitInfo;
use sha2::{Digest, Sha256};

use super::footage::{self, AbsFrag, Entry, FileRow};
use super::remux;
use crate::media::TICKS_PER_MS;

/// Plans kept, and fragments in all of them at most.
const PLANS_MAX: usize = 16;
const PLAN_FRAGS_MAX: usize = 400_000;
/// Plan summaries kept for listings (a few dozen bytes each).
const SUMMARIES_MAX: usize = 4096;
/// Bytes per chunk of a download.
pub const CHUNK: usize = 256 << 10;

/// One rebuilt fragment of a plan.
#[derive(Debug, Clone)]
pub struct PlanFrag {
    /// Index into [`Plan::files`].
    pub file: u32,
    pub frag: AbsFrag,
    /// Byte position of the rebuilt fragment in the output.
    pub at: u64,
    pub header_len: u32,
    /// The payload's file ranges.
    pub ranges: Vec<(u64, u64)>,
}

impl PlanFrag {
    fn len(&self) -> u64 {
        u64::from(self.header_len) + self.ranges.iter().map(|r| r.1).sum::<u64>()
    }
}

/// A rebuilt MP4 of a range.
#[derive(Debug)]
pub struct Plan {
    pub init: Vec<u8>,
    /// The files and their init segments' lengths.
    pub files: Vec<(PathBuf, u64)>,
    pub frags: Vec<PlanFrag>,
    pub origin_90k: u64,
    pub total: u64,
    pub start_ms: u64,
    pub end_ms: u64,
    pub etag: String,
}

/// The ETag of a range of rows (what can change: ids, ends, sizes, open state).
pub fn etag(camera: u64, from_ms: u64, to_ms: u64, rows: &[FileRow]) -> String {
    let mut h = Sha256::new();
    h.update(format!("v1 {camera} {from_ms} {to_ms}"));
    for r in rows {
        h.update(format!(" {} {} {} {} {}", r.id, r.end_90k, r.bytes, u8::from(r.open), r.frags.len()));
    }
    let d = h.finalize();
    format!("\"{}\"", d[..12].iter().map(|b| format!("{b:02x}")).collect::<String>())
}

/// Builds the plan of `[from_ms, to_ms)` from `rows` (time order, open rows rescanned): from
/// the key fragment at or before `from_ms` to the last fragment starting before `to_ms`, all
/// of one sample entry (a change of resolution ends it). `None`: no footage.
pub fn build(root: &footage::Roots, rows: &[FileRow], from_ms: u64, to_ms: u64, etag: String) -> Result<Option<Plan>, String> {
    let Some(mut pos) = footage::locate(rows, from_ms) else { return Ok(None) };
    let Some(entry): Option<Arc<Entry>> = rows[pos.0].entry.clone() else { return Ok(None) };
    let (init, _) = entry.init()?;
    let origin_90k = rows[pos.0].frags[pos.1].start_90k;
    let mut plan = Plan { total: init.len() as u64, init, files: Vec::new(), frags: Vec::new(), origin_90k, start_ms: origin_90k / TICKS_PER_MS, end_ms: 0, etag };
    let mut open: Option<(usize, File, InitInfo)> = None;
    loop {
        let row = &rows[pos.0];
        let frag = row.frags[pos.1];
        if frag.t_ms() >= to_ms || row.entry.as_ref().is_none_or(|e| **e != *entry) {
            break;
        }
        if open.as_ref().is_none_or(|o| o.0 != pos.0) {
            // a folder not known any more reads as a file gone (skipped); a path outside its
            // folder is refused below
            let p = match footage::path_of(root, row) {
                Some(p) => p,
                // the empty path: opening fails, it does not exist
                None if root.get(row.folder_id).is_none() => PathBuf::new(),
                None => return Err(format!("{}: outside the recordings folder", row.file)),
            };
            match remux::open(&p, row.init_len) {
                Ok((f, i)) => {
                    plan.files.push((p, row.init_len));
                    open = Some((pos.0, f, i));
                }
                Err(e) if p.exists() => {
                    // there but not playable (another clock, a broken init): said, never a
                    // file with wrong times
                    return Err(e);
                }
                Err(e) => {
                    // a file gone meanwhile (retention, a deleted clip): skip it
                    tracing::debug!("{e}");
                    match footage::next(rows, (pos.0, rows[pos.0].frags.len().saturating_sub(1))) {
                        Some(n) => {
                            pos = n;
                            continue;
                        }
                        None => break,
                    }
                }
            }
        }
        let (_, f, init) = open.as_mut().expect("opened above");
        let seq = plan.frags.len() as u32 + 1;
        let (traf, _) = remux::read_moof(f, &frag, init)?;
        let samples = remux::chosen(&traf, false);
        let (h, ranges) = remux::header(seq, frag.start_90k.saturating_sub(origin_90k), &samples)?;
        let pf = PlanFrag { file: plan.files.len() as u32 - 1, frag, at: plan.total, header_len: h.len() as u32, ranges };
        plan.total += pf.len();
        plan.end_ms = frag.end_90k() / TICKS_PER_MS;
        plan.frags.push(pf);
        match footage::next(rows, pos) {
            Some(n) => pos = n,
            None => break,
        }
    }
    Ok((!plan.frags.is_empty()).then_some(plan))
}

/// A plan's size and footage, for listings (`GET exports`) without the plan itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub total: u64,
    pub start_ms: u64,
    pub end_ms: u64,
}

impl From<&Plan> for Summary {
    fn from(p: &Plan) -> Self {
        Self { total: p.total, start_ms: p.start_ms, end_ms: p.end_ms }
    }
}

/// A camera's range: (camera, from_ms, to_ms).
pub type RangeKey = (u64, u64, u64);

/// The plans recently answered, by ETag (RAM only); the last plan of each range that held a
/// file still being written ([`Plans::set_open`]); the summaries of plans built for a
/// listing ([`Plans::summary`]).
#[derive(Debug, Default)]
pub struct Plans {
    recent: Mutex<VecDeque<Arc<Plan>>>,
    open: Mutex<VecDeque<(RangeKey, Arc<Plan>)>>,
    summaries: Mutex<VecDeque<(String, Option<Summary>)>>,
}

impl Plans {
    pub fn get(&self, etag: &str) -> Option<Arc<Plan>> {
        let mut q = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        let i = q.iter().position(|p| p.etag == etag)?;
        let p = q.remove(i)?;
        q.push_front(p.clone());
        Some(p)
    }

    pub fn put(&self, p: Arc<Plan>) {
        let mut q = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        q.retain(|o| o.etag != p.etag);
        q.push_front(p);
        while q.len() > PLANS_MAX || (q.len() > 1 && q.iter().map(|p| p.frags.len()).sum::<usize>() > PLAN_FRAGS_MAX) {
            q.pop_back();
        }
    }

    /// The plan just answered for range `key`: kept when one of its files was still being
    /// written (its rows, so its ETag, change with every fragment written), else (`None`)
    /// the range's kept plan is forgotten (its files are closed: its ETag holds).
    pub fn set_open(&self, key: RangeKey, p: Option<Arc<Plan>>) {
        let mut q = self.open.lock().unwrap_or_else(|e| e.into_inner());
        q.retain(|(k, _)| *k != key);
        if let Some(p) = p {
            q.push_front((key, p));
            q.truncate(PLANS_MAX);
        }
    }

    /// The plan kept by [`Plans::set_open`] for range `key`: the `Range` requests that go on
    /// with a download or a seek read the same bytes (same length, same ETag) instead of a
    /// plan built again from the grown file.
    pub fn open_plan(&self, key: RangeKey) -> Option<Arc<Plan>> {
        self.open.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(k, _)| *k == key).map(|(_, p)| p.clone())
    }

    /// The summary of the plan of ETag `etag` (`Some(None)`: no footage), when known.
    pub fn summary(&self, etag: &str) -> Option<Option<Summary>> {
        if let Some(p) = self.recent.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|p| p.etag == etag) {
            return Some(Some(Summary::from(&**p)));
        }
        self.summaries.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(e, _)| e == etag).map(|(_, s)| *s)
    }

    pub fn put_summary(&self, etag: String, s: Option<Summary>) {
        let mut q = self.summaries.lock().unwrap_or_else(|e| e.into_inner());
        q.retain(|(e, _)| *e != etag);
        q.push_front((etag, s));
        q.truncate(SUMMARIES_MAX);
    }
}

/// Whether a `Range` header goes on with a body already begun (it does not start at byte 0).
pub fn continues(range: Option<&str>) -> bool {
    let Some(spec) = range.and_then(|h| h.trim().strip_prefix("bytes=")) else { return false };
    let Some((a, _)) = spec.trim().split_once('-') else { return false };
    a.trim().parse::<u64>().map_or(a.trim().is_empty(), |a| a > 0)
}

/// What a `Range` header asks of `total` bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeAsk {
    /// No (usable) range: the whole body.
    Whole,
    /// Bytes `a..=b`.
    Part(u64, u64),
    /// 416.
    Unsatisfiable,
}

/// Reads a single `bytes=` range (`a-b`, `a-`, `-n`); several ranges or a garbled header
/// are ignored (the whole body, as RFC 9110 allows).
pub fn parse_range(h: Option<&str>, total: u64) -> RangeAsk {
    let Some(spec) = h.and_then(|h| h.trim().strip_prefix("bytes=")) else { return RangeAsk::Whole };
    if spec.contains(',') {
        return RangeAsk::Whole;
    }
    let Some((a, b)) = spec.trim().split_once('-') else { return RangeAsk::Whole };
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() {
        let Ok(n) = b.parse::<u64>() else { return RangeAsk::Whole };
        if n == 0 || total == 0 {
            return RangeAsk::Unsatisfiable;
        }
        return RangeAsk::Part(total - n.min(total), total - 1);
    }
    let Ok(a) = a.parse::<u64>() else { return RangeAsk::Whole };
    let b = if b.is_empty() {
        u64::MAX
    } else {
        match b.parse::<u64>() {
            Ok(b) if b >= a => b,
            _ => return RangeAsk::Whole,
        }
    };
    if a >= total { RangeAsk::Unsatisfiable } else { RangeAsk::Part(a, b.min(total - 1)) }
}

/// Whether `If-None-Match` names `etag` (or `*`).
pub fn matches(if_none_match: Option<&str>, etag: &str) -> bool {
    if_none_match.is_some_and(|v| v.split(',').map(|t| t.trim().trim_start_matches("W/")).any(|t| t == etag || t == "*"))
}

/// Reads bytes `[pos, end)` of a plan's output.
pub struct PlanReader {
    plan: Arc<Plan>,
    pos: u64,
    end: u64,
    file: Option<(u32, File, InitInfo)>,
    /// The last built header: (fragment index, bytes).
    header: Option<(usize, Vec<u8>)>,
}

impl PlanReader {
    pub fn new(plan: Arc<Plan>, from: u64, to_incl: u64) -> Self {
        let end = (to_incl + 1).min(plan.total);
        Self { plan, pos: from, end, file: None, header: None }
    }

    fn file(&mut self, i: u32) -> io::Result<&mut (u32, File, InitInfo)> {
        if self.file.as_ref().is_none_or(|f| f.0 != i) {
            let (p, init_len) = &self.plan.files[i as usize];
            let (f, init) = remux::open(p, *init_len).map_err(io::Error::other)?;
            self.file = Some((i, f, init));
        }
        Ok(self.file.as_mut().expect("opened"))
    }

    /// Fills `buf` from the current position; 0 at the end.
    fn fill(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let want = (self.end - self.pos).min(buf.len() as u64) as usize;
        let init_len = self.plan.init.len() as u64;
        if self.pos < init_len {
            let n = want.min((init_len - self.pos) as usize);
            buf[..n].copy_from_slice(&self.plan.init[self.pos as usize..][..n]);
            return Ok(n);
        }
        let plan = self.plan.clone();
        let i = plan.frags.partition_point(|f| f.at <= self.pos) - 1;
        let pf = &plan.frags[i];
        let mut off = self.pos - pf.at;
        if off < u64::from(pf.header_len) {
            if self.header.as_ref().is_none_or(|h| h.0 != i) {
                let (_, f, init) = self.file(pf.file)?;
                let (traf, _) = remux::read_moof(f, &pf.frag, init).map_err(io::Error::other)?;
                let samples = remux::chosen(&traf, false);
                let (h, ranges) = remux::header(i as u32 + 1, pf.frag.start_90k.saturating_sub(plan.origin_90k), &samples).map_err(io::Error::other)?;
                if h.len() != pf.header_len as usize || ranges != pf.ranges {
                    return Err(io::Error::other("a recording changed while it was read"));
                }
                self.header = Some((i, h));
            }
            let h = &self.header.as_ref().expect("built").1;
            let n = want.min(h.len() - off as usize);
            buf[..n].copy_from_slice(&h[off as usize..][..n]);
            return Ok(n);
        }
        off -= u64::from(pf.header_len);
        for &(o, l) in &pf.ranges {
            if off < l {
                let n = want.min((l - off) as usize);
                let (_, f, _) = self.file(pf.file)?;
                use std::io::{Seek, SeekFrom};
                f.seek(SeekFrom::Start(o + off))?;
                f.read_exact(&mut buf[..n])?;
                return Ok(n);
            }
            off -= l;
        }
        Err(io::Error::other("plan position past its fragment"))
    }
}

impl Read for PlanReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.end || buf.is_empty() {
            return Ok(0);
        }
        let n = self.fill(buf)?;
        self.pos += n as u64;
        Ok(n)
    }
}

/// Counts as activity (no idle exit) until dropped.
pub struct Busy(Arc<crate::server::Activity>);

impl Busy {
    pub fn new(activity: Arc<crate::server::Activity>) -> Self {
        activity.begin();
        Self(activity)
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// The next chunk of `r`, whole but for the last one (a read may stop at each header or range
/// edge); empty: the end.
fn chunk<R: Read>(r: &mut R) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; CHUNK];
    let mut n = 0;
    while n < CHUNK {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    buf.truncate(n);
    Ok(buf)
}

type Reading<R> = tokio::task::JoinHandle<(R, io::Result<Vec<u8>>)>;

fn read_next<R: Read + Send + 'static>(mut r: R) -> Reading<R> {
    tokio::task::spawn_blocking(move || {
        let c = chunk(&mut r);
        (r, c)
    })
}

/// The bytes of `r` as a body, one chunk read ahead of the client. Between two chunks no
/// thread is held: the daemon has few blocking threads and every index query needs one, so a
/// player left paused must not keep one. The activity counts until the body ends or its
/// client leaves.
pub fn body<R: Read + Send + 'static>(r: R, activity: Arc<crate::server::Activity>) -> axum::body::Body {
    let start = Some((read_next(r), Busy::new(activity)));
    axum::body::Body::from_stream(futures_util::stream::unfold(start, |st| async move {
        let (reading, busy) = st?;
        match reading.await {
            Ok((_, Ok(c))) if c.is_empty() => None,
            Ok((r, Ok(c))) => Some((Ok(c), Some((read_next(r), busy)))),
            Ok((_, Err(e))) => Some((Err(e), None)),
            Err(e) => Some((Err(io::Error::other(e)), None)),
        }
    }))
}

/// A plan's bytes `[a, b]`.
pub fn stream(plan: Arc<Plan>, a: u64, b: u64, activity: Arc<crate::server::Activity>) -> axum::body::Body {
    body(PlanReader::new(plan, a, b), activity)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_are_read() {
        use RangeAsk::*;
        assert_eq!(parse_range(None, 100), Whole);
        assert_eq!(parse_range(Some("bytes=0-9"), 100), Part(0, 9));
        assert_eq!(parse_range(Some("bytes=90-200"), 100), Part(90, 99));
        assert_eq!(parse_range(Some("bytes=50-"), 100), Part(50, 99));
        assert_eq!(parse_range(Some("bytes=-10"), 100), Part(90, 99));
        assert_eq!(parse_range(Some("bytes=-200"), 100), Part(0, 99));
        assert_eq!(parse_range(Some("bytes=100-"), 100), Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=-0"), 100), Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=5-1"), 100), Whole);
        assert_eq!(parse_range(Some("bytes=0-1,5-6"), 100), Whole);
        assert_eq!(parse_range(Some("items=0-1"), 100), Whole);
        assert!(matches(Some("\"ab\""), "\"ab\"") && matches(Some("W/\"x\", \"ab\""), "\"ab\"") && matches(Some("*"), "\"ab\""));
        assert!(!matches(Some("\"ac\""), "\"ab\"") && !matches(None, "\"ab\""));
        assert!(continues(Some("bytes=500-")) && continues(Some("bytes=10-19")) && continues(Some("bytes=-100")));
        assert!(!continues(None) && !continues(Some("bytes=0-")) && !continues(Some("bytes=0-99")) && !continues(Some("bytes=x-")) && !continues(Some("items=5-")));
    }

    /// Paused clients hold no blocking thread: with a single one, several bodies and other
    /// blocking work go on.
    #[test]
    fn a_body_nobody_reads_holds_no_thread() {
        use futures_util::StreamExt;
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().max_blocking_threads(1).build().unwrap();
        rt.block_on(async {
            let activity = Arc::new(crate::server::Activity::default());
            let data: Vec<u8> = (0..CHUNK * 5 + 7).map(|i| (i % 251) as u8).collect();
            let mut bodies: Vec<_> = (0..6).map(|_| body(io::Cursor::new(data.clone()), activity.clone()).into_data_stream()).collect();
            for b in &mut bodies {
                assert_eq!(b.next().await.unwrap().unwrap().len(), CHUNK);
            }
            let other = tokio::time::timeout(std::time::Duration::from_secs(10), tokio::task::spawn_blocking(|| 1)).await;
            assert_eq!(other.expect("a free thread").unwrap(), 1);
            let mut last = bodies.pop().unwrap();
            drop(bodies);
            let mut got = data[..CHUNK].to_vec();
            while let Some(c) = last.next().await {
                got.extend_from_slice(&c.unwrap());
            }
            assert!(got == data);
        });
    }

    fn plan(etag: &str, total: u64) -> Arc<Plan> {
        Arc::new(Plan { init: Vec::new(), files: Vec::new(), frags: Vec::new(), origin_90k: 0, total, start_ms: 1, end_ms: 2, etag: etag.into() })
    }

    #[test]
    fn open_plans_and_summaries_are_kept() {
        let ps = Plans::default();
        // the plan of a range with an open file, by range
        assert!(ps.open_plan((1, 10, 20)).is_none());
        ps.set_open((1, 10, 20), Some(plan("\"a\"", 100)));
        ps.set_open((1, 10, 20), Some(plan("\"b\"", 200)));
        ps.set_open((2, 10, 20), Some(plan("\"c\"", 300)));
        assert_eq!(ps.open_plan((1, 10, 20)).unwrap().etag, "\"b\"", "the latest of a range");
        assert_eq!(ps.open_plan((2, 10, 20)).unwrap().total, 300);
        for i in 0..PLANS_MAX as u64 {
            ps.set_open((9, i, i + 1), Some(plan("\"x\"", 1)));
        }
        assert!(ps.open_plan((1, 10, 20)).is_none(), "at most PLANS_MAX ranges");
        ps.set_open((9, 0, 1), None);
        assert!(ps.open_plan((9, 0, 1)).is_none(), "its files closed: forgotten");
        assert!(ps.open_plan((9, 1, 2)).is_some());
        // summaries: from a recent plan, or kept alone (no footage too)
        assert_eq!(ps.summary("\"d\""), None);
        ps.put(plan("\"d\"", 400));
        assert_eq!(ps.summary("\"d\""), Some(Some(Summary { total: 400, start_ms: 1, end_ms: 2 })));
        ps.put_summary("\"e\"".into(), None);
        ps.put_summary("\"f\"".into(), Some(Summary { total: 5, start_ms: 6, end_ms: 7 }));
        assert_eq!(ps.summary("\"e\""), Some(None));
        assert_eq!(ps.summary("\"f\"").unwrap().unwrap().total, 5);
    }
}
