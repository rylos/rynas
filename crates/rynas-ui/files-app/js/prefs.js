// Preferences: kept on the NAS per user (so they follow from one computer
// to another), with a local copy for a fast first paint, one per user of
// this browser (a shared computer: nobody starts with another's tabs and
// favourites, nor saves them as their own). The theme is the rynas shell's
// (light/dark from <html data-theme>), not a preference here.

import { api } from "./api.js";
import { host } from "./host.js";
import { setBinary } from "./format.js";
import { setFolderIcons } from "./icons.js";

export const DEFAULTS = {
  icons: true,
  colors: true, // eza colours on names and icons
  greySystem: true, // system folders (#recycle, #snapshot…) in grey
  llColumns: true, // eza colours on permissions, sizes and dates
  size: "normal", // small, normal, large
  density: "normal", // compact, normal
  foldersFirst: true,
  // details view: an arrow opens a folder in place
  expandFolders: true,
  showHidden: false,
  binarySizes: true,
  relativeDates: false,
  // the Modified column: day, month, year and time for every item
  fullDates: false,
  columns: { mode: true, owner: false, size: true, mtime: true, btime: false, atime: false, res: false, dur: false, git: false, kind: false },
  colWidths: {}, // key → px, set by dragging a column's left edge in the list header
  singleClick: false,
  vimKeys: false,
  confirmDelete: true,
  sidebar: true,
  info: false,
  infoWidth: 0, // px, set by dragging the info panel's left edge (0: its default)
  view: "list",
  sort: { key: "name", dir: 1 },
  conflict: "ask",
  limit: 0,
  openDialog: true,
  closeAtEnd: true, // the transfer window closes itself when the transfer ends without errors
  notify: true,
  favorites: [],
  folderIcons: { paths: {}, names: {} }, // icons given by hand: by path, or to every folder of a name
  tabs: null,
  perFolder: false, // view and sort remembered for each folder
  folderViews: {}, // path → { view, sort }
  groupBy: {}, // details view: path → how its items are grouped (type, date, size, initial)
  hiddenLast: false,
  todayHighlight: false,
  startIn: "last", // last, shares, folder
  newTabIn: "current", // current, shares, folder
  startFolder: "",
  showFavorites: true, // the Favourites section of the sidebar
  volumeNames: true, // the names given to the volumes, else "Volume 1"
  volumeOrder: [], // the sidebar's groups in the order chosen by dragging
  renamePresets: [], // the batch rename's presets saved by the user: [{name, o}]
  savedSearches: [], // the advanced search's saved searches: [{name, f}]
};

// the local copy is `${LOCAL}:<user>`; the plain key is the copy of older versions, one for
// everybody, whose owner is not known
const LOCAL = "rynas.files.prefs";
export const prefs = structuredClone(DEFAULTS);
const listeners = new Set();
// the user the preferences in memory belong to ("" while not known)
let owner = "";

/** The user the shell signed in last (`rynas.user`, written at each sign-in), or "". */
export function shellUser() {
  try {
    return localStorage.getItem("rynas.user") || "";
  } catch {
    return "";
  }
}

/** The user the preferences in memory (and the page built from them) belong to, or "". */
export const prefsUser = () => owner;

/** The browser storage key of `name` for the preferences' user, or null while none is known. */
export const userKey = (name) => (owner ? `${name}:${owner}` : null);

function keepLocal() {
  const key = userKey(LOCAL);
  try {
    if (key) localStorage.setItem(key, JSON.stringify(prefs));
  } catch {}
}

/** fn(keys): the keys that changed, or null when everything may have. */
export function onChange(fn) {
  listeners.add(fn);
}

function merge(saved) {
  for (const [k, v] of Object.entries(saved || {})) {
    if (k in DEFAULTS) prefs[k] = v && typeof v === "object" && !Array.isArray(v) && DEFAULTS[k] ? { ...DEFAULTS[k], ...v } : v;
  }
}

/** The local copy of `user` (the shell's last one by default): the first paint, before the NAS answers. */
export function loadLocal(user = shellUser()) {
  owner = user;
  try {
    // the one copy for everybody of older versions: whose it is cannot be told
    localStorage.removeItem(LOCAL);
    const key = userKey(LOCAL);
    if (key) merge(JSON.parse(localStorage.getItem(key) || "{}"));
  } catch {}
  apply();
}

/**
 * The preferences kept on the NAS for `user` (the session's, from the init
 * route): `remote` when they came already, else asked for. A user other than
 * the local copy's starts from the defaults (none of that copy is theirs,
 * not even when the NAS has nothing for them yet). Listeners hear about it
 * when they differ from what the page started with.
 */
export async function loadRemote(remote, user = "") {
  const before = JSON.stringify(prefs);
  if (user && user !== owner) {
    for (const k of Object.keys(prefs)) delete prefs[k];
    Object.assign(prefs, structuredClone(DEFAULTS));
    owner = user;
  }
  try {
    if (remote === undefined) remote = await api.prefs();
    if (remote && Object.keys(remote).length) merge(remote);
  } catch {}
  apply();
  if (JSON.stringify(prefs) !== before) {
    keepLocal();
    listeners.forEach((fn) => fn(null));
  }
}

let timer = 0;
// a change not sent to the NAS yet
let pending = false;
// pushes held while the page makes sure who signed in again (holdPushes): the preferences in
// memory may be the previous user's, and must never reach the NAS under someone else's session
let held = false;

/** Holds the pushes to the NAS (`on`), or lets them go again, with what changed meanwhile. */
export function holdPushes(on) {
  held = on;
  if (!on && pending) {
    clearTimeout(timer);
    timer = setTimeout(push, 700);
  }
}

/** The page is going away for another user: what was not sent is dropped, and nothing more goes. */
export function dropPushes() {
  held = true;
  pending = false;
  clearTimeout(timer);
}

/** Sends the preferences now; `leaving`: the page is going away, the request must outlive it. */
function push(leaving = false) {
  // kept pending: sent when the hold ends (holdPushes)
  if (held) return;
  clearTimeout(timer);
  pending = false;
  // a keepalive body over the browser's limit is refused: sent the usual way then
  const keepalive = leaving && new TextEncoder().encode(JSON.stringify(prefs)).length < 60000;
  api.savePrefs(prefs, keepalive).catch(() => {});
}
// a reload or a closed tab right after a change: without this the NAS keeps the old value,
// and gives it back at the next start
addEventListener("pagehide", () => pending && push(true));
document.addEventListener("visibilitychange", () => document.hidden && pending && push(true));
/**
 * Changes and keeps preferences. Listeners hear only the keys whose value
 * really changed, so remembering the tabs after each folder opened does
 * not redraw the panes.
 */
export function save(patch) {
  const keys = [];
  for (const [k, v] of Object.entries(patch || {})) {
    // the same object back may have been changed in place: count it
    if ((v === prefs[k] && v && typeof v === "object") || JSON.stringify(prefs[k]) !== JSON.stringify(v)) keys.push(k);
    prefs[k] = v;
  }
  apply();
  keepLocal();
  clearTimeout(timer);
  pending = true;
  timer = setTimeout(push, 700);
  if (keys.length || !patch) listeners.forEach((fn) => fn(patch ? keys : null));
}

/** The look of the page follows the preferences at once. */
export function apply() {
  setFolderIcons(prefs.folderIcons);
  const root = host.box;
  if (!root) return;
  root.dataset.theme = shellTheme();
  root.dataset.size = prefs.size;
  root.dataset.density = prefs.density;
  const app = root.querySelector("#app");
  if (app) {
    app.classList.toggle("no-icons", !prefs.icons);
    app.classList.toggle("no-colors", !prefs.colors);
    app.classList.toggle("grey-system", !!prefs.greySystem);
    app.classList.toggle("no-ll", !prefs.llColumns);
    app.classList.toggle("no-sidebar", !prefs.sidebar);
  }
  setBinary(prefs.binarySizes);
}

/** The theme the rynas shell shows: "light" or "dark". */
export function shellTheme() {
  return document.documentElement.dataset.theme === "dark" ? "dark" : "light";
}

// the shell switched theme (its toggle, or the system's while on "auto")
new MutationObserver(() => host.box && (host.box.dataset.theme = shellTheme())).observe(document.documentElement, { attributes: true, attributeFilter: ["data-theme"] });
