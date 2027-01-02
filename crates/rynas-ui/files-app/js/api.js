import { LANG, t, errText } from "./i18n.js";
import { host, emit } from "./host.js";

// Talking to the files API of rynas (/api/v1/files/<route>): the same
// routes and JSON shapes as SynoFile's api.cgi. The rynas session cookie
// goes with every request (HttpOnly, never seen here); requests that change
// something carry the session's CSRF token, which the shell hands to
// <rynas-files> (host.csrf).
//
// A 401 means the rynas session is over: the shell hears "rynas-files:unauth"
// and shows its login screen; the page hears "rynas-files:auth-lost" once and
// "rynas-files:auth" when a request works again. A new token from the shell
// after the first one is a new session, maybe someone else's: the page hears
// "rynas-files:session" and checks who signed in before anything else.

const BASE = "/api/v1/files/";
const CSRF_HEADER = "X-CSRF-Token";
let unauthSent = false;

function sessionBack() {
  if (!unauthSent) return;
  unauthSent = false;
  dispatchEvent(new CustomEvent("rynas-files:auth"));
}

/**
 * The shell set a CSRF token; `renewed`: another one after the first, a new session (signed in
 * again, maybe as another user), which the page checks (App.sameUser) before it reads again.
 */
export function tokenChanged(renewed = false) {
  if (renewed) dispatchEvent(new CustomEvent("rynas-files:session"));
  sessionBack();
}

/** Whether the session is known to be gone: a 401 that no working request or new token followed yet. */
export const authLost = () => unauthSent;

/** The session is gone: tells the shell (login screen) and the page, once until it comes back. */
export function notifyUnauth() {
  if (unauthSent) return;
  unauthSent = true;
  emit("unauth");
  dispatchEvent(new CustomEvent("rynas-files:auth-lost"));
}

// Requests made while the user is away (no key, click or wheel for a minute:
// the transfers' polling, timers) carry X-Rynas-Background, so they do not
// renew the session's idle timeout (guidelines A24b), as the shell's own.
const USER_ACTIVE_MS = 60_000;
let lastInput = Date.now();
for (const ev of ["keydown", "pointerdown", "wheel"]) addEventListener(ev, () => (lastInput = Date.now()), { capture: true, passive: true });

/** Headers of a request with method `method` (the CSRF token on anything but GET/HEAD). */
export function headers(method = "GET") {
  const h = { Accept: "application/json" };
  if (method !== "GET" && method !== "HEAD" && host.csrf) h[CSRF_HEADER] = host.csrf;
  if (Date.now() - lastInput >= USER_ACTIVE_MS) h["X-Rynas-Background"] = "1";
  return h;
}

export class ApiError extends Error {
  constructor(status, message, code = "") {
    super(message);
    this.status = status;
    // the stable machine code of rynas's ApiError (`code`), when the server sent one
    this.code = code;
  }
}

/**
 * The error a failed answer carries: the server's `code` translated (it/en),
 * falling back to its message (`message` of rynas, `error` of SynoFile's
 * shape) and then to the status.
 */
export function errorOf(status, data) {
  const code = (data && typeof data.code === "string" && data.code) || "";
  const server = (data && (data.message || data.error)) || "";
  return new ApiError(status, errText(code) || server || t("files.api.error_n", { n: status }), code);
}

/** The real status: real codes from rynas, or the 422 + X-Synofile-Status of SynoFile's CGI. */
export function statusOf(res) {
  return +res.headers.get("X-Synofile-Status") || res.status;
}

export function url(route, params = {}) {
  const q = new URLSearchParams();
  for (const [k, v] of Object.entries(params)) if (v !== undefined && v !== null) q.set(k, v);
  q.set("lang", LANG);
  const s = q.toString();
  return BASE + route + (s ? "?" + s : "");
}

export async function call(route, opts = {}) {
  const { params, body, method, raw, signal, keepalive } = opts;
  const verb = method || (body !== undefined ? "POST" : "GET");
  const options = { method: verb, credentials: "same-origin", headers: headers(verb), signal };
  // sent even while the page goes away (the browser allows 64 KiB of such bodies)
  if (keepalive) options.keepalive = true;
  if (body !== undefined) {
    if (raw) {
      options.body = body;
      options.headers["Content-Type"] = "application/octet-stream";
    } else {
      options.body = JSON.stringify(body);
      options.headers["Content-Type"] = "application/json";
    }
  }
  let res;
  try {
    res = await fetch(url(route, params), options);
  } catch (e) {
    if (e?.name === "AbortError") throw e;
    throw new ApiError(0, t("files.common.nas_unreachable"), "network");
  }
  let data = null;
  try {
    data = await res.json();
  } catch {
    data = null;
  }
  const status = statusOf(res);
  if (status === 401) notifyUnauth();
  else if (res.ok) sessionBack();
  if (!res.ok) throw errorOf(status, data);
  return data;
}

/**
 * A call whose answer is JSON lines arriving over time (`application/x-ndjson`):
 * each goes to `onLine` as it comes; with a `body`, a POST of it as JSON. Errors before the stream starts throw as
 * `call`'s; a line `{"error", "code"}` is the server's error mid-way and is
 * handed over like the others. Resolves false for an answer without a body (204: nothing to
 * follow), true once the stream ended.
 */
export async function stream(route, params, onLine, signal, body) {
  let res;
  const verb = body === undefined ? "GET" : "POST";
  const options = { method: verb, credentials: "same-origin", headers: headers(verb), signal };
  if (body !== undefined) {
    options.body = JSON.stringify(body);
    options.headers["Content-Type"] = "application/json";
  }
  try {
    res = await fetch(url(route, params), options);
  } catch (e) {
    if (e?.name === "AbortError") throw e;
    throw new ApiError(0, t("files.common.nas_unreachable"), "network");
  }
  const status = statusOf(res);
  if (!res.ok) {
    let data = null;
    try {
      data = await res.json();
    } catch {
      data = null;
    }
    if (status === 401) notifyUnauth();
    throw errorOf(status, data);
  }
  sessionBack();
  if (status === 204 || !res.body) return false;
  const reader = res.body.pipeThrough(new TextDecoderStream()).getReader();
  let rest = "";
  for (;;) {
    const { value, done } = await reader.read();
    if (done) break;
    rest += value;
    let nl;
    while ((nl = rest.indexOf("\n")) >= 0) {
      const line = rest.slice(0, nl).trim();
      rest = rest.slice(nl + 1);
      if (line) onLine(JSON.parse(line));
    }
  }
  if (rest.trim()) {
    let last;
    try {
      last = JSON.parse(rest);
    } catch {
      // the connection ended in the middle of a line: the caller misses its result and says so
      return true;
    }
    onLine(last);
  }
  return true;
}

// Each entry's owner and group by name, from the maps the NAS sends once beside the entries (the
// number when it has no name for it). Nothing where nobody owns anything: in an archive, on a
// remote server, on a phone.
function withOwners(r, items) {
  if (!Array.isArray(items)) return r;
  const users = r.users || {};
  const groups = r.groups || {};
  for (const e of items) {
    if (e.uid != null) e.owner = users[e.uid] ?? String(e.uid);
    if (e.gid != null) e.group = groups[e.gid] ?? String(e.gid);
  }
  return r;
}

export const api = {
  init: () => call("init"),
  whoami: () => call("whoami"),
  shares: () => call("shares"),
  list: (path) => call("list", { params: { path } }).then((r) => withOwners(r, r?.entries)),
  stat: (path, signal) => call("stat", { params: { path }, signal }),
  media: (path, signal) => call("media", { params: { path }, signal }),
  checksum: (path, algo, onLine, signal) => stream("checksum", { path, algo }, onLine, signal),
  duplicates: (path, by, min, onLine, signal) => stream("duplicates", { path, by, min }, onLine, signal),
  compare: (a, b, onLine, signal) => stream("compare", { a, b }, onLine, signal),
  usage: (paths) => call("usage", { body: { paths } }),
  space: (path) => call("space", { params: { path } }),
  mkdir: (path, name, parents) => call("mkdir", { params: { path, name, parents: parents ? 1 : undefined }, body: {} }),
  rename: (path, name) => call("rename", { params: { path, name }, body: {} }),
  // JSON lines: {done, total} while it runs, then {results, recovered}
  renames: (path, pairs, onLine) => stream("renames", { path }, onLine, undefined, { pairs }),
  search: (path, q, signal, extra = {}) => call("search", { params: { path, q, ...extra }, signal }).then((r) => withOwners(r, r?.hits)),
  // the advanced search (Ctrl+Alt+F): name, text inside, size, date, type, folders skipped
  find: (path, spec, signal) => call("find", { params: { path, ...spec }, signal }).then((r) => withOwners(r, r?.hits)),
  // the batch rename's tokens: {tags: [one object or null per path, in order], partial}
  mediaTags: (paths, signal) => call("media/tags", { body: { paths }, signal }),
  // the list's Resolution and Duration columns: JSON lines {i, w, h, d}, then {done, partial}
  mediaColumns: (paths, onLine, signal) => stream("media/columns", {}, onLine, signal, { paths }),
  // tags, rating, comment of items of the folder `path`: {results: [{name, marks} | {name, error, code, unsupported}]}
  marks: (path, change) => call("marks", { params: { path }, body: change }),
  // the list's Git column: {states: {name: letter}}, empty outside a work tree
  git: (path, signal) => call("git", { params: { path }, signal }),
  text: (path) => call("text", { params: { path } }),
  editOpen: (path) => call("edit", { params: { path } }),
  editSave: (path, text, stamp, force) => call("edit/save", { params: { path, stamp, force: force ? 1 : undefined }, body: text, raw: true }),
  exists: (path, names) => call("exists", { params: { path }, body: names }),
  // which of these folders of `path` show nothing inside: {empty}
  empties: (path, names, hidden) => call("empties", { params: { path }, body: { names, hidden } }),
  // what the permissions window shows of these items
  perms: (paths) => call("perms", { body: paths }),
  prefs: () => call("prefs"),
  savePrefs: (p, keepalive) => call("prefs", { body: p, keepalive }),
  jobs: (since) => call("jobs", { params: { since } }),
  jobFiles: (id, have, rev) => call("jobs/files", { params: { id, have, rev } }),
  newJob: (job) => call("jobs/new", { body: job }),
  control: (id, action, extra = {}) => call("jobs/control", { body: { id, action, ...extra } }),
  view: (path) => url("view", { path }),
  thumb: (path, big) => url("thumb", { path, size: big ? "big" : undefined }),
  download: (paths) => url("download", { paths: JSON.stringify(paths) }),
  // file history (B6 part 3): every kept version of an item, and two of them compared
  versions: (path) => call("versions", { params: { path } }),
  versionsDiff: (path, a, b) => call("versions/diff", { params: { path, a, b } }),
  conns: () => call("conns"),
  saveConn: (c) => call("conns/save", { body: c }),
  testConn: (c) => call("conns/test", { body: c }),
  deleteConn: (id) => call("conns/delete", { body: { id } }),
  orderConns: (ids) => call("conns/order", { body: ids }),
  makeKey: () => call("conns/key", { body: {} }),
  // removable drives (a route rynas adds to the SynoFile contract)
  eject: (share) => call("eject", { body: { share } }),
  // a phone on USB (an MTP device): its session is closed until it is plugged in again
  disconnectDevice: (id) => call("mtp/disconnect", { body: { id } }),
  // …or opened again (one that failed or was disconnected, still plugged in)
  connectDevice: (id) => call("mtp/connect", { body: { id } }),
  // JSON lines: {"devices":true} when it opens and at every change of the devices; false
  // (204) for a user with no devices to follow
  devicesStream: (onLine, signal) => stream("devices/stream", {}, onLine, signal),
};
