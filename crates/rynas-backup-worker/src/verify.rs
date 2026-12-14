//! B1 rotating data verification in the worker (docs/backup/b1-work-packages.md, package B).
//!
//! [`verify`] reads the data of slices `from`, `from + 1` … (mod `total`), at most `max` of
//! them, and stops after `time_limit_s` at a slice boundary; it answers which slices were
//! read without error and where the next run starts. The structure check (index,
//! snapshots, trees) runs every time.
//!
//! rustic's check always repeats the structure check before reading data and reads one
//! residue class of pack ids per call (`ReadSubsetOption::IdSubSet((n, m))`: packs with
//! `id % m == n % m`). Reading slice after slice would walk every tree once per slice, so
//! slice `n` of a power-of-two `total` is the pack ids with `id % total == bitrev(n)`: an
//! aligned block of 2^k consecutive slices is then a single residue class modulo
//! `total / 2^k`, read by one call. Without a time limit a range of slices costs at most
//! two calls per bit; with one, the first call reads one slice and measures the structure
//! check and the reading speed, and each next call reads the largest aligned block that
//! still fits before the limit. After the first call the cache is trusted (it was just
//! verified).

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rustic_core::{
    CheckOptions, OpenStatus, Progress, ProgressBars, ProgressType, ReadSubsetOption, Repository,
    RepositoryOptions, RusticProgress,
};
use rynas_api_types::backup::WorkerEvent;

use crate::{Cx, Res, err, redact};

/// Most slices a verification may cut the repository in.
const MAX_TOTAL: u32 = 1 << 16;
/// Safety margin on the time a call is expected to take.
const MARGIN: f64 = 1.15;

pub(crate) fn verify(cx: &Cx, total: u32, from: u32, max: u32, time_limit_s: u32) -> Res<WorkerEvent> {
    if total == 0 || total > MAX_TOTAL {
        return Err(format!("a verification cuts the repository in 1 to {MAX_TOTAL} slices"));
    }
    let phase = Arc::new(Mutex::new(Phase::default()));
    let repo = open_watched(cx, Watch(phase.clone()))?;
    let start = Instant::now();
    let mut clock = || start.elapsed().as_secs_f64();
    let mut call = |pos: u32, len: u32, first: bool| -> Res<Call> {
        let (n, m) = subset(total, pos, len);
        let opts = if len == 0 {
            CheckOptions::default()
        } else {
            CheckOptions::default()
                .read_data(true)
                .read_data_subset(ReadSubsetOption::IdSubSet((n, m)))
        };
        *lock(&phase) = Phase::default();
        let t0 = Instant::now();
        let res = repo.check(opts.trust_cache(!first)).map_err(err)?;
        let elapsed = t0.elapsed().as_secs_f64();
        let ph = std::mem::take(&mut *lock(&phase));
        let data_s = ph.start.map_or(elapsed, |s| s.elapsed().as_secs_f64()).min(elapsed);
        let found = res
            .0
            .iter()
            .map(|(level, e)| (format!("{level:?}") == "Error", redact(&e.to_string())))
            .collect();
        Ok(Call { found, bytes: ph.bytes, structure_s: elapsed - data_s, data_s })
    };
    let limit = (time_limit_s > 0).then_some(f64::from(time_limit_s));
    rotate(total, from, max, limit, &mut clock, &mut call)
}

/// What one rustic check answered: its findings (`true`: an error) and timing.
struct Call {
    found: Vec<(bool, String)>,
    bytes: u64,
    structure_s: f64,
    data_s: f64,
}

/// The rotation over `max` slices from `from`: `call(pos, len, first)` checks the aligned
/// block of `len` slices from `pos` (`len` 0: the structure alone), `clock` gives the
/// seconds since the start; with a `limit` (seconds) the next block is sized to end before
/// it, and the rotation stops when not even one slice fits.
fn rotate(
    total: u32,
    from: u32,
    max: u32,
    limit: Option<f64>,
    clock: &mut dyn FnMut() -> f64,
    call: &mut dyn FnMut(u32, u32, bool) -> Res<Call>,
) -> Res<WorkerEvent> {
    let (from, max) = (from % total, max.min(total));
    let mut out = Found::default();
    let (mut done, mut read_bytes, mut stopped) = (0u32, 0u64, false);
    let mut est = Estimate::default();
    if max == 0 {
        crate::emit(&WorkerEvent::Step { title: "checking the repository structure".into() });
        out.add(&call(0, 0, true)?.found);
    }
    while done < max {
        let pos = (from + done) % total;
        let cap = (max - done).min(total - pos);
        let mut len = largest_block(total, pos, cap);
        if let Some(limit) = limit {
            if done == 0 {
                len = 1;
            } else {
                let left = limit - clock();
                while len > 1 && est.cost(len) > left {
                    len /= 2;
                }
                if est.cost(len) > left {
                    stopped = true;
                    break;
                }
            }
        }
        let last = pos + len - 1;
        let what = if len == 1 { format!("slice {pos}") } else { format!("slices {pos}–{last}") };
        crate::emit(&WorkerEvent::Step { title: format!("reading {what} of {total}") });
        let c = match call(pos, len, done == 0) {
            Ok(c) => c,
            // nothing read yet: the operation failed; else keep what was read
            Err(e) if done == 0 => return Err(e),
            Err(e) => {
                out.warn(format!("the verification stopped at slice {pos}: {e}"));
                break;
            }
        };
        est.add(c.structure_s, c.data_s, len);
        read_bytes += c.bytes;
        let before = out.error_count;
        out.add(&c.found);
        let found = out.error_count - before;
        if found == 0 {
            out.slices.extend(pos..=last);
            crate::log(format!("{what}: no errors"));
        } else {
            crate::log(format!("{what}: {found} errors"));
        }
        done += len;
    }
    Ok(WorkerEvent::Verified {
        slices: out.slices,
        next: (from + done) % total,
        read_bytes,
        stopped_at_limit: stopped,
        errors: out.errors,
        warnings: out.warnings,
    })
}

/// One check with `opts` ([`rynas_api_types::backup::WorkerOp::Check`]) and the size of the
/// data packs it read back.
pub(crate) fn check_counting(cx: &Cx, opts: CheckOptions) -> Res<(rustic_core::CheckResults, u64)> {
    let phase = Arc::new(Mutex::new(Phase::default()));
    let repo = open_watched(cx, Watch(phase.clone()))?;
    let res = repo.check(opts).map_err(err)?;
    let bytes = lock(&phase).bytes;
    Ok((res, bytes))
}

/// The repository with progress bars that also time the data phase of each check.
fn open_watched(cx: &Cx, watch: Watch) -> Res<Repository<OpenStatus>> {
    let (be, env) = crate::backend_options(cx.spec, cx.private)?;
    for (k, v) in env {
        // SAFETY: set before any thread of this process starts (backends start theirs when
        // they are created, right below)
        unsafe { std::env::set_var(k, v) };
    }
    let backends = be.to_backends().map_err(err)?;
    let opts = match cx.cache {
        Some(c) => RepositoryOptions::default().cache_dir(PathBuf::from(c)),
        None => RepositoryOptions::default().no_cache(true),
    };
    Repository::new_with_progress(&opts, &backends, watch)
        .map_err(err)?
        .open(&crate::credentials(cx.spec))
        .map_err(err)
}

/// Errors and warnings of the checks so far (each said once: the structure check repeats
/// in every call), and the slices read without error.
#[derive(Default)]
struct Found {
    slices: Vec<u32>,
    errors: Vec<String>,
    warnings: Vec<String>,
    seen: BTreeSet<String>,
    /// Errors found by every call, repeats included.
    error_count: usize,
}

impl Found {
    fn add(&mut self, found: &[(bool, String)]) {
        for (error, text) in found {
            if *error {
                self.error_count += 1;
                if self.seen.insert(format!("e{text}")) {
                    self.errors.push(text.clone());
                }
            } else if self.seen.insert(format!("w{text}")) {
                self.warnings.push(text.clone());
            }
        }
    }

    fn warn(&mut self, text: String) {
        self.warnings.push(redact(&text));
    }
}

/// What the checks so far took: the structure part of the last one and the data reading
/// per slice, to size the next block before the time limit.
#[derive(Default)]
struct Estimate {
    structure_s: f64,
    data_s: f64,
    slices: u32,
}

impl Estimate {
    fn add(&mut self, structure_s: f64, data_s: f64, slices: u32) {
        self.structure_s = structure_s;
        self.data_s += data_s;
        self.slices += slices;
    }

    /// Expected seconds of a call reading `len` slices.
    fn cost(&self, len: u32) -> f64 {
        let per_slice = if self.slices == 0 { 0.0 } else { self.data_s / f64::from(self.slices) };
        (self.structure_s + per_slice * f64::from(len)) * MARGIN
    }
}

/// The largest block of slices from `pos`, at most `cap`, that one call reads: a power of
/// two that `pos` is a multiple of (one slice when `total` is not a power of two).
fn largest_block(total: u32, pos: u32, cap: u32) -> u32 {
    if !total.is_power_of_two() || cap == 0 {
        return 1;
    }
    let mut len = if pos == 0 { total } else { 1 << pos.trailing_zeros() };
    while len > cap {
        len /= 2;
    }
    len
}

/// `(n, m)` of `IdSubSet` for the aligned block of `len` slices from `start`: slice `s` of a
/// power-of-two `total` is the pack ids with `id % total == bitrev(s)`, so the block is the
/// ids with `id % (total / len) == bitrev(start)`. Otherwise slice `s` is `id % total == s`.
fn subset(total: u32, start: u32, len: u32) -> (u32, u32) {
    if !total.is_power_of_two() {
        return (start % total, total);
    }
    let bits = total.trailing_zeros();
    (bitrev(start, bits), total / len)
}

/// `x` with its lowest `bits` bits in reverse order.
fn bitrev(x: u32, bits: u32) -> u32 {
    if bits == 0 { 0 } else { x.reverse_bits() >> (32 - bits) }
}

// ---- timing the data phase ----

/// When the last check started reading pack data, and how much it was to read.
#[derive(Debug, Default)]
struct Phase {
    start: Option<Instant>,
    bytes: u64,
}

fn lock(p: &Mutex<Phase>) -> std::sync::MutexGuard<'_, Phase> {
    p.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The worker's progress bars, noting the data phase of a check.
#[derive(Debug, Clone)]
struct Watch(Arc<Mutex<Phase>>);

impl ProgressBars for Watch {
    fn progress(&self, t: ProgressType, prefix: &str) -> Progress {
        let inner = crate::Bars.progress(t, prefix);
        if matches!(t, ProgressType::Bytes) && prefix.starts_with("reading pack data") {
            lock(&self.0).start = Some(Instant::now());
            return Progress::new(DataBar { inner, phase: self.0.clone() });
        }
        inner
    }
}

/// The data bar: its length is the size of the packs read.
struct DataBar {
    inner: Progress,
    phase: Arc<Mutex<Phase>>,
}

impl std::fmt::Debug for DataBar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DataBar")
    }
}

impl RusticProgress for DataBar {
    fn is_hidden(&self) -> bool {
        self.inner.is_hidden()
    }
    fn set_length(&self, len: u64) {
        lock(&self.phase).bytes = len;
        self.inner.set_length(len);
    }
    fn set_title(&self, title: &str) {
        self.inner.set_title(title);
    }
    fn inc(&self, inc: u64) {
        self.inner.inc(inc);
    }
    fn finish(&self) {
        self.inner.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every aligned block is exactly the residue class it is read as.
    #[test]
    fn blocks_are_residue_classes() {
        let total = 256;
        let mut len = 1;
        while len <= total {
            for start in (0..total).step_by(len as usize) {
                let (n, m) = subset(total, start, len);
                let want: BTreeSet<u32> = (start..start + len).map(|s| bitrev(s, 8)).collect();
                let got: BTreeSet<u32> = (0..total).filter(|r| r % m == n % m).collect();
                assert_eq!(want, got, "block {start}+{len}");
            }
            len *= 2;
        }
        assert_eq!(subset(12, 5, 1), (5, 12));
    }

    /// The blocks of any range cover it exactly, in few calls.
    #[test]
    fn ranges_split_into_few_blocks() {
        for (from, max) in [(0, 256), (0, 5), (3, 5), (250, 20), (17, 200), (255, 1), (1, 255)] {
            let (mut done, mut calls, mut seen) = (0, 0, BTreeSet::new());
            while done < max {
                let pos = (from + done) % 256;
                let len = largest_block(256, pos, (max - done).min(256 - pos));
                assert_eq!(pos % len, 0);
                let (n, m) = subset(256, pos, len);
                seen.extend((0..256u32).filter(|r| r % m == n % m));
                done += len;
                calls += 1;
            }
            assert_eq!(done, max);
            assert_eq!(seen.len() as u32, max);
            assert!(calls <= 16, "{from}+{max}: {calls} calls");
        }
        assert_eq!(largest_block(256, 0, 256), 256);
        assert_eq!(largest_block(12, 0, 12), 1);
    }

    #[test]
    fn the_estimate_halves_blocks() {
        let mut e = Estimate::default();
        e.add(10.0, 2.0, 1);
        assert!(e.cost(1) < 14.0 && e.cost(8) > 25.0);
    }

    /// A fake repository: each call takes 10 s of structure check and 2 s per slice; slice
    /// `bad` holds a corrupted pack; every call repeats the same structure warning.
    fn fake(
        total: u32,
        from: u32,
        max: u32,
        limit: Option<f64>,
        bad: Option<u32>,
    ) -> (WorkerEvent, f64, u32) {
        let now = std::cell::Cell::new(0.0);
        let calls = std::cell::Cell::new(0);
        let mut clock = || now.get();
        let mut call = |pos: u32, len: u32, _first: bool| -> Res<Call> {
            now.set(now.get() + 10.0 + 2.0 * f64::from(len));
            calls.set(calls.get() + 1);
            let mut found = vec![(false, "an unused blob".to_string())];
            if bad.is_some_and(|b| (pos..pos + len).contains(&b)) {
                found.push((true, "pack hash mismatch".to_string()));
            }
            Ok(Call { found, bytes: u64::from(len) * 100, structure_s: 10.0, data_s: 2.0 * f64::from(len) })
        };
        let ev = rotate(total, from, max, limit, &mut clock, &mut call).unwrap();
        (ev, now.get(), calls.get())
    }

    /// A time-limited verification stops before the limit at a slice boundary; the next
    /// one continues where it stopped, until every slice was read.
    #[test]
    fn time_limit_stops_and_the_next_run_resumes() {
        let (mut from, mut read) = (200u32, BTreeSet::new());
        for run in 0..20 {
            let (ev, took, _) = fake(256, from, 256, Some(120.0), None);
            let WorkerEvent::Verified { slices, next, stopped_at_limit, read_bytes, .. } = ev else { panic!() };
            assert!(took <= 120.0, "run {run} took {took}");
            assert!(!slices.is_empty());
            assert_eq!(slices[0], from);
            assert_eq!(next, (from + slices.len() as u32) % 256);
            assert_eq!(read_bytes, slices.len() as u64 * 100);
            read.extend(slices);
            from = next;
            if read.len() == 256 {
                return;
            }
            assert!(stopped_at_limit);
        }
        panic!("not every slice read in 20 runs: {}", read.len());
    }

    /// Without a limit: few calls; an error marks its block and is said once.
    #[test]
    fn errors_mark_their_block() {
        let (ev, _, calls) = fake(256, 0, 256, None, None);
        let WorkerEvent::Verified { slices, next, warnings, .. } = ev else { panic!() };
        assert_eq!((slices.len(), next, calls), (256, 0, 1));
        assert_eq!(warnings.len(), 1);
        let (ev, _, calls) = fake(256, 3, 13, None, Some(9));
        let WorkerEvent::Verified { slices, next, errors, warnings, .. } = ev else { panic!() };
        assert_eq!(next, 16);
        assert!(calls <= 4, "{calls}");
        // blocks 3, 4–7, 8–15: the corrupted pack's block is not counted as read
        assert_eq!(slices, (3..8).collect::<Vec<u32>>());
        assert_eq!(errors, vec!["pack hash mismatch".to_string()]);
        assert_eq!(warnings.len(), 1);
        // the structure alone
        let (ev, _, calls) = fake(256, 0, 0, None, None);
        assert!(matches!(ev, WorkerEvent::Verified { ref slices, next: 0, .. } if slices.is_empty()));
        assert_eq!(calls, 1);
    }
}
