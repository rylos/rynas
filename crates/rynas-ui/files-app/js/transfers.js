// Transfers: the jobs the NAS runs (copy, move, delete) and the uploads
// this page sends, one model for both. The drawer lists them; the dialog
// shows one in detail, with its speed chart.

import { api, notifyUnauth } from "./api.js";
import { prefs } from "./prefs.js";
import { t, count, errText, LOCALE } from "./i18n.js";
import { esc, size, sizeParts, speed, duration, clock, int, num, of, isBinary, baseName, parentOf, dateTime } from "./format.js";
import { svg } from "./icons.js";
import { h, $, toast, errorToast } from "./ui.js";
import { host, mount, activeElement, connected, emit, realTarget } from "./host.js";

const jobs = new Map(); // id -> job
const local = new Map(); // uploads: id -> controller {pause, resume, cancel, answer}
let since = 0;
let pollTimer = 0;
let polling = null; // the poll in flight
let pollAgain = null; // a poll asked for while one was in flight
let pollErrors = 0; // failed polls in a row, for the backoff
let unauth = false; // the session is gone: no polling until the page is back in use
let app = null;
let firstPoll = true;
const dialogs = new Map(); // id -> dialog view
const became = new Map(); // a job run again -> its new id
const seenFinished = new Set();
const seenConflict = new Set();
// failed jobs the user has seen in the drawer (the job objects are replaced at every poll)
const seenFail = new Set();

const OP = {
  copy: { icon: "copy", running: "files.transfers.copying", done: "files.transfers.copy_complete", verified: "files.transfers.copy_complete_verified", noun: "files.transfers.op.copy" },
  move: { icon: "move", running: "files.transfers.moving", done: "files.transfers.move_complete", verified: "files.transfers.move_complete_verified", noun: "files.transfers.move" },
  delete: { icon: "trash", running: "files.transfers.deleting", done: "files.transfers.deletion_complete", noun: "files.transfers.deletion" },
  upload: { icon: "upload", running: "files.transfers.uploading", done: "files.transfers.upload_complete", noun: "files.transfers.upload" },
  compress: { icon: "archive", running: "files.transfers.compressing", done: "files.transfers.archive_created", noun: "files.common.compression" },
  extract: { icon: "archive", running: "files.transfers.extracting", done: "files.transfers.extraction_complete", noun: "files.transfers.extraction" },
  sync: { icon: "refresh", running: "files.transfers.syncing", done: "files.transfers.sync_complete", noun: "files.transfers.op.sync" },
  perms: { icon: "shield", running: "files.transfers.perms_running", done: "files.transfers.perms_complete", noun: "files.transfers.op.perms" },
};
const STATE = {
  queued: "files.transfers.state.queued", running: "files.transfers.state.running", paused: "files.transfers.state.paused", conflict: "files.transfers.state.conflict",
  done: "files.common.state.done", failed: "files.common.state.failed", cancelled: "files.common.state.canceled",
};
const PHASES = {
  copy: [["scan", "files.transfers.scan"], ["copy", "files.common.copy"], ["verify", "files.transfers.phase.verify"], ["flush", "files.transfers.phase.flush"], ["end", "files.transfers.done"]],
  move: [["scan", "files.transfers.scan"], ["move", "files.transfers.move"], ["verify", "files.transfers.phase.verify"], ["flush", "files.transfers.phase.flush"], ["end", "files.transfers.done"]],
  delete: [["scan", "files.transfers.phase.count"], ["delete", "files.transfers.deletion"], ["end", "files.transfers.done"]],
  perms: [["scan", "files.transfers.phase.count"], ["perms", "files.common.permissions"], ["end", "files.transfers.done"]],
  upload: [["copy", "files.transfers.sending"], ["end", "files.transfers.done"]],
  compress: [["scan", "files.transfers.scan"], ["compress", "files.common.compression"], ["flush", "files.transfers.phase.flush"], ["end", "files.transfers.done"]],
  extract: [["extract", "files.transfers.extraction"], ["flush", "files.transfers.phase.flush"], ["end", "files.transfers.done"]],
  sync: [["scan", "files.transfers.scan"], ["copy", "files.common.copy"], ["verify", "files.transfers.phase.verify"], ["flush", "files.transfers.phase.flush"], ["end", "files.transfers.done"]],
};
// what to do with the names already there, as the NAS calls it
const POLICIES = {
  ask: "files.transfers.ask_each", skip: "files.common.skip", overwrite: "files.common.overwrite", rename: "files.common.keep_both", newer: "files.common.overwrite_newer",
};
const LIMITS = [0, 5, 10, 25, 50, 100, 200, 500];
// speed samples kept per job: past this the older ones are thinned out (the NAS keeps as many)
const MAX_SAMPLES = 2400;
// the most recent samples are never thinned: the speed shown reads them
const KEEP_RECENT = 240;

/** Job `id`, or the one that took its place when it was run again. */
export function latest(id) {
  while (became.has(id)) id = became.get(id);
  return jobs.get(id);
}

// no data moves: counted by items, with no speed
const inPlace = (j) => j.op === "delete" || j.op === "perms";
export const finished = (j) => ["done", "failed", "cancelled"].includes(j.state);
// "done" where every item failed reads as a failure, with the first reason
const allFailed = (j) => j.state === "done" && j.progress.errors > 0 && j.progress.errors >= j.progress.files_done;
const shownState = (j) => (allFailed(j) ? "failed" : j.state);
// a refused permission: the place is in the path, the remedy in the shared folder's permissions
const PERM_HINT = "files.transfers.check_shared_folder_permissions";
// The NAS writes its messages in English, with a code: the code is what is shown, in the
// interface's language, and the message only where there is no text for the code. "internal"
// and "invalid_value" are general: there the message says more than the code.
const OWN_MSG = new Set(["", "internal", "invalid_value"]);
// `path`: the item a job's code is about, sent apart from its message (the folder of
// `into_itself`)
function codeText(code, msg, path) {
  if (code === "into_itself" && path) return t("files.transfers.folder_into_itself", { path });
  // A NAS older than the codes `verify_failed` and `into_itself` gives these reasons only in
  // its message, under a general code (`internal`, or none in records older than the codes;
  // `invalid_value`, the folder in the text): matched here for its jobs only.
  if ((!code || code === "internal") && msg === "verification failed: the copy differs from the original") {
    return t("files.transfers.copy_verification_failed");
  }
  const folder = code === "invalid_value" && msg?.match(/^“(.+)” cannot be copied or moved into itself$/s);
  if (folder) return t("files.transfers.folder_into_itself", { path: folder[1] });
  return (!OWN_MSG.has(code || "") && errText(code)) || msg || "";
}
// how a job ended, for the codes of the jobs themselves (not API error codes)
const JOB_CODES = {
  // the state says it already
  cancelled: () => "",
  interrupted: () => t("files.transfers.interrupted_restart_nas"),
  // the worker ended without a word: why, when its folders tell
  destination_gone: () => t("files.transfers.destination_gone"),
  source_gone: () => t("files.transfers.source_gone"),
  stopped: () => t("files.transfers.stopped_unexpectedly"),
};
const errorText = (e) => (e.code === "permission_denied" ? `${t("files.transfers.permission_denied")} · ${t(PERM_HINT)}` : codeText(e.code, e.msg));
// one failed item with where it failed, never a bare reason
const errorLine = (e) => (!e ? "" : e.path ? `${e.path}: ${errorText(e)}` : errorText(e));
const firstError = (j) => errorLine(j.errors?.[0]);
// why a whole job stopped, with the remedy when a permission was refused; nothing for a job
// that ended well (its message is a summary in English: "complete: 2 skipped")
function jobMsg(j) {
  if (j.state === "done" && !j.code) return "";
  if (JOB_CODES[j.code]) return JOB_CODES[j.code]();
  if (j.code === "permission_denied") {
    // the destination folder apart (`path`); a NAS older than that field has it only in its
    // English text
    const folder = j.path || j.msg?.match(/^you are not allowed to write to the folder “(.+)”$/s)?.[1];
    const reason = folder ? t("files.transfers.cannot_write_folder", { path: folder }) : t("files.transfers.permission_denied");
    return reason + " · " + t(PERM_HINT);
  }
  return codeText(j.code, j.msg, j.path);
}
const active = (j) => !finished(j);

export function init(theApp) {
  app = theApp;
  $("#xfer-icon").innerHTML = svg("transfers");
  $("#xfer-btn").onclick = () => toggleDrawer();
  $("#xfer-drawer-close").innerHTML = svg("close");
  $("#xfer-drawer-close").onclick = () => toggleDrawer(false);
  $("#xfer-clear").onclick = clearFinished;
  // a click outside the open drawer closes it
  addEventListener("mousedown", (e) => {
    const d = $("#xfer-drawer");
    const tg = realTarget(e);
    if (!d.hidden && !d.contains(tg) && !$("#xfer-btn").contains(tg) && !tg.closest?.("dialog")) d.hidden = true;
  }, true);
  // back in view, or back in use after the session ran out: look again now
  document.addEventListener("visibilitychange", () => !document.hidden && wake());
  addEventListener("focus", wake);
  addEventListener("rynas-files:auth", () => unauth && wake());
  poll();
}

/** Polls soon, also after the session ran out (there may be a new one). */
function wake() {
  unauth = false;
  pollErrors = 0;
  schedule(200);
}

// ---------- model ----------

function title(job) {
  const op = OP[job.op] || OP.copy;
  const n = job.info.sources.length;
  if (job.op === "upload") return t("files.transfers.op_n", { op: t(op.noun), n: count(job.progress.files_total || n, "files.common.count.files", int) });
  if (n === 1) return t("files.transfers.op_x", { op: t(op.noun), x: baseName(job.info.sources[0]) });
  return t("files.transfers.op_n", { op: t(op.noun), n: count(n, "files.common.count.items", int) });
}

/** "from → to"; a job that changes things where they are has no "to". */
const fromTo = (r) => (r.to ? `${r.from} → ${r.to}` : r.from);

function route(job) {
  // a remote path reads as the server's own address
  const show = (p) => (p && app?.displayPath ? app.displayPath(p) : p);
  const from = job.info.sources.length ? show(parentOf(job.info.sources[0])) : "";
  if (job.op === "perms") return { from, to: "" };
  if (job.op === "delete") return { from, to: job.info.permanent ? t("files.transfers.deleted_permanently") : t("files.transfers.recycle_bin") };
  if (job.op === "upload") return { from: t("files.transfers.computer"), to: show(job.info.dest) };
  if (job.op === "extract" || job.op === "sync") return { from: show(job.info.sources[0]), to: show(job.info.dest) };
  return { from, to: show(job.info.dest) };
}

/**
 * The percentage as shown: rounded down while the job runs, so it never
 * reaches 100 early nor goes back (99.5 → "100" → "99.9" looked broken);
 * one decimal below 10. 100 only once finished.
 */
function pctText(pct, done) {
  if (done && pct >= 1) return "100";
  const n = Math.min(pct * 100, 99.9);
  const one = n > 0 && n < 10;
  const v = one ? Math.floor(n * 10) / 10 : Math.floor(n);
  return num(v, one ? 1 : 0);
}

/** A count per second (files): two decimals below 1, one below 10, whole above, in the interface's language. */
function perSecond(n) {
  const v = n || 0;
  return v.toLocaleString(LOCALE, { maximumFractionDigits: v < 1 ? 2 : v < 10 ? 1 : 0 });
}

/** Everything the views show, worked out once per poll. */
export function stats(job) {
  const p = job.progress;
  const verify = job.verify && job.op !== "delete";
  const byBytes = p.bytes_total > 0 && !inPlace(job);
  // bytes that no verification will read (skipped, renamed, failed) count as verified
  const verified = verify ? p.verify_bytes + (p.verify_skip || 0) : 0;
  const totalWork = byBytes ? p.bytes_total * (verify ? 2 : 1) : p.files_total;
  const doneWork = byBytes ? p.bytes_done + verified : p.files_done;
  let pct = totalWork > 0 ? Math.min(1, doneWork / totalWork) : job.state === "done" ? 1 : 0;
  if (job.state === "done") pct = 1;
  const s = job.samples;
  const elapsed = job.active_ms + (job.state === "running" && job._polledAt ? Date.now() - job._polledAt : 0);
  // throughput: bytes moved plus bytes verified, never the bytes done without moving data
  // (skipped, cloned, renamed: x[4], 0 in the samples of an older NAS)
  const work = (x) => (byBytes ? x[1] - (x[4] || 0) + x[3] : x[2]);
  // over the last `ms`, never across a pause (a gap in the samples)
  const windowSpeed = (ms) => {
    if (s.length < 2) return 0;
    const last = s[s.length - 1];
    let k = s.length - 2;
    while (k > 0 && last[0] - s[k][0] < ms && s[k][0] - s[k - 1][0] < 2500) k--;
    const dt = (last[0] - s[k][0]) / 1000;
    return dt > 0 ? Math.max(0, (work(last) - work(s[k])) / dt) : 0;
  };
  // no data coming: the last speed says nothing any more, nor how long it will take
  const flowing = job.state === "running" && !job.stalled_s;
  const now = flowing ? windowSpeed(2500) : 0;
  const smooth = windowSpeed(10000);
  // the average leaves the free bytes out too; the percentage and the time left keep them
  const free = byBytes ? p.bytes_free || 0 : 0;
  const avg = elapsed > 500 ? (Math.max(0, doneWork - free) / elapsed) * 1000 : 0;
  let peak = 0;
  // over about a second, however close together the samples are
  for (let i = 1, j = 0; i < s.length; i++) {
    while (j + 1 < i && s[i][0] - s[j + 1][0] >= 1000) j++;
    const dt = (s[i][0] - s[j][0]) / 1000;
    if (dt >= 0.5) peak = Math.max(peak, (work(s[i]) - work(s[j])) / dt);
  }
  const rate = smooth || avg;
  const remaining = Math.max(0, totalWork - doneWork);
  const eta = flowing && rate > 0 && !p.scanning ? (remaining / rate) * 1000 : null;
  return { pct, now, avg, peak, eta, elapsed, byBytes, verify, verified, totalWork, doneWork };
}

/**
 * What the job window and the drawer's card write about a job: worked out again when a new
 * sample comes, or the state changes, and at least every second while none comes (a stalled
 * copy), so the two always show the same bytes, speed and time left.
 */
function shownTexts(job) {
  const last = job.samples[job.samples.length - 1];
  const p = job.progress;
  const key = `${last ? last[0] : ""}/${job.state}/${!!job.cancelling}/${job.stalled_s || 0}/${!!p.scanning}/${p.phase || ""}`;
  const wall = performance.now();
  const was = job._texts;
  if (was && was.key === key && wall - was.at < 1000) return was;
  return (job._texts = { key, at: wall, st: stats(job), p: { ...p } });
}

function merge(update) {
  const old = jobs.get(update.id);
  if (old) {
    // a poll from an earlier point (since=0 after Retry, one that overlapped)
    // sends samples again: only the ones after what is here count
    const end = old.samples.length ? old.samples[old.samples.length - 1][0] : -1;
    update.samples = old.samples.concat((update.samples || []).filter((x) => x[0] > end));
  }
  update.samples = thin(update.samples || []);
  // what the window and the drawer show stays until the next sample
  if (old?._texts) update._texts = old._texts;
  update._polledAt = Date.now();
  jobs.set(update.id, update);
  return update;
}

/**
 * Keeps a job's samples under MAX_SAMPLES: every other one of the older part
 * goes, so the start of a long transfer grows coarser and the recent part,
 * which the speed shown is read from, stays as it is. The edges of a pause (a gap of more than
 * 2 s before or after a sample) always stay, and so do the first and the last sample: without
 * them the chart would lose the pause.
 */
function thin(s) {
  if (s.length <= MAX_SAMPLES) return s;
  const cut = s.length - KEEP_RECENT;
  // a gap beside it of more than 2 s and three times the other one (thinned history is evenly
  // spaced, and after a few halvings every gap there is over 2 s)
  const edge = (i) => {
    const a = i > 0 ? s[i][0] - s[i - 1][0] : 0;
    const b = i + 1 < s.length ? s[i + 1][0] - s[i][0] : 0;
    const [hi, lo] = [Math.max(a, b), Math.min(a, b)];
    return hi > 2000 && hi > 3 * lo;
  };
  const old = [];
  for (let i = 0; i < cut; i++) if (i % 2 === 0 || edge(i)) old.push(s[i]);
  return old.concat(s.slice(cut));
}

/**
 * Asks the NAS what changed. One request at a time: a call while one is in
 * flight gets a fresh one right after it (the caller may wait for a job it
 * just started, which the request in flight may not know of yet).
 */
function poll() {
  if (polling) return (pollAgain ||= polling.catch(() => {}).then(() => ((pollAgain = null), poll())));
  polling = pollNow().finally(() => (polling = null));
  return polling;
}

async function pollNow() {
  clearTimeout(pollTimer);
  try {
    const data = await api.jobs(since);
    pollErrors = 0;
    since = data.now || since;
    const ids = new Set();
    for (const j of data.jobs) {
      ids.add(j.id);
      const job = merge(j);
      const newest = job.samples[job.samples.length - 1];
      job._sampleAge = data.now && job.started && newest ? data.now - job.started - newest[0] : undefined;
      onUpdate(job);
    }
    // jobs the NAS forgot (dismissed elsewhere, daemon restarted)
    for (const [id, j] of jobs) if (j.source !== "local" && !ids.has(id)) jobs.delete(id);
    if (firstPoll && new URLSearchParams(location.search).get("xfer") === "last") {
      const last = [...jobs.values()].sort((a, b) => b.created - a.created)[0];
      if (last) setTimeout(() => openDialog(last.id));
    }
    firstPoll = false;
  } catch (e) {
    if (e.status === 401) {
      // the session is over: polling would only fail (and api.js already said so)
      unauth = true;
      notifyUnauth();
    } else {
      // the daemon may be restarting: keep the last state and retry, less and less often
      pollErrors++;
    }
  }
  renderAll();
  schedule();
}

/**
 * Tells the other windows of the file manager (the browser's other tabs,
 * the window of its own) that the transfers changed: they poll now.
 */
function nudgeTray() {
  try {
    localStorage.setItem("rynas.files.jobsChanged", String(Date.now()));
  } catch {}
}
addEventListener("storage", (e) => {
  if (e.key === "rynas.files.jobsChanged" && app) kick();
});

/**
 * With a running job's chart on screen, the ms until its next sample is ready on the NAS (and a
 * little more for it to be recorded): each poll then brings one new sample. Null without one.
 */
function untilNextSample() {
  let wait = null;
  for (const id of dialogs.keys()) {
    const j = jobs.get(id);
    if (!j || j.state !== "running" || j.source === "local") continue;
    const period = samplePeriod(j.samples);
    const age = (((j._sampleAge ?? 0) % period) + period) % period;
    const w = Math.min(1000, Math.max(30, period - age + 20));
    wait = wait === null ? w : Math.min(wait, w);
  }
  return wait;
}

/**
 * When to poll next. Each poll counts as activity of the session, so with nothing
 * running it goes once a minute, and not at all while the page is hidden.
 */
function schedule(ms) {
  clearTimeout(pollTimer);
  if (unauth) return;
  const busy = [...jobs.values()].some((j) => active(j) && j.source !== "local");
  const watching = !$("#xfer-drawer").hidden || dialogs.size > 0;
  if (document.hidden && !busy && ms === undefined) return;
  const sample = untilNextSample();
  let wait = ms ?? (busy ? (document.hidden ? 3000 : sample ?? 700) : watching ? 2000 : 60000);
  if (pollErrors) wait = Math.max(wait, Math.min(60000, 1000 * 2 ** pollErrors));
  pollTimer = setTimeout(poll, wait);
}

export function kick() {
  schedule(150);
}

function onUpdate(job) {
  if (finished(job) && !seenFinished.has(job.id)) {
    seenFinished.add(job.id);
    // what had finished before the page opened is history, not news
    if (!firstPoll) announce(job);
  }
  if (job.state === "conflict" && !seenConflict.has(job.id + ":" + job.conflict?.id)) {
    seenConflict.add(job.id + ":" + job.conflict?.id);
    openDialog(job.id);
  }
}

/** "Copy complete", or "… and verified" for a job with verification, no error and data that
 * was actually read back (a move inside one volume is a rename: nothing to verify). */
function doneLabel(job, op) {
  return t(job.verify && op.verified && !job.progress.errors && job.progress.verify_bytes > 0 ? op.verified : op.done);
}

function announce(job) {
  const op = OP[job.op] || OP.copy;
  app?.refreshAfter(job);
  if (allFailed(job)) {
    toast(`${title(job)}: ${firstError(job) || t(STATE.failed)}`, { kind: "error", action: t("files.transfers.details"), onAction: () => openDialog(job.id), timeout: 9000 });
  } else if (job.state === "done") {
    const errs = job.progress.errors;
    toast(`${doneLabel(job, op)}${errs ? " · " + count(errs, "files.transfers.count.errors", int) : ""}`, {
      kind: errs ? "error" : "ok",
      action: job.info.dest ? t("files.common.open") : t("files.transfers.details"),
      onAction: () => (job.info.dest ? app.openPath(job.info.dest) : openDialog(job.id)),
    });
  } else if (job.state === "failed" && job.msg === "need_password") {
    openDialog(job.id);
  } else if (job.state === "failed") {
    toast(`${title(job)}: ${jobMsg(job)}`, { kind: "error", action: t("files.transfers.details"), onAction: () => openDialog(job.id), timeout: 9000 });
  }
  // on another page of the shell: the shell's own toast says it
  if (!connected() && !document.hidden) {
    const failed = allFailed(job) || job.state === "failed";
    if (failed) emit("toast", { kind: "error", text: `${title(job)}: ${firstError(job) || jobMsg(job) || t(STATE.failed)}` });
    else if (job.state === "cancelled") emit("toast", { kind: "info", text: `${title(job)} · ${t(STATE.cancelled)}` });
    else emit("toast", { kind: job.progress.errors ? "error" : "ok", text: `${doneLabel(job, op)} · ${title(job)}` });
  }
  if (prefs.notify && document.hidden && "Notification" in window && Notification.permission === "granted") {
    new Notification("rynas", { body: `${title(job)} · ${t(STATE[shownState(job)])}`, icon: "/favicon.svg" });
  }
}

// ---------- local jobs (uploads) ----------

/** Told to the page around the component: it does not reload itself while files go up. */
function markUploading() {
  document.documentElement.toggleAttribute("data-uploading", local.size > 0);
}

let localSeq = 1;
export function registerLocal(job, controller) {
  job.id = "u" + localSeq++;
  job.source = "local";
  job.samples = job.samples || [];
  jobs.set(job.id, job);
  local.set(job.id, controller);
  markUploading();
  renderAll();
  if (prefs.openDialog) openDialog(job.id);
  return job;
}

export function updateLocal(job) {
  job._polledAt = Date.now();
  if (job.samples.length > MAX_SAMPLES) job.samples = thin(job.samples);
  if (finished(job) && !seenFinished.has(job.id)) {
    seenFinished.add(job.id);
    // nothing more to ask of it: its controller (and the files it holds) can go
    local.delete(job.id);
    markUploading();
    announce(job);
  }
  renderAll();
}

// ---------- actions ----------

export async function start(request) {
  try {
    const { id } = await api.newJob({ conflict: prefs.conflict, verify: false, limit: prefs.limit * 1024 * 1024, ...request });
    nudgeTray();
    since = Math.max(0, since - 1);
    await poll();
    if (prefs.openDialog && !inPlace(request)) openDialog(id);
    return id;
  } catch (e) {
    errorToast(e);
    return null;
  }
}

/** Sends `action` to a job; true when it was taken (a refusal with a reason shows as a toast). */
async function control(job, action, extra = {}) {
  if (job.source === "local") {
    local.get(job.id)?.[action]?.(extra);
    renderAll();
    return true;
  }
  let ok = true;
  try {
    // {ok: false}: the job could not take it (it ended, its worker is gone)
    ok = (await api.control(job.id, action, extra))?.ok !== false;
  } catch (e) {
    errorToast(e);
    ok = false;
  }
  nudgeTray();
  kick();
  return ok;
}

/**
 * Runs a job again (`extra`: the archive's password): the NAS gives it a
 * new id, and the dialog opens on that one.
 */
async function retryAndOpen(old, extra = {}) {
  let next;
  try {
    next = await api.control(old.id, "retry", extra);
  } catch (e) {
    return errorToast(e);
  }
  if (next?.id != null) became.set(old.id, next.id);
  nudgeTray();
  since = 0;
  await poll();
  if (next?.id != null && jobs.has(next.id)) openDialog(next.id);
}

/** The transfers waiting their turn, in their order. */
function queued() {
  const waiting = [...jobs.values()].filter((j) => j.state === "queued");
  return waiting.sort((a, b) => (a.place ?? 1e9) - (b.place ?? 1e9) || (a.created || 0) - (b.created || 0));
}

/** What a queued transfer waits for. */
function waitText(job) {
  const other = job.waits_for && jobs.get(job.waits_for);
  return other ? t("files.transfers.waits_for", { x: title(other) }) : t("files.transfers.waiting_another_transfer_finish");
}

/** Calls off every queued transfer, and `job` with them. */
async function cancelAll(job) {
  // the queue first: none of it starts in the place of the one that ends
  for (const j of queued()) if (j.id !== job?.id) await control(j, "cancel");
  if (job) control(job, "cancel", { all: true });
}

/** The errors of a job as a file: a text to read, or a table. */
function saveErrors(job, as) {
  const quote = (s) => `"${String(s).replace(/"/g, '""')}"`;
  const rows = (job.errors || []).map((e) => [e.path, errorText(e)]);
  // the mark tells spreadsheets it is UTF-8
  const text = as === "csv" ? "\ufeff" + rows.map((r) => r.map(quote).join(",") + "\r\n").join("") : rows.map(([p, e]) => `${p}\n    ${e}\n`).join("");
  const a = document.createElement("a");
  a.href = URL.createObjectURL(new Blob([text], { type: as === "csv" ? "text/csv" : "text/plain" }));
  a.download = `${title(job).replace(/[\\/:*?"<>|“”]/g, "").trim()}.${as}`;
  a.click();
  setTimeout(() => URL.revokeObjectURL(a.href), 10000);
}

function clearFinished() {
  for (const j of [...jobs.values()]) {
    if (!finished(j)) continue;
    if (j.source !== "local") api.control(j.id, "dismiss").catch(() => {});
    jobs.delete(j.id);
  }
  renderAll();
}

// ---------- the button and the drawer ----------

export function renderAll() {
  renderButton();
  if (!$("#xfer-drawer").hidden) renderDrawer();
  for (const [id, view] of [...dialogs]) {
    const job = jobs.get(id);
    if (job) view.update(job);
    // dismissed elsewhere, or forgotten by the NAS: nothing left to show
    else if (view.dlg.open) view.dlg.close();
  }
}

function renderButton() {
  const list = [...jobs.values()];
  const running = list.filter(active);
  const btn = $("#xfer-btn");
  btn.classList.toggle("active", running.length > 0);
  btn.classList.toggle("attention", running.some((j) => j.state === "conflict" || j.state === "paused"));
  const recentFail = list.some((j) => j.state === "failed" && !seenFail.has(j.id));
  btn.classList.toggle("failed", recentFail && !running.length);
  $("#xfer-count").textContent = running.length || (recentFail ? "!" : "");
  let total = 0;
  let done = 0;
  for (const j of running) {
    const st = stats(j);
    total += 1;
    done += st.pct;
  }
  const pct = total ? done / total : 0;
  $("#xfer-ring").style.strokeDashoffset = String(94.25 * (1 - pct));
  btn.title = running.length ? t("files.transfers.transfers_n_running_p", { n: running.length, p: pctText(pct, false) }) : t("files.common.transfers");
}

function toggleDrawer(show) {
  const d = $("#xfer-drawer");
  d.hidden = show === undefined ? !d.hidden : !show;
  if (!d.hidden) {
    for (const j of jobs.values()) if (j.state === "failed") seenFail.add(j.id);
    renderDrawer();
  }
  renderButton();
  schedule(100);
}

export function showDrawer() {
  toggleDrawer(true);
}

function renderDrawer() {
  const list = [...jobs.values()].sort((a, b) => (active(b) - active(a)) || (b.created || 0) - (a.created || 0));
  const el = $("#xfer-list");
  if (!list.length) {
    el.innerHTML = `<div class="drawer-empty">${svg("transfers")}<br>${t("files.transfers.no_transfers")}</div>`;
    return;
  }
  // a card with the keyboard focus keeps it across the rebuild
  const focused = [...el.children].indexOf(activeElement());
  el.innerHTML = "";
  for (const job of list) {
    // the numbers the job window shows at the same moment
    const { st, p } = shownTexts(job);
    const r = route(job);
    const op = OP[job.op] || OP.copy;
    const state = shownState(job);
    // seen here: no "!" on the button for it
    if (state === "failed") seenFail.add(job.id);
    const ended = [job.finished ? clock(job.finished) : "", duration(job.active_ms)].filter(Boolean).join(" · ");
    const meta = active(job)
      ? job.state === "running"
        ? `<span>${st.byBytes ? of(size(p.bytes_done), size(p.bytes_total)) : of(int(p.files_done), int(p.files_total))}</span><span>${job.cancelling ? t("files.transfers.canceling") : p.phase === "flush" && job.state === "running" ? t("files.transfers.writing_drive") : job.stalled_s ? t("files.transfers.no_data_for", { n: int(job.stalled_s) }) : [st.byBytes ? speed(st.now) : "", st.eta != null ? duration(st.eta) : ""].filter(Boolean).join(" · ")}</span>`
        : `<span>${t(STATE[job.state])}</span><span>${pctText(st.pct, finished(job))}%</span>`
      : `<span>${ended}</span><span>${job.progress.errors ? count(job.progress.errors, "files.transfers.count.errors", int) : esc(jobMsg(job))}</span>`;
    const card = h(`<div class="jcard" tabindex="0" role="button">
      <div class="jcard-top"><div class="op">${svg(op.icon)}</div>
        <div class="tt"><b>${esc(title(job))}</b><small>${esc(fromTo(r))}</small></div>
        <span class="chip ${state}">${t(STATE[state])}</span></div>
      <div class="pbar thin mini ${barClass(job)}" style="--p:${(st.pct * 100).toFixed(2)}%"><div class="fill"></div></div>
      <div class="jcard-meta">${meta}</div></div>`);
    card.onclick = () => openDialog(job.id);
    card.onkeydown = (e) => {
      if (e.key !== "Enter" && e.key !== " ") return;
      e.preventDefault();
      openDialog(job.id);
    };
    el.append(card);
  }
  if (focused >= 0) el.children[Math.min(focused, el.children.length - 1)]?.focus();
}

function barClass(job) {
  if (job.state === "paused" || job.state === "conflict" || job.state === "queued") return "paused";
  if (job.state === "done") return job.progress.errors ? "failed" : "done";
  if (job.state === "failed" || job.state === "cancelled") return "failed";
  if (job.progress.scanning) return "indeterminate";
  return "";
}

// ---------- the dialog ----------

export function openDialog(id) {
  const job = jobs.get(id);
  if (!job) return;
  if (dialogs.has(id)) {
    const view = dialogs.get(id);
    if (!view.dlg.open) view.dlg.showModal();
    return;
  }
  const view = new JobDialog(job);
  dialogs.set(id, view);
  view.dlg.addEventListener("close", () => {
    dialogs.delete(id);
    setTimeout(() => view.dlg.remove(), 50);
    view.destroy();
  });
  schedule(100);
}

function methodLabels() {
  return {
    clone: t("files.transfers.btrfs_reflink"), copy: t("files.transfers.data_copy"), flush: t("files.transfers.writing_disks"), rename: t("files.common.rename"), recycle: t("files.transfers.recycle_bin"), delete: t("files.transfers.deletion"),
    deflate: t("files.transfers.zip_deflate"), store: t("files.transfers.zip_no_compression"), zstd: "tar.zst (zstd)", "7z": "7-Zip", unrar: "unrar", tar: "GNU tar",
  };
}

/** Where a glide is at `now` (JobDialog.glide). A frame's time can be a little before the glide began. */
function glidePos(g, now) {
  return g.dur ? g.from + (g.to - g.from) * Math.min(1, Math.max(0, (now - g.at) / g.dur)) : g.to;
}

/** Sets `el`'s markup only when it changed: no rebuilt nodes (nor lost hover or focus) at every update. */
function setHTML(el, html) {
  if (el._html === html) return;
  el._html = html;
  el.innerHTML = html;
}

/** "Dark" from the system: with the app's own theme, the key of the colours the chart reads. */
const darkScheme = matchMedia("(prefers-color-scheme: dark)");
const themeKey = () => `${host.box?.dataset.theme || ""}/${darkScheme.matches}`;

/** A tick of the files-per-second scale: decimals only where the step has them. */
function tickCount(n) {
  return `${n.toLocaleString(LOCALE, { maximumFractionDigits: 2 })}/s`;
}

/** The file in flight: a new one, or its verify pass, gets its own bar. */
function fileKey(p) {
  return `${p.current}\n${p.phase}\n${p.method}\n${p.current_size ? 1 : 0}`;
}

function fileShare(p) {
  return p.current_size ? Math.min(1, p.current_done / p.current_size) : 0;
}

class JobDialog {
  constructor(job) {
    this.axis = "progress";
    try {
      this.axis = localStorage.getItem("rynas.files.axis") || "progress";
    } catch {}
    const op = OP[job.op] || OP.copy;
    const ttl = `xf-ttl-${job.id}`;
    this.dlg = h(`<dialog class="dlg xfer" tabindex="-1" aria-labelledby="${ttl}">
      <div class="xf-head"><div class="op">${svg(op.icon)}</div>
        <div class="tt"><h2><span class="ttl" id="${ttl}"></span><span class="chip"></span></h2></div>
        <button class="icon-btn b-min" title="${t("files.transfers.minimize_keeps_running")}" aria-label="${t("files.transfers.minimize_keeps_running")}">${svg("minimize")}</button>
      </div>
      <div class="xf-body">
        <dl class="xf-ends"><dt>${t("files.transfers.from")}</dt><dd class="from"></dd><dt>${t("files.transfers.to")}</dt><dd class="to"></dd></dl>
        <div class="xf-steps"></div>
        <div class="xf-pct">
          <div class="big"><span class="pct">0</span><small>%</small></div>
          <div class="eta"></div>
          <div class="side"><div class="bytes"></div><div class="files"></div></div>
        </div>
        <div class="pbar big main glide" role="progressbar" aria-valuemin="0" aria-valuemax="100" aria-labelledby="${ttl}"><div class="fill"></div><div class="verify"></div></div>
        <div class="xf-substate" role="status"><span class="sub-l"></span><span class="sub-r"></span></div>
        <div class="xf-chart"><canvas role="img" aria-label="${t("files.transfers.transfer_speed_chart")}"></canvas>
          <div class="legend"><span><i style="background:var(--accent)"></i>${t("files.transfers.legend_speed")}</span><span><i style="background:var(--muted)"></i>${t("files.transfers.legend_average")}</span><button type="button" class="axis-toggle"></button></div>
        </div>
        <div class="xf-stats"></div>
        <div class="xf-current"></div>
        <div class="xf-conflict" hidden></div>
        <details class="xf-errors" hidden><summary></summary><ul></ul>
          <div class="save"><span></span><button type="button" class="btn" data-as="txt">${t("files.transfers.save_text")}</button><button type="button" class="btn" data-as="csv">${t("files.transfers.save_csv")}</button></div></details>
        <details class="xf-files" hidden><summary></summary><div class="list" tabindex="0" aria-label="${t("files.transfers.files_list")}"><div class="room"></div></div></details>
        <details class="xf-queue" hidden><summary></summary><ul></ul><div class="save"><button type="button" class="btn b-allcancel">${t("files.transfers.cancel_queue")}</button></div></details>
        <div class="xf-summary" role="status" hidden></div>
      </div>
      <div class="xf-ask" hidden><b></b><div class="acts">
        <button class="btn" data-a="one">${t("files.transfers.cancel_this")}</button>
        <button class="btn" data-a="all">${t("files.transfers.cancel_all")}</button>
        <button class="btn primary" data-a="none">${t("files.transfers.keep_going")}</button></div></div>
      <div class="xf-opts">
        <label class="lim">${svg("zap")}<span>${t("files.transfers.limit")}</span> <select class="limit" aria-label="${t("files.common.speed_limit")}">${LIMITS.map((l) => `<option value="${l}">${l ? speed(l * 1024 * 1024) : t("files.transfers.none")}</option>`).join("")}</select></label>
        <label class="exist"><span>${t("files.transfers.if_exists")}</span> <select class="policy">${Object.entries(POLICIES).map(([k, v]) => `<option value="${k}">${t(v)}</option>`).join("")}</select></label>
        <label class="close-end"><input type="checkbox" class="b-endclose">${t("files.transfers.close_at_end")}</label></div>
      <div class="xf-foot">
        <button class="btn b-start" hidden>${t("files.transfers.start_now")}</button>
        <button class="btn b-pause"></button>
        <button class="btn b-cancel">${svg("stop")} ${t("files.common.cancel")}</button>
        <button class="btn b-retry" hidden>${svg("refresh")} ${t("files.common.retry")}</button>
        <button class="btn b-failed" hidden></button>
        <button class="btn b-open" hidden>${svg("external")} ${t("files.transfers.open_destination")}</button>
        <button class="btn primary b-close" hidden>${t("files.common.close")}</button>
      </div></dialog>`);
    mount(this.dlg);
    this.dlg.addEventListener("keydown", (e) => e.stopPropagation());
    this.canvas = $("canvas", this.dlg);
    this.chartBox = $(".xf-chart", this.dlg);
    this.tip = null;
    this.hoverX = null;
    $(".b-min", this.dlg).onclick = () => this.dlg.close();
    // "Close at the end": from the settings, changed for this transfer by its box; the window
    // closes itself only when it was open while the transfer ran and the transfer ended well
    this.closeAtEnd = !!prefs.closeAtEnd;
    this.sawRunning = false;
    $(".b-endclose", this.dlg).onchange = (e) => (this.closeAtEnd = e.target.checked);
    $(".b-close", this.dlg).onclick = () => this.dlg.close();
    const askBox = $(".xf-ask", this.dlg);
    $(".b-cancel", this.dlg).onclick = () => {
      const n = this.job.state === "queued" ? 0 : queued().filter((j) => j.id !== this.job.id).length;
      if (!n) return control(this.job, "cancel");
      // others wait behind it: only this one, or all of them?
      $("b", askBox).textContent = count(n, "files.transfers.cancel_with_queue", int);
      askBox.hidden = false;
      $("[data-a=none]", askBox).focus();
    };
    askBox.onclick = (e) => {
      const a = e.target.closest("button")?.dataset.a;
      if (!a) return;
      askBox.hidden = true;
      this.dlg.focus();
      if (a === "one") control(this.job, "cancel");
      if (a === "all") cancelAll(this.job);
    };
    $(".b-allcancel", this.dlg).onclick = () => cancelAll();
    this.queueOrder();
    this.fileList();
    $(".xf-errors .save", this.dlg).onclick = (e) => {
      const as = e.target.closest("button")?.dataset.as;
      if (as) saveErrors(this.job, as);
    };
    $(".b-failed", this.dlg).onclick = () => {
      this.dlg.close();
      retryAndOpen(this.job, { failed: true });
    };
    $(".policy", this.dlg).onchange = async (e) => {
      const sel = e.target;
      if (!(await control(this.job, "policy", { policy: sel.value }))) sel.value = this.job.policy;
    };
    $(".b-start", this.dlg).onclick = () => control(this.job, "start");
    // the jobs waiting for this one: started at once, or called off
    $(".xf-queue ul", this.dlg).onclick = (e) => {
      const b = e.target.closest("button[data-a]");
      const other = b && (jobs.get(+b.dataset.id) || jobs.get(b.dataset.id));
      if (other && b.dataset.a !== "grip") control(other, b.dataset.a);
    };
    $(".b-pause", this.dlg).onclick = () => control(this.job, this.job.state === "paused" ? "resume" : "pause");
    $(".b-retry", this.dlg).onclick = () => {
      // the same job again
      this.dlg.close();
      retryAndOpen(this.job);
    };
    $(".b-open", this.dlg).onclick = () => {
      this.dlg.close();
      app.openPath(this.job.info.dest);
    };
    $(".limit", this.dlg).onchange = async (e) => {
      const sel = e.target;
      // refused: back to the limit the job has
      if (!(await control(this.job, "limit", { bps: +sel.value * 1024 * 1024 }))) sel.value = String(Math.round((this.job.limit || 0) / 1024 / 1024));
    };
    $(".axis-toggle", this.dlg).onclick = () => {
      this.axis = this.axis === "progress" ? "time" : "progress";
      try {
        localStorage.setItem("rynas.files.axis", this.axis);
      } catch {}
      $(".axis-toggle", this.dlg).textContent = this.axis === "progress" ? t("files.transfers.axis_progress") : t("files.transfers.axis_time");
      this.draw();
    };
    // one drawing per frame, however fast the mouse moves
    this.frame = 0;
    // the moving line: at most ~30 drawings a second, only while something on it moves
    this.anim = 0;
    this.drawn = 0;
    this.still = matchMedia("(prefers-reduced-motion: reduce)");
    this.nextFrame = (now) => {
      this.anim = 0;
      if (now - this.drawn < 30) {
        this.anim = requestAnimationFrame(this.nextFrame);
        return;
      }
      this.drawn = now;
      this.draw();
    };
    // the bars: each poll's value is walked to, not jumped to (see glide)
    this.glides = new Map();
    this.barAnim = 0;
    this.barFrame = (now) => {
      this.barAnim = 0;
      let moving = false;
      for (const g of this.glides.values()) {
        g.apply(glidePos(g, now));
        moving ||= now < g.at + g.dur;
      }
      if (moving) this.barAnim = requestAnimationFrame(this.barFrame);
    };
    this.canvas.addEventListener("mousemove", (e) => {
      this.hoverX = e.offsetX;
      this.frame ||= requestAnimationFrame(() => {
        this.frame = 0;
        this.draw();
      });
    });
    this.canvas.addEventListener("mouseleave", () => {
      this.hoverX = null;
      this.draw();
    });
    this.resize = new ResizeObserver(() => this.draw());
    this.resize.observe(this.chartBox);
    this.tick = setInterval(() => this.job && active(this.job) && this.update(this.job, true), 1000);
    this.dlg.showModal();
    this.update(job);
    // no button should look pressed when the dialog opens; a question keeps it on its first answer
    if (!$(".xf-conflict", this.dlg).contains(activeElement())) this.dlg.focus();
  }

  destroy() {
    clearInterval(this.tick);
    cancelAnimationFrame(this.frame);
    cancelAnimationFrame(this.anim);
    cancelAnimationFrame(this.barAnim);
    this.resize.disconnect();
  }

  /**
   * How far along the samples the line has got. It follows the samples and nothing else: its
   * target is the second-newest point (the piece before it has both tangents, so a new sample
   * reshapes nothing on screen) and it walks from one sample to the next at the pace they were
   * taken, faster only when more than a sample and a half is waiting. No sample, no movement.
   */
  headTime(job, pts) {
    const last = pts[pts.length - 1].t;
    const still = this.still.matches;
    const target = active(job) && !still ? pts[Math.max(0, pts.length - 2)].t : last;
    const wall = performance.now();
    const period = samplePeriod(job.samples);
    const c = (this.head ||= { wall, shown: active(job) ? target - period : last, target });
    c.target = target;
    const rate = Math.max(1, (target - c.shown) / (1.5 * period));
    c.shown = still ? target : Math.min(target, c.shown + Math.min(250, wall - c.wall) * rate);
    c.wall = wall;
    return c.shown;
  }

  /** The top of the scale on screen: it glides to `top` as the dashboard's charts do. */
  shownTop(top) {
    const now = performance.now();
    const c = (this.yShow ||= { from: top, to: top, at: 0 });
    const at = () => {
      const f = Math.min(1, (now - c.at) / 600);
      return c.from + (c.to - c.from) * (1 - (1 - f) ** 3);
    };
    if (c.to !== top) {
      c.from = this.still.matches ? top : at();
      c.to = top;
      c.at = now;
    }
    this.yMoving = now - c.at < 600 && c.from !== c.to;
    return at();
  }

  /**
   * Moves a bar to `value` over a little more than the time since its previous value, so that it
   * keeps going at the pace of the transfer instead of jumping at each poll. Going back is at
   * once; `fresh` (a new file, or its verify pass) starts the bar from 0.
   */
  glide(key, value, apply, fresh = false) {
    const now = performance.now();
    let g = this.glides.get(key);
    if (!g || fresh) {
      g = { from: fresh ? 0 : value, to: value, at: now, dur: fresh && !this.still.matches ? 300 : 0, last: now };
      this.glides.set(key, g);
    } else if (value !== g.to) {
      const pos = glidePos(g, now);
      g.dur = value < pos || this.still.matches ? 0 : Math.min(1500, 1.3 * (now - g.last));
      Object.assign(g, { from: pos, to: value, at: now, last: now });
    }
    g.apply = apply;
    apply(glidePos(g, now));
    if (g.dur && !this.barAnim) this.barAnim = requestAnimationFrame(this.barFrame);
  }

  /** The job's bar and the current file's, with every poll (the numbers next to them wait). */
  glideBars(job, st) {
    const p = job.progress;
    const split = st.verify && st.byBytes;
    const main = $(".pbar.main", this.dlg);
    const ver = $(".verify", main);
    this.glide("copy", split ? p.bytes_done / st.totalWork : st.pct, (v) => {
      main.style.setProperty("--p", (Math.min(1, v) * 100).toFixed(2) + "%");
      ver.style.left = split ? (v * 100).toFixed(2) + "%" : "0";
    });
    this.glide("verify", split ? st.verified / st.totalWork : 0, (v) => (ver.style.width = (v * 100).toFixed(2) + "%"));

    // the item in flight: built once per file (and once for its verify pass), as soon as it starts
    const cur = $(".xf-current", this.dlg);
    if (!p.current || !active(job)) {
      cur.hidden = true;
      this.fileKey = null;
      return;
    }
    cur.hidden = false;
    const fresh = this.fileKey !== fileKey(p);
    if (fresh) {
      this.fileKey = fileKey(p);
      const name = baseName(p.current) || p.current;
      cur.innerHTML = `<div class="row1">${svg(p.phase === "verify" ? "shield" : "file")}<span class="nm">${esc(name)}</span><span class="meth">${esc(p.phase === "verify" ? t("files.transfers.method_verify") : methodLabels()[p.method] || "")}</span></div>
        <div class="path">${esc(p.current)}</div>
        ${p.current_size ? `<div class="pbar thin glide ${barClass(job)}"><div class="fill"></div></div><div class="row3"><span class="done">${of(size(p.current_done), size(p.current_size))}</span><span class="share">${pctText(fileShare(p), false)}%</span></div>` : ""}`;
    }
    const bar = $(".pbar", cur);
    // one file's share only grows: a value a hair below the last one is a counter read early;
    // a real drop (an upload sending the file again from its start) starts the bar again
    const was = this.glides.get("file")?.to ?? 0;
    const restart = !fresh && fileShare(p) < was - 0.02;
    const share = fresh || restart ? fileShare(p) : Math.max(fileShare(p), was);
    if (bar) this.glide("file", share, (v) => bar.style.setProperty("--p", (v * 100).toFixed(2) + "%"), fresh || restart);
  }

  update(job, tickOnly = false) {
    this.job = job;
    if (!finished(job)) this.sawRunning = true;
    else if (this.sawRunning && this.closeAtEnd && this.dlg.open && job.state === "done" && !job.progress.errors) {
      // errors, a cancel or a failure keep the window open
      this.dlg.close();
      return;
    }
    // the bars and the chart take every poll
    const live = stats(job);
    this.st = live;
    this.glideBars(job, live);
    // the numbers are the ones the drawer shows at the same moment
    const texts = shownTexts(job);
    if (texts === this.texts) {
      this.draw();
      return;
    }
    this.texts = texts;
    const { st, p } = texts;
    const d = this.dlg;
    const op = OP[job.op] || OP.copy;
    const r = route(job);
    const state = shownState(job);
    $(".ttl", d).textContent = finished(job) ? (state === "done" ? doneLabel(job, op) : title(job)) : state === "queued" ? title(job) : t(op.running);
    $(".ttl", d).title = title(job);
    const chip = $(".chip", d);
    chip.className = "chip " + state;
    chip.textContent = t(STATE[state]);
    $(".from", d).textContent = r.from;
    $(".from", d).title = job.info.sources.join("\n");
    $(".to", d).textContent = $(".to", d).title = r.to || "";

    // phases
    const phases = PHASES[job.op] || PHASES.copy;
    const visiblePhases = phases.filter(([k]) => (k !== "verify" || st.verify) && (k !== "flush" || p.removable));
    let now = p.scanning ? "scan" : p.phase || "scan";
    // each file's verify pass, while there is data left to copy, is still the copy step: the
    // steps would flip at every file
    if (now === "verify" && p.bytes_done < p.bytes_total) now = job.op === "move" ? "move" : "copy";
    if (job.state === "done") now = "end";
    if (job.state === "queued") now = "";
    let nowIndex = visiblePhases.findIndex(([k]) => k === now);
    // a phase this kind of job does not list (an extraction before its first progress): the first step
    if (nowIndex < 0 && now) nowIndex = 0;
    const broken = job.state === "failed" || job.state === "cancelled";
    setHTML($(".xf-steps", d), visiblePhases
      .map(([k, label], i) => {
        const cls = i < nowIndex || job.state === "done" ? "past" : i === nowIndex ? (broken ? "stop" : "now") : "";
        const mark = cls === "past" ? "✓" : cls === "stop" ? "✕" : i + 1;
        return (i ? `<span class="line ${i <= nowIndex ? "past" : ""}"></span>` : "") + `<span class="st ${cls}"><i>${mark}</i>${t(label)}</span>`;
      })
      .join(""));

    // the big numbers
    const pctShown = pctText(st.pct, finished(job));
    $(".pct", d).textContent = pctShown;
    if (st.byBytes) {
      setHTML($(".bytes", d), `${size(p.bytes_done)} <span>${t("files.transfers.of_total", { total: size(p.bytes_total) })}</span>`);
    } else {
      setHTML($(".bytes", d), `${int(p.files_done)} <span>${t("files.transfers.of_total", { total: int(p.files_total) })}</span>`);
    }
    $(".files", d).textContent = p.scanning
      ? t("files.transfers.scanning_f_files_b_found", { f: int(p.files_total), b: size(p.bytes_total) })
      : st.byBytes
        ? t("files.transfers.b_files", { a: int(p.files_done), b: int(p.files_total) }) + (p.dirs ? " · " + count(p.dirs, "files.common.count.folders", int) : "")
        : count(p.files_total, "files.common.count.items", int);
    const bar = $(".pbar.main", d);
    bar.className = "pbar big main glide " + barClass(job);
    // what a screen reader announces: the number on screen; none while counting
    if (p.scanning) bar.removeAttribute("aria-valuenow");
    else bar.setAttribute("aria-valuenow", String(Math.min(100, Math.floor(st.pct * 100))));

    const held = job.limit > 0 && st.byBytes && st.now >= job.limit * 0.85;
    const subL = job.cancelling ? t("files.transfers.canceling") : job.state === "queued" ? waitText(job) : job.state === "paused" ? t("files.transfers.paused") : job.state === "conflict" ? t("files.transfers.waiting_choice") : p.phase === "flush" && job.state === "running" ? t("files.transfers.writing_drive") : job.stalled_s ? t("files.transfers.no_data_for", { n: int(job.stalled_s) }) : p.scanning ? t("files.transfers.counting_files_folders") : held ? t("files.transfers.held_by_limit") : "";
    $(".sub-l", d).textContent = subL;
    const notes = [];
    // what no verification will read (skipped, renamed) is left out of both numbers
    if (st.verify && st.byBytes) notes.push(t("files.transfers.b_verified", { a: size(p.verify_bytes), b: size(Math.max(0, p.bytes_total - (p.verify_skip || 0))) }));
    if (p.instant) notes.push(t("files.transfers.n_without_copying_data_reflink", { n: int(p.instant) }));
    if (p.skipped) notes.push(t("files.transfers.n_skipped", { n: int(p.skipped) }));
    if (p.adapted) notes.push(count(p.adapted, "files.transfers.count.adapted", int));
    $(".sub-r", d).textContent = notes.join(" · ");

    // stats
    const running = job.state === "running";
    $(".eta", d).textContent = st.eta != null ? `~ ${t("files.transfers.time_left", { d: duration(st.eta) })} · ${t("files.transfers.ends_at", { time: clock(Date.now() + st.eta) })}` : "";
    const cells = [
      [t("files.transfers.speed"), !running ? "—" : st.byBytes ? speed(st.now) : t("files.transfers.n_s", { n: perSecond(st.now) }), true],
      [t("files.transfers.average"), st.byBytes ? speed(st.avg) : "—"],
      [t("files.transfers.peak"), st.byBytes ? speed(st.peak) : "—"],
      [t("files.transfers.elapsed"), duration(st.elapsed)],
    ];
    setHTML($(".xf-stats", d), cells.map(([k, v, hl]) => `<div class="stat ${hl ? "hl" : ""}"><div class="k">${esc(k)}</div><div class="v">${esc(v)}</div></div>`).join(""));

    // the item in flight is built by glideBars, with every poll; its numbers change here
    const cur = $(".xf-current", d);
    const fileBar = $(".pbar", cur);
    if (!cur.hidden && fileBar) {
      fileBar.className = "pbar thin glide " + barClass(job);
      $(".done", cur).textContent = of(size(p.current_done), size(p.current_size));
      $(".share", cur).textContent = `${pctText(fileShare(p), false)}%`;
    }

    // where the keyboard focus is, read before buttons and boxes are hidden: the browser drops
    // the focus of an element the moment it hides it
    const focused = activeElement();
    if (!tickOnly) {
      this.renderConflict(job);
      this.renderErrors(job);
      this.renderFiles(job);
      this.renderQueue();
    }

    // the end
    const sum = $(".xf-summary", d);
    if (finished(job)) {
      sum.hidden = false;
      const ok = job.state === "done" && !p.errors;
      sum.className = "xf-summary " + (ok ? "ok" : job.state === "done" ? "failed" : job.state);
      const parts = [t("files.transfers.in_d", { d: duration(job.active_ms) })];
      if (st.byBytes && st.avg) parts.push(t("files.transfers.average_s", { s: speed(st.avg) }));
      parts.push(count(p.files_done, "files.common.count.items", int));
      if (p.skipped) parts.push(t("files.transfers.n_skipped", { n: int(p.skipped) }));
      if (p.errors) parts.push(count(p.errors, "files.transfers.count.errors", int));
      if (job.msg === "need_password") {
        sum.className = "xf-summary failed";
        if (!$(".pw", sum)) {
          sum._html = null;
          sum.innerHTML = `${svg("shield")}<div style="flex:1"><b>${t("files.transfers.archive_password_protected")}</b>
            <form class="pw" style="display:flex;gap:8px;margin-top:8px"><input type="password" class="input" style="flex:1" placeholder="${t("files.common.password")}" aria-label="${t("files.common.password")}" autocomplete="off"><button class="btn primary">${t("files.transfers.extract")}</button></form></div>`;
          const form = $(".pw", sum);
          form.onsubmit = (e) => {
            e.preventDefault();
            const password = $("input", form).value;
            if (!password) return;
            this.dlg.close();
            retryAndOpen(job, { password });
          };
          setTimeout(() => $("input", form)?.focus());
        }
      } else {
        const why = jobMsg(job);
        const head = allFailed(job) ? `${t(STATE.failed)}: ${firstError(job)}` : job.state === "done" ? doneLabel(job, op) : why ? `${t(STATE[job.state])}: ${why}` : t(STATE[job.state]);
        if (job.cleaning) parts.push(t("files.transfers.cleaning_up"));
        setHTML(sum, `${svg(ok ? "check" : "alert")}<div><b>${esc(head)}</b>${esc(parts.join(" · "))}</div>`);
      }
    } else sum.hidden = true;

    // buttons
    const pause = $(".b-pause", d);
    const cancel = $(".b-cancel", d);
    // with a question waiting, the answer is what goes on: no pause there
    pause.hidden = finished(job) || job.state === "queued" || job.state === "conflict" || (inPlace(job) && job.source !== "local");
    setHTML(pause, job.state === "paused" ? `${svg("play")} ${t("files.transfers.resume")}` : `${svg("pause")} ${t("files.transfers.pause")}`);
    cancel.hidden = finished(job);
    // being cancelled: nothing more to ask of it
    pause.disabled = cancel.disabled = !!job.cancelling;
    $(".b-start", d).hidden = job.state !== "queued" || job.source === "local";
    $(".b-close", d).hidden = !finished(job);
    $(".b-endclose", d).checked = this.closeAtEnd;
    $(".b-open", d).hidden = !finished(job) || !job.info.dest;
    if (finished(job)) $(".xf-ask", d).hidden = true;
    const failed = $(".b-failed", d);
    failed.hidden = !finished(job) || !job.failed;
    if (job.failed) setHTML(failed, `${svg("refresh")} ${esc(count(job.failed, "files.transfers.retry_failed", int))}`);
    // stopped as a whole (a server or a disk gone, a restart of the NAS): the same job again;
    // with a password missing its own form does it
    $(".b-retry", d).hidden = job.source === "local" || job.msg === "need_password" || !(job.interrupted || job.state === "failed");
    // its temporary files are still being removed: Retry once that is over
    $(".b-retry", d).disabled = !!job.cleaning;
    $(".b-retry", d).title = job.cleaning ? t("files.transfers.cleaning_up") : "";
    // the focus was on something that went away (Pause, Cancel, a conflict answered): to Close
    // once the job is over, else to the dialog itself; not when the focus has moved on since (to
    // a conflict's first answer)
    const nowFocus = activeElement();
    const moved = nowFocus && nowFocus !== focused && d.contains(nowFocus);
    if (!moved && focused && focused !== d && d.contains(focused) && (!focused.getClientRects().length || focused.disabled)) {
      const close = $(".b-close", d);
      (close.hidden ? d : close).focus();
    }
    // no speed limit for uploads from this computer: the browser sends as fast as it can
    // a finished job has no speed limit: the place goes to its buttons (a phone is narrow)
    $(".xf-opts", d).hidden = finished(job);
    $(".xf-opts .lim", d).hidden = inPlace(job) || job.source === "local";
    const exist = $(".policy", d);
    exist.parentElement.hidden = job.source === "local" || (job.op !== "copy" && job.op !== "move");
    if (activeElement() !== exist) exist.value = job.policy || "ask";
    const sel = $(".limit", d);
    const mb = Math.round((job.limit || 0) / 1024 / 1024);
    if (activeElement() !== sel) {
      if (![...sel.options].some((o) => +o.value === mb)) sel.append(h(`<option value="${mb}">${speed(mb * 1024 * 1024)}</option>`));
      sel.value = String(mb);
    }
    $(".axis-toggle", d).textContent = this.axis === "progress" ? t("files.transfers.axis_progress") : t("files.transfers.axis_time");
    this.chartBox.hidden = inPlace(job) && !st.byBytes && job.samples.length < 3;
    this.draw();
  }

  renderConflict(job) {
    const box = $(".xf-conflict", this.dlg);
    const c = job.conflict;
    if (!c || finished(job)) {
      box.hidden = true;
      this.conflictId = null;
      return;
    }
    if (this.conflictId === c.id) return;
    this.conflictId = c.id;
    box.hidden = false;
    const newer = c.source.mtime > c.target.mtime ? "source" : c.source.mtime < c.target.mtime ? "target" : "";
    const side = (s, label, which) => `<div><div class="h"><span>${esc(label)}</span>${newer === which ? `<span class="newer">${t("files.transfers.newer")}</span>` : ""}</div>
      <div>${s.dir ? t("files.common.folder") : size(s.size)} ${!s.dir && s.size !== (which === "source" ? c.target.size : c.source.size) ? `<span class="bigger">${(which === "source" ? c.source.size > c.target.size : c.target.size > c.source.size) ? "▲" : "▼"}</span>` : ""}</div>
      <div style="color:var(--muted)">${esc(dateTime(s.mtime))}</div></div>`;
    box.innerHTML = `<h3>${svg("alert")} ${t("files.common.item_name_already_exists")}</h3>
      <div class="cname">${esc(c.path)}</div>
      <div class="cmp">${side(c.source, t("files.transfers.incoming"), "source")}${side(c.target, t("files.transfers.in_destination"), "target")}</div>
      <div class="acts">
        <button class="btn primary" data-a="overwrite">${t("files.common.overwrite")}</button>
        <button class="btn" data-a="skip">${t("files.common.skip")}</button>
        <button class="btn" data-a="rename" title="${esc(c.rename_to)}">${t("files.common.keep_both")}</button>
        <button class="btn" data-a="newer">${t("files.common.overwrite_newer")}</button>
        <label class="check" style="margin-left:auto"><input type="checkbox" class="all"> ${t("files.transfers.apply_all")}</label>
      </div>
      <div class="hint" style="margin-top:6px">${t("files.transfers.keep_both_saves_new_one", { n: `<b>${esc(c.rename_to)}</b>` })}</div>`;
    box.querySelectorAll("[data-a]").forEach((b) => (b.onclick = async () => {
      // hidden at once; back if the answer did not get through
      box.hidden = true;
      this.dlg.focus();
      const ok = await control(job, "answer", { policy: b.dataset.a, all: $(".all", box).checked, conflict: c.id });
      if (!ok && this.conflictId === c.id) {
        this.conflictId = null;
        this.renderConflict(this.job);
      }
    }));
    // a question to answer: the keyboard goes to its first answer
    $("[data-a]", box).focus();
  }

  renderErrors(job) {
    const box = $(".xf-errors", this.dlg);
    const errs = job.errors || [];
    box.hidden = !errs.length;
    if (!errs.length) return;
    // rebuilt only when there are more: an open list keeps its scroll and selection
    const key = `${errs.length}/${job.progress.errors}`;
    if (this.errorsKey === key) return;
    this.errorsKey = key;
    const all = job.progress.errors || errs.length;
    $("summary", box).textContent = count(all, "files.transfers.count.errors", int);
    // the NAS keeps the first ones only
    $(".save span", box).textContent = all > errs.length ? t("files.transfers.first_of", { n: int(errs.length), total: int(all) }) : "";
    $("ul", box).innerHTML = errs.map((e) => `<li><span title="${esc(e.path)}">${esc(e.path)}</span><span title="${esc(e.msg || "")}">${esc(errorText(e))}</span></li>`).join("");
  }

  /** The list of the files: its rows are asked for only while it is open, and only the ones in view are drawn. */
  fileList() {
    const list = $(".xf-files .list", this.dlg);
    this.fl = { rows: [], named: new Map(), rev: 0, more: 0, total: 0, asked: 0, busy: false, last: false, running: -1, follow: true };
    $(".xf-files", this.dlg).addEventListener("toggle", () => this.renderFiles(this.job));
    list.addEventListener("scroll", () => this.drawFiles());
    // looking around stops it from following the file being copied, until that is in view again
    for (const ev of ["wheel", "pointerdown", "touchmove", "keydown"]) list.addEventListener(ev, () => (this.fl.follow = false), { passive: true });
    list.onclick = async (e) => {
      const b = e.target.closest("button[data-i]");
      const row = b && this.fl.rows[+b.dataset.i];
      if (!row) return;
      const out = row[2] === "waiting";
      if (await control(this.job, "skip", { file: +b.dataset.i, out })) row[2] = out ? "out" : "waiting";
      this.drawFiles();
    };
  }

  async renderFiles(job) {
    const box = $(".xf-files", this.dlg);
    const fl = this.fl;
    box.hidden = !job.listed || job.listed < 2;
    if (box.hidden) return;
    $("summary", box).textContent = count(Math.max(job.listed, job.progress.files_total || 0), "files.common.count.files", int);
    if (!box.open) return;
    const over = finished(job);
    // once more after the end, then there is nothing new to ask
    if (!fl.busy && !fl.last && (Date.now() - fl.asked > 600 || fl.rows.length < fl.total)) {
      fl.busy = true;
      fl.asked = Date.now();
      try {
        const v = await api.jobFiles(job.id, fl.rows.length, fl.rev);
        for (const [i, state] of v.set) fl.rows[i][2] = state;
        fl.rows.push(...v.rows);
        // the names files got, also those of rows still to come
        for (const [i, to] of v.named || []) fl.named.set(i, to);
        // rows still to come were not in this answer: their changes come with them
        fl.rev = v.rev;
        fl.more = v.more;
        fl.total = v.total;
        fl.running = fl.rows.findIndex((r) => r[2] === "running");
        fl.last = over && fl.rows.length >= fl.total;
      } catch {
        // the job is gone, or the NAS away: the next update asks again
      }
      fl.busy = false;
      if (!this.dlg.isConnected) return;
      if (fl.rows.length < fl.total) setTimeout(() => this.renderFiles(this.job));
    }
    this.drawFiles();
  }

  drawFiles() {
    const ROW = 24;
    const { fl, job } = this;
    const list = $(".xf-files .list", this.dlg);
    const room = $(".room", list);
    const n = fl.rows.length + (fl.more ? 1 : 0);
    room.style.height = n * ROW + "px";
    list.style.height = Math.min(n, 8) * ROW + "px";
    const at = fl.running * ROW;
    if (fl.running >= 0) {
      if (fl.follow) list.scrollTop = Math.max(0, at - ROW);
      else if (at >= list.scrollTop && at + ROW <= list.scrollTop + list.clientHeight) fl.follow = true;
    }
    const over = finished(job);
    // the folder picked is named above already
    const base = job.info.sources.length === 1 ? baseName(job.info.sources[0]) + "/" : "";
    const first = Math.max(0, Math.floor(list.scrollTop / ROW) - 4);
    const end = Math.min(n, first + 18);
    const word = { out: t("files.transfers.to_skip"), skipped: t("files.transfers.was_skipped"), exists: t("files.transfers.was_there"), failed: t("files.transfers.was_failed") };
    const mark = { done: svg("check"), failed: svg("alert"), running: "●", waiting: "○" };
    let html = "";
    for (let i = first; i < end; i++) {
      const row = fl.rows[i];
      const style = `style="top:${i * ROW}px"`;
      if (!row) {
        html += `<div class="f more" ${style}>${esc(t("files.transfers.more_files", { n: int(fl.more) }))}</div>`;
        continue;
      }
      const [path, bytes, state] = row;
      const to = fl.named.get(i);
      const name = base && path.startsWith(base) ? path.slice(base.length) : path;
      const cut = name.lastIndexOf("/") + 1;
      const undone = over && ["waiting", "out", "running"].includes(state);
      const note = undone ? t("files.transfers.not_done") : word[state] || (state === "running" ? `${pctText(fileShare(job.progress), false)}%` : size(bytes));
      const tip = t(state === "out" ? "files.transfers.put_back" : "files.transfers.skip_file");
      const act = !over && (state === "waiting" || state === "out") ? `<button type="button" class="icon-btn" data-i="${i}" title="${esc(tip)}" aria-label="${esc(tip)}">${svg(state === "out" ? "refresh" : "close")}</button>` : "";
      html += `<div class="f ${undone ? "undone" : state}" ${style} title="${esc(to ? `${path} → ${to}` : path)}"><i>${(!undone && mark[state]) || "–"}</i><span class="p"><span>${esc(name.slice(0, cut))}</span><b>${esc(name.slice(cut) + (to ? ` → ${to}` : ""))}</b></span><span class="n">${esc(note)}</span>${act}</div>`;
    }
    const focused = activeElement()?.dataset?.i;
    const mine = focused !== undefined && room.contains(activeElement());
    setHTML(room, html);
    if (mine && !room.contains(activeElement())) ($(`button[data-i="${focused}"]`, room) || list).focus({ preventScroll: true });
  }

  /** The transfers waiting their turn, folded away until asked for. */
  renderQueue() {
    const box = $(".xf-queue", this.dlg);
    if (this.dragging) return;
    const waiting = queued();
    box.hidden = !waiting.some((j) => j.id !== this.job.id);
    if (box.hidden) return;
    $("summary", box).textContent = count(waiting.length, "files.transfers.count.queued", int);
    const [startNow, cancel, order] = ["files.transfers.start_now", "files.common.cancel", "files.transfers.drag_order"].map((k) => esc(t(k)));
    const sortable = waiting.filter((j) => j.source !== "local").length > 1;
    const focused = activeElement();
    const back = focused?.dataset?.id && box.contains(focused) ? `button[data-a="${focused.dataset.a}"][data-id="${focused.dataset.id}"]` : "";
    setHTML($("ul", box), waiting.map((j) => {
      const r = route(j);
      const op = OP[j.op] || OP.copy;
      const remote = j.source !== "local";
      const start = remote ? `<button type="button" class="icon-btn" data-a="start" data-id="${j.id}" title="${startNow}" aria-label="${startNow}">${svg("play")}</button>` : "";
      const grip = remote && sortable ? `<button type="button" class="grip" data-a="grip" data-id="${j.id}" title="${order}" aria-label="${order}">⠿</button>` : "";
      return `<li class="${j.id === this.job.id ? "me" : ""}" data-id="${remote ? j.id : ""}">${grip}${svg(op.icon)}<div class="tt" title="${esc(waitText(j))}"><b>${esc(title(j))}</b><small>${esc(fromTo(r))}</small></div>${start}<button type="button" class="icon-btn" data-a="cancel" data-id="${j.id}" title="${cancel}" aria-label="${cancel}">${svg("stop")}</button></li>`;
    }).join(""));
    if (back && !box.contains(activeElement())) $(back, box)?.focus();
  }

  /** The order of the queue: a row dragged by its handle, or moved with the arrows. */
  queueOrder() {
    const ul = $(".xf-queue ul", this.dlg);
    const rows = () => [...ul.children].filter((li) => li.dataset.id);
    const put = async (id, slot) => {
      const ids = rows().map((li) => +li.dataset.id);
      const from = ids.indexOf(id);
      if (slot === from || slot === from + 1 || slot < 0 || slot > ids.length) return;
      await control(jobs.get(id), "move", { before: ids[slot] });
      await poll();
    };
    ul.addEventListener("keydown", (e) => {
      const id = e.target.dataset?.a === "grip" && +e.target.dataset.id;
      const step = { ArrowUp: -1, ArrowDown: 2 }[e.key];
      if (!id || !step) return;
      e.preventDefault();
      put(id, rows().findIndex((li) => +li.dataset.id === id) + step);
    });
    ul.addEventListener("pointerdown", (e) => {
      const grip = e.target.closest(".grip");
      if (!grip || e.button) return;
      e.preventDefault();
      const id = +grip.dataset.id;
      let slot = null;
      this.dragging = true;
      grip.setPointerCapture(e.pointerId);
      grip.closest("li").classList.add("drag");
      const clear = () => rows().forEach((li) => li.classList.remove("before", "after"));
      grip.onpointermove = (m) => {
        const all = rows();
        slot = all.filter((li) => {
          const b = li.getBoundingClientRect();
          return m.clientY > b.top + b.height / 2;
        }).length;
        clear();
        if (slot < all.length) all[slot].classList.add("before");
        else all[all.length - 1].classList.add("after");
      };
      const drop = (ok) => {
        grip.onpointermove = grip.onpointerup = grip.onpointercancel = null;
        clear();
        grip.closest("li").classList.remove("drag");
        this.dragging = false;
        if (ok && slot !== null) put(id, slot);
      };
      grip.onpointerup = () => drop(true);
      grip.onpointercancel = () => drop(false);
    });
  }

  /** The speed chart: throughput against progress (or time), with the average. */
  draw() {
    const job = this.job;
    if (!job || this.chartBox.hidden) return;
    const c = this.canvas;
    const dpr = devicePixelRatio || 1;
    const W = this.chartBox.clientWidth;
    const H = this.chartBox.clientHeight;
    if (!W || !H) return;
    if (c.width !== Math.round(W * dpr) || c.height !== Math.round(H * dpr)) {
      c.width = Math.round(W * dpr);
      c.height = Math.round(H * dpr);
    }
    const g = c.getContext("2d");
    g.setTransform(dpr, 0, 0, dpr, 0, 0);
    g.clearRect(0, 0, W, H);
    // the theme's colours, read once per theme (a full style lookup each frame is not free)
    const theme = themeKey();
    if (!this.colors || this.colorsTheme !== theme) {
      this.colors = new Map();
      this.colorsTheme = theme;
    }
    const col = (v) => {
      let c = this.colors.get(v);
      if (c === undefined) {
        c = getComputedStyle(host.box).getPropertyValue(v).trim();
        this.colors.set(v, c);
      }
      return c;
    };
    const st = this.st || stats(job);
    // the speed from the data moved; the place on the progress axis from all that is done
    const work = (x) => (st.byBytes ? x[1] - (x[4] || 0) + x[3] : x[2]);
    const done = (x) => (st.byBytes ? x[1] + x[3] : x[2]);
    const freeOf = st.byBytes ? (x) => x[4] || 0 : () => 0;
    const s = job.samples;
    const pad = { l: 8, r: 64, t: 22, b: 10 };
    const w = W - pad.l - pad.r;
    const hh = H - pad.t - pad.b;
    const progressAxis = this.axis === "progress";
    const tEnd = s.length ? s[s.length - 1][0] : 0;

    // the speed at each sample: the work done over the ~2 s before it, from the cumulative
    // counters, so bursts average out instead of drawing spikes; the window widens when a pixel
    // covers more than half a second, in steps, so the curve stays put between one and the next
    const spanMs = progressAxis ? Math.max(tEnd, 1) : Math.max(30000, st.elapsed, tEnd);
    const rawWin = (spanMs / Math.max(w, 1)) * 4;
    const win = rawWin <= 2000 ? 2000 : 2000 * Math.SQRT2 ** Math.ceil(Math.log2(rawWin / 2000) * 2);
    // read once per sample, not once per frame
    const curveKey = `${s.length}/${tEnd}/${win}/${st.byBytes}`;
    if (this.curveKey !== curveKey) {
      this.curveKey = curveKey;
      this.curve = speedCurve(s, work, win, done, freeOf);
    }
    const pts = this.curve;
    const headT = pts.length ? this.headTime(job, pts) : 0;
    const xmax = progressAxis ? Math.max(1, st.totalWork) : active(job) ? Math.max(30000, headT) : spanMs;
    const xOf = (p) => pad.l + ((progressAxis ? Math.min(xmax, p.w) : p.t) / xmax) * w;
    // one point per ~2 px: on the progress axis a slow stretch packs many points together (the
    // time axis has evenly spaced points, and its scale moves: merging there would shimmer)
    const plot = [];
    for (const p of pts) {
      const x = xOf(p);
      const last = plot[plot.length - 1];
      if (progressAxis && last && x - last.x < 2) {
        last.n++;
        last.v += (p.v - last.v) / last.n;
        last.verifying ||= p.verifying;
        last.free ||= p.free;
        last.p = p;
      } else plot.push({ x, v: p.v, verifying: p.verifying, free: p.free, n: 1, p });
    }
    // a job that starts by skipping: the line starts where the data starts to move
    let lead = 0;
    while (lead < plot.length - 2 && plot[lead + 1].free) lead++;
    if (lead) plot.splice(0, lead);

    // the scale: a round top over the smoothed peak and the average, with hysteresis (it grows
    // at once, shrinks only once everything fits in half of it), so it does not breathe
    const peakV = plot.reduce((a, p) => Math.max(a, p.v), 0);
    const want = Math.max(peakV * 1.1, st.avg * 1.3, 1);
    if (!this.yTop || want > this.yTop.top || want < this.yTop.top * 0.5 || this.yAxis !== this.axis || this.yBytes !== st.byBytes) {
      this.yTop = roundTop(want, st.byBytes);
      this.yAxis = this.axis;
      this.yBytes = st.byBytes;
    }
    const ymax = this.shownTop(this.yTop.top);
    const tick = this.yTop.step;
    const yOf = (v) => pad.t + hh - (Math.min(Math.max(v, 0), ymax) / ymax) * hh;

    if (plot.length < 2) {
      g.fillStyle = col("--faint");
      g.font = "12px " + col("--font");
      g.textAlign = "center";
      g.fillText(!active(job) ? t("files.transfers.chart_no_data") : job.stalled_s ? t("files.transfers.chart_no_data_for", { n: int(job.stalled_s) }) : t("files.transfers.waiting_first_data"), W / 2, H / 2 + 6);
      g.textAlign = "start";
      return;
    }
    // grid and round tick labels
    const gridColor = col("--chart-grid") || col("--border");
    g.font = "10.5px " + col("--font");
    g.textBaseline = "middle";
    for (let k = 0; k * tick <= ymax * (1 + 1e-9); k++) {
      const y = yOf(k * tick);
      g.strokeStyle = k ? gridColor : col("--border");
      g.lineWidth = 1;
      g.setLineDash(k ? [2, 4] : []);
      g.beginPath();
      g.moveTo(pad.l, Math.round(y) + 0.5);
      g.lineTo(pad.l + w, Math.round(y) + 0.5);
      g.stroke();
      if (k) {
        g.fillStyle = col("--faint");
        g.fillText(st.byBytes ? tickSpeed(k * tick) : tickCount(k * tick), pad.l + w + 6, y);
      }
    }
    g.setLineDash([]);
    // where the line has got to, between the two points of the grid around that moment
    let hi = pts.length - 1;
    while (hi > 1 && pts[hi - 1].t > headT) hi--;
    const [pa, pb] = [pts[hi - 1], pts[hi]];
    const f = pb.t > pa.t ? Math.min(1, Math.max(0, (headT - pa.t) / (pb.t - pa.t))) : 1;
    const headX = xOf({ t: pa.t + (pb.t - pa.t) * f, w: pa.w + (pb.w - pa.w) * f });
    // the progress so far, faintly, on the progress axis
    if (progressAxis) {
      g.fillStyle = col("--accent-soft");
      g.globalAlpha = 0.45;
      g.fillRect(pad.l, pad.t, active(job) ? Math.max(0, headX - pad.l) : (st.doneWork / xmax) * w, hh);
      g.globalAlpha = 1;
    } else {
      g.fillStyle = col("--faint");
      g.textBaseline = "alphabetic";
      g.fillText(fmtTime(0), pad.l, H - 4);
      const endLabel = fmtTime(xmax);
      g.fillText(endLabel, pad.l + w - g.measureText(endLabel).width, H - 4);
      // pauses (holes in the samples), shaded
      g.globalAlpha = 0.12;
      for (const [a, b] of pauses(s)) if (a < headT) g.fillRect(xOf({ t: a }), pad.t, Math.max(1, xOf({ t: Math.min(b, headT) }) - xOf({ t: a })), hh);
      g.globalAlpha = 1;
    }
    // the curve: monotone cubic through the points, so it never dips below 0 nor overshoots
    // a peak; filled down to the baseline
    const xy = plot.map((p) => [p.x, yOf(p.v)]);
    const m = monotoneTangents(xy);
    const piece = (k) => {
      const [x0, y0] = xy[k];
      const [x1, y1] = xy[k + 1];
      const d = (x1 - x0) / 3;
      g.bezierCurveTo(x0 + d, y0 + m[k] * d, x1 - d, y1 - m[k + 1] * d, x1, y1);
    };
    // the height of the curve at `px`: the same cubic the pieces draw (x is linear in it)
    const curveY = (px) => {
      let k = xy.length - 2;
      while (k > 0 && xy[k][0] > px) k--;
      const [x0, y0] = xy[k];
      const [x1, y1] = xy[k + 1];
      const d = x1 - x0;
      if (d <= 0) return y1;
      const u = Math.min(1, Math.max(0, (px - x0) / d));
      const [c0, c1, v] = [y0 + (m[k] * d) / 3, y1 - (m[k + 1] * d) / 3, 1 - u];
      return v * v * v * y0 + 3 * v * v * u * c0 + 3 * v * u * u * c1 + u * u * u * y1;
    };
    const accent = col("--accent");
    // what is past the head is drawn already, and shows as the head gets there
    g.save();
    g.beginPath();
    g.rect(0, 0, headX + 1, H);
    g.clip();
    const grad = g.createLinearGradient(0, pad.t, 0, pad.t + hh);
    grad.addColorStop(0, alpha(accent, 0.38));
    grad.addColorStop(1, alpha(accent, 0.03));
    // filled under the stretches where data moved; a stretch done without moving data (files
    // skipped, cloned, renamed: "free") is a dashed line with nothing under it
    g.fillStyle = grad;
    for (let a = 0; a < xy.length - 1; ) {
      if (plot[a + 1].free) {
        a++;
        continue;
      }
      let b = a;
      while (b < xy.length - 1 && !plot[b + 1].free) b++;
      g.beginPath();
      g.moveTo(xy[a][0], yOf(0));
      g.lineTo(xy[a][0], xy[a][1]);
      for (let k = a; k < b; k++) piece(k);
      g.lineTo(xy[b][0], yOf(0));
      g.closePath();
      g.fill();
      a = b;
    }
    // the line, green where the data is being verified (one path per run of one colour)
    g.lineWidth = 2;
    g.lineJoin = "round";
    g.lineCap = "round";
    for (let a = 0; a < xy.length - 1; ) {
      const ver = plot[a + 1].verifying;
      const free = plot[a + 1].free;
      let b = a;
      while (b < xy.length - 1 && plot[b + 1].verifying === ver && !!plot[b + 1].free === !!free) b++;
      g.strokeStyle = ver ? col("--ok") : accent;
      g.setLineDash(free ? [4, 4] : []);
      g.beginPath();
      g.moveTo(xy[a][0], xy[a][1]);
      for (let k = a; k < b; k++) (free ? g.lineTo(xy[k + 1][0], xy[k + 1][1]) : piece(k));
      g.stroke();
      a = b;
    }
    g.setLineDash([]);
    g.restore();
    // the head of the line
    if (active(job) || headT < this.head.target) {
      const x = Math.min(headX, xy[xy.length - 1][0]);
      const y = curveY(x);
      g.fillStyle = accent;
      g.beginPath();
      g.arc(x, y, 3.5, 0, Math.PI * 2);
      g.fill();
      g.strokeStyle = alpha(accent, 0.35);
      g.lineWidth = 6;
      g.stroke();
    }
    // average
    if (st.avg > 0) {
      const y = Math.round(yOf(st.avg)) + 0.5;
      g.strokeStyle = col("--muted");
      g.lineWidth = 1;
      g.setLineDash([5, 4]);
      g.beginPath();
      g.moveTo(pad.l, y);
      g.lineTo(pad.l + w, y);
      g.stroke();
      g.setLineDash([]);
    }
    // hover
    if (this.hoverX != null && pts.length) {
      let best = pts[0];
      for (const p of pts) if (p.t <= headT && Math.abs(xOf(p) - this.hoverX) < Math.abs(xOf(best) - this.hoverX)) best = p;
      const x = xOf(best);
      g.strokeStyle = col("--border-strong");
      g.lineWidth = 1;
      g.beginPath();
      g.moveTo(x, pad.t);
      g.lineTo(x, pad.t + hh);
      g.stroke();
      g.fillStyle = col("--text");
      g.beginPath();
      g.arc(x, yOf(best.v), 3, 0, Math.PI * 2);
      g.fill();
      if (!this.tip) this.tip = this.chartBox.appendChild(h(`<div class="tip"></div>`));
      const pct = st.totalWork ? Math.round((best.w / st.totalWork) * 100) : 0;
      const text = `${fmtTime(best.t)} · ${st.byBytes ? speed(best.v) : t("files.transfers.n_s", { n: perSecond(best.v) })} · ${pct}%`;
      // measured only when its text changes: a layout read at every mouse move is not free
      if (this.tip.textContent !== text || this.tip.hidden) {
        this.tip.hidden = false;
        this.tip.textContent = text;
        this.tipW = this.tip.offsetWidth;
      }
      this.tip.style.left = Math.min(W - this.tipW - 4, Math.max(4, x - this.tipW / 2)) + "px";
      this.tip.style.top = "4px";
      this.tip.hidden = false;
    } else if (this.tip) this.tip.hidden = true;
    if ((headT < this.head.target || this.yMoving) && !this.anim) this.anim = requestAnimationFrame(this.nextFrame);
  }
}

function fmtTime(ms) {
  const s = Math.round(ms / 1000);
  const m = Math.floor(s / 60);
  return m >= 60 ? `${Math.floor(m / 60)}:${String(m % 60).padStart(2, "0")}:${String(s % 60).padStart(2, "0")}` : `${m}:${String(s % 60).padStart(2, "0")}`;
}

/**
 * Holes in the samples: a pause (nothing is sampled while paused), not thinned samples (those
 * are just farther apart, evenly). [start, end] in ms.
 */
function pauses(s) {
  const out = [];
  for (let i = 1; i < s.length; i++) {
    const dt = s[i][0] - s[i - 1][0];
    // the first gap has none before it: the one after it gives the pace (thinned history
    // is spaced by seconds, not by the 250 ms of a fresh job)
    const before = i > 1 ? s[i - 1][0] - s[i - 2][0] : s.length > 2 ? s[2][0] - s[1][0] : 500;
    // a pause moves nothing: a gap with progress across it is only a thinned stretch
    const still = s[i][1] === s[i - 1][1] && s[i][2] === s[i - 1][2] && s[i][3] === s[i - 1][3];
    if (still && dt > 2500 && dt > 3 * before) out.push([s[i - 1][0], s[i][0] - Math.min(before, 1000)]);
  }
  return out;
}

/** The pace of the samples: the median of the last gaps (forced samples sit a few ms apart). */
function samplePeriod(s) {
  const gaps = [];
  for (let i = Math.max(1, s.length - 9); i < s.length; i++) gaps.push(s[i][0] - s[i - 1][0]);
  gaps.sort((a, b) => a - b);
  return Math.min(1000, Math.max(100, gaps[gaps.length >> 1] || 250));
}

/**
 * The speed at each sample: the work done in the `win` ms before it, divided by `win`. The
 * cumulative work is read between samples by linear interpolation, flat across a pause; before
 * the first sample it is the first sample's, so the curve rises from 0 over the first window
 * instead of starting with the spike of a first short interval. A sample less than 100 ms after
 * the one before it adds no point, and a new sample leaves the earlier points as they were.
 */
function speedCurve(s, work, win, done = work, free = () => 0) {
  if (s.length < 2) return [];
  const holes = pauses(s);
  const t0 = s[0][0];
  const tEnd = s[s.length - 1][0];
  // a counter read at any time, interpolated between the samples, flat across a pause
  const reader = (get) => {
    let k = 0;
    return (tm) => {
      if (tm <= t0) return get(s[0]);
      if (tm >= tEnd) return get(s[s.length - 1]);
      while (k > 0 && s[k][0] > tm) k--;
      while (k < s.length - 2 && s[k + 1][0] < tm) k++;
      let [a, b] = [s[k][0], s[k + 1][0]];
      const hole = holes.find(([x]) => x === a);
      if (hole) {
        if (tm <= hole[1]) return get(s[k]);
        a = hole[1];
      }
      const f = b > a ? (tm - a) / (b - a) : 1;
      return get(s[k]) + (get(s[k + 1]) - get(s[k])) * f;
    };
  };
  const at = reader(work);
  const atDone = reader(done);
  const atFree = reader(free);
  let v = 1;
  const ver = (tm) => {
    // verifying: the verify counter grew around this point (tm only grows)
    while (v < s.length - 1 && s[v][0] < tm) v++;
    return s[v][3] > s[v - 1][3];
  };
  const times = [];
  for (const x of s) if (!times.length || x[0] - times[times.length - 1] >= 100) times.push(x[0]);
  // a job over within 100 ms still has a start and an end
  if (times.length < 2 && tEnd > times[0]) times.push(tEnd);
  // across a pause there is no sample: the speed reaches zero and stays there until it ends
  for (const [a, b] of holes) {
    if (a + win < b) times.push(a + win);
    times.push(b);
  }
  times.sort((a, b) => a - b);
  const out = [];
  for (let i = 0; i < times.length; i++) {
    if (i && times[i] === times[i - 1]) continue;
    const tm = times[i];
    const v = Math.max(0, (at(tm) - at(tm - win)) / (win / 1000));
    out.push({ t: tm, w: atDone(tm), f: atFree(tm), v, verifying: ver(tm) });
  }
  // free spans: where at least half of the progress was done without moving data
  for (let i = 1; i < out.length; i++) {
    const dw = out[i].w - out[i - 1].w;
    out[i].free = dw > 0 && out[i].f - out[i - 1].f >= dw / 2;
  }
  return out;
}

/** Fritsch–Carlson tangents of the monotone cubic through [x, y] points (x increasing). */
function monotoneTangents(xy) {
  const n = xy.length;
  const m = new Array(n).fill(0);
  if (n < 2) return m;
  const d = [];
  for (let k = 0; k < n - 1; k++) {
    const hx = xy[k + 1][0] - xy[k][0];
    d.push(hx > 0 ? (xy[k + 1][1] - xy[k][1]) / hx : 0);
  }
  m[0] = d[0];
  m[n - 1] = d[n - 2];
  for (let k = 1; k < n - 1; k++) {
    if (d[k - 1] * d[k] <= 0) continue;
    const h0 = xy[k][0] - xy[k - 1][0];
    const h1 = xy[k + 1][0] - xy[k][0];
    const w1 = 2 * h1 + h0;
    const w2 = h1 + 2 * h0;
    m[k] = (w1 + w2) / (w1 / d[k - 1] + w2 / d[k]);
  }
  return m;
}

/**
 * A round scale over `v`: 3–5 ticks of 1, 2, 2.5 or 5 × 10ⁿ in the unit the labels use (bytes per
 * second in 1024ⁿ or 1000ⁿ, files per second as they are).
 */
function roundTop(v, bytes = true) {
  const unit = bytes ? speedUnit(v / 3) : 1;
  const step = niceStep(v / unit / 4) * unit;
  return { top: step * Math.ceil(v / step - 1e-9), step };
}

/** The unit a speed is shown in (1024ⁿ or 1000ⁿ B/s, as the sizes). */
function speedUnit(bps) {
  const [, , u] = sizeParts(bps);
  return (isBinary() ? 1024 : 1000) ** u;
}

/** A tick label: "100 MiB/s", "2,5 GiB/s" (no forced decimal). */
function tickSpeed(bps) {
  const [, unit] = sizeParts(bps);
  const v = bps / speedUnit(bps);
  return t("files.fmt.rate", { size: `${v.toLocaleString(LOCALE, { maximumFractionDigits: 2 })} ${unit}` });
}

function niceStep(x) {
  if (x <= 0) return 1;
  const e = Math.pow(10, Math.floor(Math.log10(x)));
  const f = x / e;
  return (f <= 1 ? 1 : f <= 2 ? 2 : f <= 2.5 ? 2.5 : f <= 5 ? 5 : 10) * e;
}

/** `color` at opacity `a` (hex colours directly, anything else through color-mix). */
function alpha(color, a) {
  const m = color.match(/^#([0-9a-f]{6})$/i);
  if (!m) return `color-mix(in srgb, ${color} ${Math.round(a * 100)}%, transparent)`;
  const n = parseInt(m[1], 16);
  return `rgba(${n >> 16}, ${(n >> 8) & 255}, ${n & 255}, ${a})`;
}

export function all() {
  return [...jobs.values()];
}
