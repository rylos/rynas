// One file pane: a folder shown as a list or a grid, with its own history,
// selection, filter and search. A tab holds one pane, or two side by side.

import { api } from "./api.js";
import { prefs, save } from "./prefs.js";
import { t, count, LOCALE, errText, keyText } from "./i18n.js";
import { esc, size, sizeParts, ezaDate, relative, dateTime, noDate, duration, modeString, collator, joinPath, parentOf, baseName, int, isDirLike, codecName } from "./format.js";
import { svg, iconHTML, glyph, colorClass, kindLabel, previewKind, shareGlyph, isProtectedFolder, connGlyph } from "./icons.js";
import { pickIcon, renamer } from "./iconpick.js";
import { h, $, errorToast, toast, copyText, dialog, openMenu } from "./ui.js";
import { fuzzy, highlight } from "./fuzzy.js";
import { filterForm } from "./filterforms.js";
import { marksHTML, starsHTML, labelOf } from "./marks.js";
import { isHeic, HEIC_LIMIT, fillHeic } from "./heic.js";
import { rememberArchive } from "./archive.js";
import { isRemote } from "./conns.js";
import { APPS_PATH } from "./appdata.js";
import { BACKUPS_PATH, atBackups, entryLabel, entryParts, entryTime, isBackupInternal, pathLabel, isPcFolder, compareSnapshots, isBackupTop, isWholeBackup } from "./backups.js";
import { host, mount } from "./host.js";
import { openVersions, hasVersions } from "./versions.js";
import { atVersions, versionsEntryLabel, versionsPathLabel } from "./nasbackups.js";
import { permsDialog } from "./perms.js";

const COLS = {
  mode: { label: "files.common.permissions", width: "92px", cls: "mono pm" },
  owner: { label: "files.pane.owner", width: "120px", cls: "ow" },
  size: { label: "files.common.size", width: "84px", cls: "r sz" },
  mtime: { label: "files.common.modified", width: "128px", cls: "mono dt" },
  // off by default: Created (statx birth time), Accessed, a picture's or video's Resolution, a
  // song's or video's Duration (read only while shown, for the rows in view), the Git state
  btime: { label: "files.pane.created", width: "128px", cls: "mono dt" },
  atime: { label: "files.pane.accessed", width: "128px", cls: "mono dt" },
  res: { label: "files.pane.resolution", width: "104px", cls: "r mono rs" },
  dur: { label: "files.pane.duration", width: "80px", cls: "r mono du" },
  git: { label: "files.pane.git", width: "44px", cls: "gt" },
  kind: { label: "files.common.type", width: "130px", cls: "" },
};

const TOOLBAR_TITLES = [
  [".b-back", "files.pane.back", "Alt+←"],
  [".b-fwd", "files.pane.forward", "Alt+→"],
  [".b-up", "files.common.parent_folder", "Backspace"],
  [".b-refresh", "files.common.refresh", "F5"],
  [".crumbs", "files.pane.click_empty_space_type_path", "Ctrl+L"],
  [".filter-box .mode", "files.pane.search_every_subfolder_words_in", "Ctrl+F"],
  [".views [data-v=list]", "files.common.list", "Ctrl+1"],
  [".views [data-v=grid]", "files.pane.grid", "Ctrl+2"],
  [".views [data-v=columns]", "files.common.columns", "Ctrl+3"],
  [".b-hidden", "files.pane.hidden_files", "Ctrl+H"],
  [".b-split", "files.common.dual_pane", "F3"],
  [".b-info", "files.common.info_panel", "Ctrl+I"],
  [".b-new", "files.pane.new"],
  [".b-more", "files.pane.more"],
];

// the Modified column with "Always full dates" (the year and the time on every row): as wide
// as such a date in the locale and the rows' font, measured once for each
let fullDate = { key: "", w: 0 };
function fullDateWidth(pane) {
  // every date is as wide once padded (ezaDate): any one will do
  const sample = ezaDate(Date.UTC(2026, 8, 28, 23, 58) / 1000, true);
  const key = `${sample}|${prefs.size}|${prefs.density}`;
  if (fullDate.key === key) return fullDate.w;
  const probe = h(`<div class="cell mono dt" style="position:absolute;visibility:hidden;left:0;top:0">${esc(sample)}</div>`);
  pane.rowsEl.append(probe);
  const w = Math.ceil(probe.getBoundingClientRect().width);
  probe.remove();
  // not laid out yet (a hidden tab): a guess, measured again next time
  if (!w) return 176;
  fullDate = { key, w: Math.max(128, w + 2) };
  return fullDate.w;
}
// a share's volume badge beside its name: only when the Name column has this many px, so a
// phone (Name about 120 px) or a narrow pane keeps the room for the name itself
const NAME_ROOM_FOR_BADGE = 240;
// folders opened in place: never indented more than this many levels, deep trees ellipsize their names instead
const MAX_INDENT = 6;
// a column's title with the sort arrow, in px: measured once for each text
const titleWidths = new Map();
function titleWidth(key, pane) {
  const text = t(COLS[key].label);
  if (titleWidths.has(text)) return titleWidths.get(text);
  const probe = h(`<div style="position:absolute;visibility:hidden;width:max-content"><span class="lbl">${esc(text)}</span><span class="arrow">▼</span></div>`);
  pane.headEl.append(probe);
  const w = Math.ceil(probe.getBoundingClientRect().width);
  probe.remove();
  // not laid out yet, or the font still to come: measured again next time
  if (w && document.fonts.status === "loaded") titleWidths.set(text, w);
  return w;
}
// The narrowest each column gets before it gives way, in px: on a narrow pane the columns shrink
// to these, then go one by one in DROP_ORDER (Type first, Size last) while Name keeps its minimum.
// The optional columns give way before the usual ones.
const COL_MIN = { mode: 84, owner: 48, size: 60, mtime: 100, btime: 100, atime: 100, res: 72, dur: 56, git: 32, kind: 48 };
const DROP_ORDER = ["git", "dur", "res", "atime", "btime", "kind", "mode", "owner", "mtime", "size"];
const DATE_COLS = new Set(["mtime", "btime", "atime"]);
// The Resolution and Duration columns: what each file told, by path, date and size ({w, h, d},
// {} when nothing), for every pane; the oldest go past MEDIA_CACHE_MAX
const mediaCols = new Map();
const MEDIA_CACHE_MAX = 20000;
// the most files asked at once: the rows in view and a few around them
const MEDIA_ASK_MAX = 200;
const mediaKey = (e) => `${e.path}|${e.mtime}|${e.size}`;
const MEDIA_COL_EXT = /\.(png|apng|gif|bmp|webp|jpe?g|jpe|jfif|heic|heif|avif|wav|flac|mp4|m4v|mov|3gp|mkv|webm|m4a|mp3|ogg|oga|opus|aac|wma|aiff?|ape|wv|avi|wmv|flv|mpe?g|ts|mts|m2ts|vob|ogv)$/i;
const mediaOf = (e) => (e.kind === "f" ? mediaCols.get(mediaKey(e)) : undefined);
function rememberMedia(e, v) {
  const key = mediaKey(e);
  mediaCols.delete(key);
  mediaCols.set(key, v);
  if (mediaCols.size > MEDIA_CACHE_MAX) mediaCols.delete(mediaCols.keys().next().value);
}
/** A duration in seconds as a clock: 4:05, 1:02:03. */
function clock(sec) {
  let s = Math.round(sec);
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  s %= 60;
  const two = (n) => String(n).padStart(2, "0");
  return h ? `${h}:${two(m)}:${two(s)}` : `${m}:${two(s)}`;
}
const GIT_ORDER = "I?RAMU";
const colMin = (key) => (DATE_COLS.has(key) && prefs.fullDates ? 150 : COL_MIN[key]);
/** A column's default width in px (before a saved one): never less than its title with the sort arrow. */
const colDefault = (key, pane) =>
  Math.max(DATE_COLS.has(key) && prefs.fullDates ? fullDateWidth(pane) : parseInt(COLS[key].width, 10), titleWidth(key, pane));

const isHidden = (e) => e.name.startsWith(".");
const isToday = (sec) => sec > 0 && new Date(sec * 1000).toDateString() === new Date().toDateString();
// pictures a grid draws from the original file, when the NAS has no thumbnail
const GRID_IMAGE_MAX = 8 * 1024 * 1024;
// on a remote server or a USB drive each one is read in full: small ones only
const GRID_IMAGE_MAX_SLOW = 2 * 1024 * 1024;
// the info panel waits for the selection to settle before reading the item
const INFO_DELAY = 120;
// the info panel's width when dragged: from its default (290 px) up to a big preview
const INFO_MIN = 220;
const INFO_MAX = 720;
// [value, label]: the names of the algorithms are not translated
const SUM_ALGOS = [["sha256", "SHA-256"], ["sha1", "SHA-1"], ["md5", "MD5"], ["xxh128", "XXH128"]];
// the algorithm last chosen, for the next file
let sumAlgo = "sha256";

// camera RAW files: not shown as pictures, but their EXIF is worth reading
const RAW_EXT = /\.(cr2|cr3|nef|nrw|arw|srf|sr2|dng|raf|orf|rw2|pef|srw|iiq|3fr|x3f)$/i;
const isMedia = (e) => ["image", "video", "audio"].includes(previewKind(e)) || RAW_EXT.test(e.name);
const num = (n, digits = 0) => n.toLocaleString(LOCALE, { maximumFractionDigits: digits });

/** The info panel's lines for a photo, a video or a song (route media). */
function mediaFacts(m) {
  const rows = [];
  const add = (label, value) => value && rows.push(`<dt>${label}</dt><dd>${value}</dd>`);
  if (m.width && m.height) {
    const mp = (m.width * m.height) / 1e6;
    add(t(m.duration ? "files.pane.resolution" : "files.pane.dimensions"), `${int(m.width)} × ${int(m.height)}${!m.duration && mp >= 1 ? ` <span style="color:var(--faint)">(${num(mp, 1)} MP)</span>` : ""}`);
  }
  if (m.duration) add(t("files.pane.duration"), esc(duration(m.duration * 1000)));
  if (m.video) add(t("files.common.video"), esc([codecName(m.video.codec), m.video.fps && t("files.pane.fps", { n: num(m.video.fps, 2) }), m.video.hdr].filter(Boolean).join(" · ")));
  if (m.audio) {
    const tracks = m.audioTracks > 1 ? t("files.pane.n_tracks", { n: m.audioTracks }) : "";
    add(t("files.common.audio"), esc([codecName(m.audio.codec), m.audio.rate && t("files.pane.khz", { n: num(m.audio.rate / 1000, 1) }), m.audio.channels, tracks].filter(Boolean).join(" · ")));
  }
  if (m.subtitles) add(t("files.pane.subtitles"), int(m.subtitles));
  if (m.bitrate) add(t("files.pane.bitrate"), esc(t("files.pane.kbps", { n: int(m.bitrate) })));
  add(t("files.pane.camera"), m.camera && esc(m.camera));
  add(t("files.pane.lens"), m.lens && esc(m.lens));
  const shot = [
    m.aperture && `f/${num(m.aperture, 1)}`,
    m.exposure && (m.exposure < 1 ? `1/${Math.round(1 / m.exposure)} s` : `${num(m.exposure, 1)} s`),
    m.iso && `ISO ${int(m.iso)}`,
    m.focal && `${num(m.focal, 1)} mm${m.focal35 && Math.round(m.focal35) !== Math.round(m.focal) ? ` (${int(m.focal35)} mm eq.)` : ""}`,
  ].filter(Boolean);
  add(t("files.pane.exposure"), shot.length && esc(shot.join(" · ")));
  add(t("files.pane.date_taken"), m.taken && esc(m.taken));
  if (m.gps) {
    const [lat, lon] = m.gps;
    const url = `https://www.openstreetmap.org/?mlat=${lat}&mlon=${lon}#map=16/${lat}/${lon}`;
    add(t("files.pane.location"), `<a href="${url}" target="_blank" rel="noopener noreferrer">${lat}, ${lon}</a>`);
  }
  return rows.join("");
}

// the row height of the list: a CSS variable that changes with size and density
let rowCache = { key: "", height: 30 };

export class Pane {
  constructor(app, state = {}) {
    this.app = app;
    this.path = state.path || "/";
    this.view = state.view || prefs.view;
    this.sort = state.sort || { ...prefs.sort };
    this.back = [];
    this.fwd = [];
    this.entries = [];
    this.visible = [];
    this.sel = new Set();
    // what the folders on screen hold, by path: {has, gen, hidden}; a folder with nothing to
    // show loses its arrow (as Dolphin does). Asked again after each load (`kidsGen`); the old
    // answers stay meanwhile, so the arrows do not flicker
    this.kids = new Map();
    this.kidsGen = 0;
    this.kidsAsked = new Set();
    this.kidsTimer = 0;
    // checksums computed in the info panel, by path, size, date and algorithm
    this.sums = new Map();
    // the checksum being computed: {key, path, pct, controller, refresh}
    this.sumRun = null;
    this.cursor = 0;
    this.cursorShown = false; // the cursor stays unseen on opening a folder, until moved
    this.anchor = 0;
    this.filter = "";
    this.searchMode = false;
    this.search = null; // {query, results, partial, controller}; flat: true for the flat view
    this.flat = false; // the flat view: every file below this folder (setFlat)
    // details view: the folders opened in place, path → their items (null while read)
    this.tree = new Map();
    this.depth = null; // path → level, for the items under an opened folder
    this.loading = false;
    this.error = null;
    this.writable = false;
    // nothing may be written here, whoever asks (the listing's `read_only`: a PC's backup)
    this.readOnly = false;
    this.space = null;
    this.recycle = false;
    this.dirSizes = new Map();
    this.typeahead = { text: "", at: 0 };
    this.loadSeq = 0; // each load() takes a number: only the latest one shows
    this.infoTimer = 0;
    this.infoAbort = null;
    this.colCache = new Map(); // listings of the other columns, path → entries
    // "Group by" (details view): the list's rows, {slots, slotOf} (refilter), and the groups closed in this folder
    this.groups = null;
    this.closedGroups = new Set();
    this.colSeq = 0;
    this.nextSeq = 0;
    this.nextTimer = 0;
    this.build();
  }

  get state() {
    return { path: this.path, view: this.view, sort: this.sort };
  }

  // ---------- DOM ----------
  build() {
    this.el = h(`<section class="pane">
      <div class="toolbar">
        <button class="icon-btn b-back">${svg("back")}</button>
        <button class="icon-btn b-fwd">${svg("forward")}</button>
        <button class="icon-btn b-up">${svg("up")}</button>
        <button class="icon-btn b-refresh">${svg("refresh")}</button>
        <div class="crumbs"></div>
        <label class="filter-box">${svg("filter")}<input type="text" spellcheck="false"><span class="mode" role="button" aria-pressed="false">${svg("subdirs")}</span></label>
        <div class="seg views">
          <button data-v="list">${svg("list")}</button>
          <button data-v="grid">${svg("grid")}</button>
          <button data-v="columns">${svg("columns")}</button>
          <button class="b-flat">${svg("layers")}</button>
        </div>
        <button class="icon-btn b-hidden">${svg("eye")}</button>
        <button class="icon-btn b-split">${svg("split")}</button>
        <button class="icon-btn b-info">${svg("info")}</button>
        <div class="sep"></div>
        <button class="icon-btn b-new">${svg("plus")}</button>
        <button class="icon-btn b-more">${svg("more")}</button>
      </div>
      <div class="pane-main">
        <div class="view" tabindex="-1">
          <div class="mcols"></div>
          <div class="list-head"></div>
          <div class="scroller" tabindex="0"><div class="rows"></div></div>
          <div class="mnext"></div>
        </div>
        <div class="info-grip" role="separator" aria-orientation="vertical" tabindex="0" aria-valuemin="${INFO_MIN}" aria-label="${t("files.pane.resize_info_panel")}"></div>
        <aside class="info" hidden></aside>
      </div>
      <footer class="statusbar"></footer>
    </section>`);
    this.crumbsEl = $(".crumbs", this.el);
    this.filterInput = $(".filter-box input", this.el);
    this.headEl = $(".list-head", this.el);
    this.scroller = $(".scroller", this.el);
    this.rowsEl = $(".rows", this.el);
    this.infoEl = $(".info", this.el);
    this.gripInfo($(".info-grip", this.el));
    this.viewEl = $(".view", this.el);
    this.mcolsEl = $(".mcols", this.el);
    this.mnextEl = $(".mnext", this.el);
    this.statusEl = $(".statusbar", this.el);
    this.translateToolbar();

    $(".b-back", this.el).onclick = () => this.goBack();
    $(".b-fwd", this.el).onclick = () => this.goForward();
    $(".b-up", this.el).onclick = () => this.goUp();
    $(".b-refresh", this.el).onclick = () => this.reload();
    $(".b-hidden", this.el).onclick = () => this.app.toggleHidden();
    $(".b-split", this.el).onclick = () => this.app.toggleSplit();
    $(".b-info", this.el).onclick = () => this.app.toggleInfo();
    $(".b-new", this.el).onclick = (e) => this.app.newMenu(this, e.currentTarget);
    $(".b-more", this.el).onclick = (e) => this.app.moreMenu(this, e.currentTarget);
    this.el.querySelectorAll(".views button[data-v]").forEach((b) => (b.onclick = () => this.setView(b.dataset.v)));
    $(".b-flat", this.el).onclick = () => this.setFlat(!this.flat);
    // pressing the icon keeps the field focused: a closed field would close under the pointer
    $(".filter-box .mode", this.el).onmousedown = (e) => e.preventDefault();
    $(".filter-box .mode", this.el).onclick = (e) => {
      e.preventDefault();
      this.setSearchMode(!this.searchMode);
      this.filterInput.focus();
    };
    this.filterInput.oninput = () => this.onFilterInput();
    this.filterInput.onkeydown = (e) => {
      if (e.key === "Escape") {
        e.preventDefault();
        this.clearFilter();
        this.focus();
      } else if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
        // the items the filter or the search shows, selected
        e.preventDefault();
        this.focus();
        this.selectAll();
      } else if (e.key === "Enter") {
        e.preventDefault();
        const form = this.searchMode ? null : filterForm(this.filterInput.value.trim());
        if (form && "calc" in form) {
          if (form.calc !== null) copyText(String(form.calc));
        } else if (form?.jump) {
          // "]name": into the first folder the filter shows
          const dir = this.visible.find(isDirLike);
          if (dir) this.go(dir.path);
        } else if (this.searchMode) this.runSearch();
        else this.focus();
      } else if (e.key === "ArrowDown") {
        e.preventDefault();
        this.focus();
      }
      e.stopPropagation();
    };
    this.crumbsEl.addEventListener("click", (e) => {
      if (e.target === this.crumbsEl) this.editPath();
    });
    this.el.addEventListener("mousedown", () => this.app.activate(this), true);
    this.scroller.addEventListener("scroll", () => this.paint());
    // a new width (the window, the info panel) changes which columns have room: the header follows
    new ResizeObserver(() => {
      const cw = this.viewEl.clientWidth;
      if (cw !== this.headW && this.view === "list") {
        this.headW = cw;
        this.renderHead();
        this.paint(true);
      } else this.paint();
    }).observe(this.scroller);
    // the strip of the path, narrower or wider: which parent folders give way to "…"
    new ResizeObserver(() => this.fitCrumbs?.()).observe(this.crumbsEl);
    this.bindPointer();
    this.bindDrop();
  }

  focus() {
    this.scroller.focus({ preventScroll: true });
  }

  rowHeight() {
    const root = host.box;
    const key = `${root.dataset.size}/${root.dataset.density}`;
    if (rowCache.key !== key) rowCache = { key, height: parseFloat(getComputedStyle(root).getPropertyValue("--row")) || 30 };
    return rowCache.height;
  }

  // ---------- navigation ----------
  async go(path, { push = true, select } = {}) {
    // another folder: what was known of the last one's folders goes (a reload keeps it)
    this.kids = new Map();
    path = "/" + path.split("/").filter(Boolean).join("/");
    if (push && path !== this.path) {
      this.back.push(this.path);
      this.fwd = [];
    }
    const previous = this.path;
    this.path = path;
    // the navigation lock (Ctrl+Shift+L): the other pane makes the same move
    this.app.followLock?.(this, previous, path);
    if (prefs.perFolder) {
      // the folder's own view and sort, else the last ones used
      const own = prefs.folderViews[path];
      this.view = own?.view || prefs.view;
      this.sort = { ...(own?.sort || prefs.sort) };
    }
    this.flat = false;
    this.tree.clear();
    this.closedGroups.clear();
    this.clearFilter(false);
    this.sel.clear();
    // Shift+click and Shift+arrows start from the top, not from a row of the folder left
    this.cursor = this.anchor = 0;
    this.cursorShown = false;
    this.scroller.scrollTop = 0;
    await this.load();
    // another folder was asked for meanwhile: its own go() finishes the job
    if (this.path !== path) return;
    // going up selects the folder we came from, as file managers do
    const want = select || (previous.startsWith(path + "/") ? path + "/" + previous.slice(path.length + 1).split("/")[0] : null);
    if (want) this.selectPath(want);
    this.app.paneChanged(this);
  }

  goBack() {
    if (!this.back.length) return;
    this.fwd.push(this.path);
    this.go(this.back.pop(), { push: false });
  }

  goForward() {
    if (!this.fwd.length) return;
    this.back.push(this.path);
    this.go(this.fwd.pop(), { push: false });
  }

  goUp() {
    if (this.path === "/") return;
    this.go(parentOf(this.path));
  }

  async reload() {
    this.colCache.clear();
    this.colKey = null;
    const keep = new Set(this.sel);
    const cursorPath = this.visible[this.cursor]?.path;
    const anchorPath = this.visible[this.anchor]?.path;
    const path = this.path;
    const seq = this.loadSeq + 1;
    await this.load();
    // the pane went elsewhere (or was reloaded again) meanwhile: the old selection is not for it
    if (seq !== this.loadSeq || path !== this.path) return;
    if (this.flat) await this.runFlat();
    else if (this.search?.advanced) await this.runAdvanced(this.search.advanced);
    await this.reloadTree();
    if (seq !== this.loadSeq || path !== this.path) return;
    const shown = new Set(this.visible.map((e) => e.path));
    this.sel = new Set([...keep].filter((p) => shown.has(p)));
    const i = this.visible.findIndex((e) => e.path === cursorPath);
    if (i >= 0) this.cursor = i;
    // Shift+click and Shift+arrows extend from the same item, not from its old row number
    const a = this.visible.findIndex((e) => e.path === anchorPath);
    this.anchor = a >= 0 ? a : this.cursor;
    this.render();
  }

  async load() {
    // A→B→A: only the latest load may show, even for the same path
    const seq = ++this.loadSeq;
    this.kidsGen++;
    this.kidsAsked = new Set();
    const stale = () => seq !== this.loadSeq;
    this.loading = true;
    this.error = null;
    this.renderChrome();
    try {
      if (this.path === "/") {
        const shares = await this.app.freshShares();
        if (stale()) return;
        this.entries = shares.map((s) => ({
          name: s.name, kind: "d", size: 0, mtime: 0, mode: 0o755, path: "/" + s.name, share: s,
        }));
        this.forgetPlace();
      } else {
        const data = await api.list(this.path);
        if (stale()) return;
        this.entries = data.entries.map((e) => ({ ...e, path: joinPath(this.path, e.name) }));
        this.cacheColumn(this.path, this.entries);
        // the shares of an SMB server: like shared folders, not to be moved
        if (data.remote?.top) this.entries.forEach((e) => (e.share = { name: e.name, remote: true }));
        // the apps' folders: like shared folders, each made by its app
        if (data.apps) this.entries.forEach((e) => (e.share = { name: e.name, app: true }));
        // the PCs' backup folders: like shared folders too
        if (data.backups) this.entries.forEach((e) => (e.share = { name: e.name, backup: true }));
        this.remote = data.remote || null;
        // the NAS backups' versions: the job, version and snapshot of the folder, its path now
        this.nasMeta = data.nas_backups || null;
        this.writable = data.writable;
        this.readOnly = !!data.read_only;
        this.space = data.space;
        this.recycle = data.recycle;
        this.archive = null;
        if (data.inner !== undefined) {
          const root = data.inner ? this.path.slice(0, this.path.length - data.inner.length - 1) : this.path;
          rememberArchive(root);
          this.archive = { root, inner: data.inner };
        }
      }
    } catch (e) {
      if (stale()) return;
      this.entries = [];
      // nothing of the folder before stays: no writing offered, no free space, no "Archive"
      this.forgetPlace();
      this.error = e.message;
    } finally {
      if (!stale()) {
        this.loading = false;
        this.refilter();
        this.render();
      }
    }
  }

  /** What a listing tells about the folder (writable, read-only, space, bin, archive, server), back to nothing. */
  forgetPlace() {
    this.writable = false;
    this.readOnly = false;
    this.space = null;
    this.recycle = false;
    this.archive = null;
    this.remote = null;
  }

  // ---------- sorting, filtering ----------
  refilter() {
    const src = this.search ? this.search.results : this.entries;
    // a snapshot's own bookkeeping (local snapshots, the manifest) never shows
    let list = (prefs.showHidden ? src : src.filter((e) => !isHidden(e))).filter((e) => !isBackupInternal(e));
    const query = this.filter.trim();
    // "]folder", "/regex/", "*.mkv", "=1+2", "tag:name" (filterforms.js); a sum or a broken
    // regular expression filters nothing
    const form = query && !this.searchMode ? filterForm(query) : null;
    const inert = !!form && !form.match;
    const match = form?.match || ((e) => fuzzy(query, e.name));
    this.groups = null;
    const tree = this.treeOn() && this.tree.size > 0;
    this.depth = null;
    this.matches = new Map();
    if (query && this.searchMode) {
      // search results: mark the words the NAS matched
      const words = query.toLowerCase().split(/\s+/).filter((w) => w && !/[*?]/.test(w));
      for (const e of list) {
        const lower = e.name.toLowerCase();
        const positions = [];
        for (const w of words) {
          const at = lower.indexOf(w);
          if (at >= 0) for (let k = 0; k < w.length; k++) positions.push(at + k);
        }
        if (positions.length) this.matches.set(e.path, { positions });
      }
    } else if (query && !inert) {
      // the filter: fuzzy, as you type, ranked by relevance (or the filter's own forms)
      for (const e of list) {
        const m = match(e);
        if (m) this.matches.set(e.path, m);
      }
      // with folders opened in place, a folder stays when something inside it matches
      if (!tree) list = list.filter((e) => this.matches.has(e.path));
      if (!tree && !form && this.sort.key === "name" && this.sort.dir === 1) {
        // a click on a column header sorts the usual way instead
        this.visible = [...list].sort((a, b) => this.matches.get(b.path).score - this.matches.get(a.path).score || collator.compare(a.name, b.name));
        if (this.cursor >= this.visible.length) this.cursor = Math.max(0, this.visible.length - 1);
        return;
      }
    }
    const { key, dir } = this.sort;
    const sizeOf = (e) => (isDirLike(e) ? this.dirSizes.get(e.path)?.bytes ?? -1 : e.size);
    const byName = (a, b) => collator.compare(a.name, b.name);
    const pixels = (e) => {
      const m = mediaOf(e);
      return m?.w ? m.w * m.h : -1;
    };
    const cmp = {
      // a PC's snapshots by their time, newest first
      name: isPcFolder(this.path) ? (a, b) => compareSnapshots(a, b, byName) : byName,
      size: (a, b) => sizeOf(a) - sizeOf(b) || collator.compare(a.name, b.name),
      mtime: (a, b) => a.mtime - b.mtime || collator.compare(a.name, b.name),
      kind: (a, b) => collator.compare(kindLabel(a), kindLabel(b)) || collator.compare(a.name, b.name),
      mode: (a, b) => a.mode - b.mode || collator.compare(a.name, b.name),
      owner: (a, b) => collator.compare(a.owner || "", b.owner || "") || collator.compare(a.group || "", b.group || "") || collator.compare(a.name, b.name),
      dir: (a, b) => collator.compare(a.dir || "", b.dir || "") || collator.compare(a.name, b.name),
      btime: (a, b) => (a.btime ?? -1) - (b.btime ?? -1) || collator.compare(a.name, b.name),
      atime: (a, b) => (a.atime ?? -1) - (b.atime ?? -1) || collator.compare(a.name, b.name),
      // what is known so far: the rows read later are not sorted again until asked
      res: (a, b) => pixels(a) - pixels(b) || collator.compare(a.name, b.name),
      dur: (a, b) => (mediaOf(a)?.d ?? -1) - (mediaOf(b)?.d ?? -1) || collator.compare(a.name, b.name),
      git: (a, b) => GIT_ORDER.indexOf(this.gitOf(a) || "") - GIT_ORDER.indexOf(this.gitOf(b) || "") || collator.compare(a.name, b.name),
    }[key] || ((a, b) => collator.compare(a.name, b.name));
    // the backups' place: a job's newest version always first
    const pinned = (e) => (atVersions(e.path) && versionsPathLabel(e.path) ? 1 : 0);
    const sorted = (items) =>
      [...items].sort((a, b) => {
        const p = pinned(b) - pinned(a);
        if (p) return p;
        if (prefs.foldersFirst) {
          const d = (isDirLike(b) ? 1 : 0) - (isDirLike(a) ? 1 : 0);
          if (d) return d;
        }
        if (prefs.hiddenLast) {
          const d = (isHidden(a) ? 1 : 0) - (isHidden(b) ? 1 : 0);
          if (d) return d;
        }
        return cmp(a, b) * dir;
      });
    list = sorted(list);
    if (tree) {
      // each opened folder's items right under it, one level further in
      const fuzzyFilter = query && !this.searchMode && !inert;
      const depth = new Map();
      const out = [];
      const walk = (items, d) => {
        for (const e of items) {
          const start = out.length;
          out.push(e);
          if (d) depth.set(e.path, d);
          const kids = isDirLike(e) ? this.tree.get(e.path) : undefined;
          if (Array.isArray(kids)) {
            const shown = (prefs.showHidden ? kids : kids.filter((k) => !isHidden(k))).filter((k) => !isBackupInternal(k));
            if (fuzzyFilter)
              for (const k of shown) {
                const m = match(k);
                if (m) this.matches.set(k.path, m);
              }
            walk(sorted(shown), d + 1);
          }
          // filtered: a folder stays only when it, or something inside it, matches
          if (fuzzyFilter && !this.matches.has(e.path) && out.length === start + 1) {
            out.length = start;
            depth.delete(e.path);
          }
        }
      };
      walk(list, 0);
      list = out;
      this.depth = depth;
    }
    const by = this.groupKey();
    if (by) list = this.group(list, by);
    this.visible = list;
    if (this.cursor >= list.length) this.cursor = Math.max(0, list.length - 1);
  }

  /** How the details view groups this folder's items ("" for not at all), saved for each folder. */
  groupKey() {
    return (this.view === "list" && prefs.groupBy?.[this.path]) || "";
  }

  /** Groups this folder's items by `by` (type, date, size, initial; "" for none), remembered for the folder. */
  setGroup(by) {
    const cur = this.visible[this.cursor]?.path;
    const all = { ...prefs.groupBy };
    delete all[this.path];
    if (by) all[this.path] = by;
    const keys = Object.keys(all);
    for (const k of keys.slice(0, Math.max(0, keys.length - 500))) delete all[k];
    this.closedGroups.clear();
    save({ groupBy: all });
    this.refilter();
    const i = this.visible.findIndex((e) => e.path === cur);
    if (i >= 0) this.cursor = i;
    this.render();
    this.ensureVisible();
  }

  /** Opens or closes a group: the items of a closed one are out of the list (and of the selection's reach). */
  toggleGroup(id) {
    const cur = this.visible[this.cursor]?.path;
    if (this.closedGroups.has(id)) this.closedGroups.delete(id);
    else this.closedGroups.add(id);
    this.refilter();
    const i = this.visible.findIndex((e) => e.path === cur);
    this.cursor = i >= 0 ? i : Math.min(this.cursor, Math.max(0, this.visible.length - 1));
    this.anchor = Math.min(this.anchor, Math.max(0, this.visible.length - 1));
    this.render();
    this.renderStatus();
  }

  /** The group of a (top level) item: {id, label, order}; groups come by order, then label. */
  groupOf(e, by) {
    const folders = { id: "d", label: t("files.pane.folders"), order: 0 };
    if (by === "type") return isDirLike(e) ? folders : { id: `k:${kindLabel(e)}`, label: kindLabel(e), order: 1 };
    if (by === "size") {
      if (isDirLike(e)) return folders;
      if (!e.size) return { id: "s0", label: t("files.pane.grp_empty"), order: 1 };
      const limits = [16 * 1024, 1024 * 1024, 128 * 1024 * 1024, 1024 * 1024 * 1024];
      const k = limits.findIndex((l) => e.size < l);
      if (k < 0) return { id: "s5", label: t("files.pane.grp_over", { s: size(limits[3]) }), order: 6 };
      return { id: `s${k + 1}`, label: t("files.pane.grp_under", { s: size(limits[k]) }), order: k + 2 };
    }
    if (by === "date") {
      if (!(e.mtime > 0) || noDate(e.mtime)) return { id: "t-", label: t("files.pane.grp_no_date"), order: 9999 };
      const now = new Date();
      const day = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime() / 1000;
      // the week starts on Monday
      const week = day - ((now.getDay() + 6) % 7) * 86400;
      const month = new Date(now.getFullYear(), now.getMonth(), 1).getTime() / 1000;
      const year = new Date(now.getFullYear(), 0, 1).getTime() / 1000;
      const sec = e.mtime;
      if (sec >= day) return { id: "t0", label: t("files.pane.grp_today"), order: 0 };
      if (sec >= day - 86400) return { id: "t1", label: t("files.pane.grp_yesterday"), order: 1 };
      if (sec >= week) return { id: "t2", label: t("files.pane.grp_this_week"), order: 2 };
      if (sec >= month) return { id: "t3", label: t("files.pane.grp_this_month"), order: 3 };
      if (sec >= year) return { id: "t4", label: t("files.pane.grp_this_year"), order: 4 };
      const y = new Date(sec * 1000).getFullYear();
      // older years one by one, the latest first
      return { id: `y${y}`, label: String(y), order: 10 + Math.max(0, now.getFullYear() - y) };
    }
    // by initial: the first letter (a leading dot skipped), digits together, the rest under #
    const ch = [...e.name.replace(/^\.+/, "")][0] || "";
    if (/\p{L}/u.test(ch)) {
      const up = ch.toLocaleUpperCase(LOCALE);
      return { id: `i:${up}`, label: up, order: 1 };
    }
    if (/\p{N}/u.test(ch)) return { id: "i0", label: "0–9", order: 0 };
    return { id: "i#", label: "#", order: 2 };
  }

  /**
   * The list in groups: each top-level item with what is opened in place under it, the groups
   * by their order. Sets `this.groups`: `slots`, the rows top to bottom (a group's header
   * `{group, closed, count}`, or the index of an item in the list returned), and `slotOf`,
   * each item's row.
   */
  group(list, by) {
    const buckets = new Map();
    let current = null;
    for (const e of list) {
      if (!current || !this.depthOf(e)) {
        const g = this.groupOf(e, by);
        current = buckets.get(g.id);
        if (!current) buckets.set(g.id, (current = { ...g, items: [], count: 0 }));
        current.count++;
      }
      current.items.push(e);
    }
    const groups = [...buckets.values()].sort((a, b) => a.order - b.order || collator.compare(a.label, b.label));
    const out = [];
    const slots = [];
    const slotOf = [];
    for (const g of groups) {
      const closed = this.closedGroups.has(g.id);
      slots.push({ group: g, closed, count: g.count });
      if (closed) continue;
      for (const e of g.items) {
        slotOf.push(slots.length);
        slots.push(out.length);
        out.push(e);
      }
    }
    this.groups = { slots, slotOf };
    return out;
  }

  /** Whether item `i` comes right under a group's header. */
  firstOfGroup(i) {
    return !!this.groups && typeof this.groups.slots[this.groups.slotOf[i] - 1] === "object";
  }

  /** The top of item `i`'s row in the details view, in px. */
  rowTop(i) {
    return (this.groups ? (this.groups.slotOf[i] ?? i) : i) * this.rowHeight();
  }

  /** The rows of the details view, group headers included. */
  slotCount() {
    return this.groups ? this.groups.slots.length : this.visible.length;
  }

  /** The item whose row is at `y` px in the details view, -1 for a group's header or nothing. */
  rowAt(y) {
    const k = Math.floor(y / this.rowHeight());
    if (k < 0 || k >= this.slotCount()) return -1;
    if (!this.groups) return k;
    const v = this.groups.slots[k];
    return typeof v === "number" ? v : -1;
  }

  /** A group's header row: its arrow, its name and how many items it holds. */
  groupHTML(slot, top) {
    const label = t(slot.closed ? "files.pane.expand_group" : "files.pane.collapse_group");
    const g = slot.group;
    return `<div class="grp-row${slot.closed ? " closed" : ""}" data-g="${esc(g.id)}" role="button" tabindex="-1" aria-expanded="${!slot.closed}" aria-label="${esc(`${label}: ${g.label}`)}" title="${esc(label)}" style="top:${top}px"><span class="gchev">${svg("chev")}</span><span class="glabel">${esc(g.label)}</span><span class="gcount">${int(slot.count)}</span></div>`;
  }

  setSort(key) {
    if (this.sort.key === key) this.sort.dir = -this.sort.dir;
    else this.sort = { key, dir: ["mtime", "size", "btime", "atime", "res", "dur", "git"].includes(key) ? -1 : 1 };
    this.app.rememberSort(this.sort, this);
    const cur = this.visible[this.cursor]?.path;
    this.refilter();
    const i = this.visible.findIndex((e) => e.path === cur);
    if (i >= 0) this.cursor = i;
    this.render();
  }

  setView(view) {
    // the columns view is a folder at a time: the flat view goes
    if (view === "columns" && this.flat) this.setFlat(false);
    const cur = this.visible[this.cursor]?.path;
    this.view = view;
    // the folders opened in place show in the details view only
    if (this.tree.size || this.groups || prefs.groupBy?.[this.path]) {
      this.refilter();
      const i = this.visible.findIndex((e) => e.path === cur);
      this.cursor = i >= 0 ? i : Math.min(this.cursor, Math.max(0, this.visible.length - 1));
    }
    $(".empty-state", this.el)?.remove();
    this.app.rememberView(view, this);
    this.render();
    this.ensureVisible();
  }

  /** The filter box says what its text is: a regular expression that does not work, a sum's result. */
  filterState() {
    const q = this.filterInput.value.trim();
    const form = q && !this.searchMode ? filterForm(q) : null;
    const box = $(".filter-box", this.el);
    box.classList.toggle("bad", !!form?.bad);
    let out = $(".calc", box);
    const shown = !!form && "calc" in form;
    if (shown && !out) {
      out = h(`<span class="calc" title="${t("files.pane.enter_copies_result")}"></span>`);
      this.filterInput.after(out);
    }
    if (shown) out.textContent = form.calc === null ? "= …" : "= " + form.calc.toLocaleString(LOCALE, { maximumFractionDigits: 10 });
    else out?.remove();
  }

  onFilterInput() {
    this.filterState();
    this.filter = this.filterInput.value;
    if (this.searchMode) {
      clearTimeout(this.searchTimer);
      this.searchTimer = setTimeout(() => this.runSearch(), 220);
      return;
    }
    this.refilter();
    this.cursor = this.anchor = 0;
    this.sel.clear();
    this.render();
  }

  // ---------- folders opened in place (details view) ----------
  treeOn() {
    return prefs.expandFolders !== false && this.view === "list" && !this.search;
  }

  /** A folder that opens in place: a folder (or a link to one) the list route can read. */
  canOpen(e) {
    return !!e && this.treeOn() && isDirLike(e) && e.full === undefined && !isWholeBackup(e.path);
  }

  /** A folder known to show nothing inside (as hidden files are shown or not), not open in place. */
  holdsNothing(e) {
    const k = this.kids.get(e.path);
    return !!k && k.has === false && k.hidden === !!prefs.showHidden && !this.tree.has(e.path);
  }

  /** Asks which folders among the rows `first`..`last` of `list` show nothing inside: once per
   * load and per hidden-files setting, a moment later, for the rows still on screen then. */
  askKids(list, first, last) {
    if (!this.treeOn() || this.archive || this.path === "/" || isRemote(this.path)) return;
    const hidden = !!prefs.showHidden;
    const key = (e) => `${hidden ? 1 : 0}${e.path}`;
    const todo = list.slice(first, last).filter((e) => e.kind === "d" && !e.share && this.canOpen(e) && !isRemote(e.path) && !this.kidsAsked.has(key(e)));
    if (!todo.length) return;
    clearTimeout(this.kidsTimer);
    this.kidsTimer = setTimeout(() => {
      const shown = new Set(this.visible.slice(this.paintFirst || 0, this.paintLast || 0).map((e) => e.path));
      const gen = this.kidsGen;
      const byParent = new Map();
      for (const e of todo) {
        if (!shown.has(e.path) || this.kidsAsked.has(key(e))) continue;
        this.kidsAsked.add(key(e));
        const p = parentOf(e.path);
        if (!byParent.has(p)) byParent.set(p, []);
        byParent.get(p).push(baseName(e.path));
      }
      for (const [parent, names] of byParent) {
        api.empties(parent, names, hidden).then(
          (r) => {
            const empty = new Set(r.empty || []);
            let changed = false;
            for (const n of names) {
              const path = joinPath(parent, n);
              const was = this.kids.get(path);
              const has = !empty.has(n);
              if (!was || was.has !== has || was.hidden !== hidden) changed = true;
              this.kids.set(path, { has, gen, hidden });
            }
            if (changed) this.paint(true);
          },
          // an older worker without the route, a folder gone: the arrows stay
          () => {},
        );
      }
    }, 120);
  }

  /** Redraws after the tree changed, the cursor staying on its item (or on `at`). */
  retree(at) {
    const cur = at || this.visible[this.cursor]?.path;
    const anchorPath = this.visible[this.anchor]?.path;
    this.refilter();
    const i = this.visible.findIndex((e) => e.path === cur);
    if (i >= 0) this.cursor = i;
    const a = this.visible.findIndex((e) => e.path === anchorPath);
    this.anchor = a >= 0 ? a : this.cursor;
    if (this.sel.size) {
      const shown = new Set(this.visible.map((e) => e.path));
      this.sel = new Set([...this.sel].filter((p) => shown.has(p)));
    }
    this.render();
    this.ensureVisible();
    this.app.selectionChanged(this);
  }

  /** Opens or closes a folder in place; its items are read (as the user, the list route) the first time. */
  async toggleOpen(e, on = !this.tree.has(e.path)) {
    if (!this.canOpen(e)) return;
    if (!on) {
      if (!this.tree.has(e.path)) return;
      // closed with everything under it: nothing hidden stays selected or under the cursor
      const under = e.path + "/";
      for (const p of [...this.tree.keys()]) if (p === e.path || p.startsWith(under)) this.tree.delete(p);
      const cur = this.visible[this.cursor]?.path || "";
      return this.retree(cur.startsWith(under) ? e.path : cur);
    }
    if (this.tree.has(e.path)) return;
    this.tree.set(e.path, null);
    this.paint(true);
    try {
      const data = await api.list(e.path);
      if (!this.tree.has(e.path)) return;
      this.tree.set(e.path, data.entries.map((x) => ({ ...x, path: joinPath(e.path, x.name) })));
    } catch (err) {
      this.tree.delete(e.path);
      errorToast(err);
    }
    this.retree();
  }

  /** On reload: every opened folder is read again; one that is gone closes. */
  async reloadTree() {
    if (!this.tree.size) return;
    const paths = [...this.tree.keys()];
    const seq = this.loadSeq;
    const lists = await Promise.all(paths.map((p) => api.list(p).then((d) => d.entries, () => null)));
    // another folder was opened meanwhile: these are not its folders
    if (seq !== this.loadSeq) return;
    paths.forEach((p, k) => {
      if (lists[k]) this.tree.set(p, lists[k].map((x) => ({ ...x, path: joinPath(p, x.name) })));
      else this.tree.delete(p);
    });
    this.refilter();
  }

  /** Right: opens the folder, or goes into it; left: closes it, or goes to the one it is in. */
  treeKey(right) {
    const e = this.visible[this.cursor];
    if (!this.treeOn() || !e) return false;
    const open = Array.isArray(this.tree.get(e.path));
    if (right) {
      if (!this.canOpen(e)) return false;
      if (!this.tree.has(e.path)) this.toggleOpen(e, true);
      else if (open && this.depthOf(this.visible[this.cursor + 1]) > this.depthOf(e)) this.moveCursor(this.cursor + 1);
      return true;
    }
    if (this.tree.has(e.path)) {
      this.toggleOpen(e, false);
      return true;
    }
    if (!this.depthOf(e)) return false;
    const up = this.visible.findIndex((x) => x.path === parentOf(e.path));
    if (up >= 0) this.moveCursor(up);
    return true;
  }

  /** After renames ([old path, new name], in the order done): the opened folders and the
   * selection follow the new paths, those under a renamed folder too. */
  renamedPaths(done) {
    const move = renamer(done);
    if (this.tree.size) this.tree = new Map([...this.tree].map(([p, v]) => [move(p), v]));
    this.sel = new Set([...this.sel].map(move));
  }

  depthOf(e) {
    return (e && this.depth?.get(e.path)) || 0;
  }

  /** The items listed, less those inside a folder that is listed too: its copy carries them already. */
  outermost(list) {
    if (!this.depth?.size) return list;
    const dirs = new Set(list.filter(isDirLike).map((e) => e.path));
    return list.filter((e) => {
      for (let p = parentOf(e.path); p !== "/" && p !== this.path; p = parentOf(p)) if (dirs.has(p)) return false;
      return true;
    });
  }

  /** The flat view: every file below this folder in one list, with the folder each is in. */
  flatAllowed() {
    return this.path !== "/" && !this.archive && !isRemote(this.path) && !isBackupTop(this.path);
  }

  setFlat(on) {
    if (on && !this.flatAllowed()) {
      toast(t("files.pane.flat_view_nas_folders"));
      on = false;
    }
    if (on === this.flat) return;
    this.flat = on;
    // a list of files from many folders: never in columns
    if (on && this.view === "columns") {
      this.view = "list";
      this.app.rememberView("list", this);
    }
    this.searchMode = false;
    this.renderFilterMode();
    this.search?.controller?.abort();
    this.search = null;
    this.sel.clear();
    this.cursor = this.anchor = 0;
    if (on) this.runFlat();
    else {
      this.refilter();
      this.render();
    }
    this.app.paneChanged(this);
  }

  /** Reads the flat view's files (the search route with files=1); the filter stays fuzzy, on them. */
  async runFlat() {
    this.search?.controller?.abort();
    const controller = new AbortController();
    const flat = { flat: true, query: "", results: [], partial: false, controller, running: true };
    this.search = flat;
    this.loading = true;
    this.refilter();
    this.render();
    try {
      const r = await api.search(this.path, "*", controller.signal, { files: 1, limit: 50000, budget: 40 });
      if (this.search !== flat) return;
      flat.results = r.hits.map((hit) => {
        const dir = hit.dir ? joinPath(this.path, hit.dir) : this.path;
        return { ...hit, dir: hit.dir || ".", path: joinPath(dir, hit.name) };
      });
      flat.partial = r.partial;
      flat.scanned = r.scanned;
    } catch (e) {
      if (e.name !== "AbortError") errorToast(e);
    } finally {
      if (this.search === flat) {
        flat.running = false;
        this.loading = false;
        this.refilter();
        this.render();
      }
    }
  }

  /** The advanced search's results (Ctrl+Alt+F, `spec`: the find route's parameters), shown like a search's; the filter stays fuzzy, on them. */
  async runAdvanced(spec) {
    this.flat = false;
    this.searchMode = false;
    this.renderFilterMode();
    this.filterInput.value = "";
    this.filterState();
    this.filter = "";
    this.search?.controller?.abort();
    const controller = new AbortController();
    const found = { advanced: spec, query: "", results: [], partial: false, controller, running: true };
    this.search = found;
    this.sel.clear();
    this.cursor = this.anchor = 0;
    this.loading = true;
    this.refilter();
    this.render();
    this.app.paneChanged(this);
    try {
      const r = await api.find(this.path, spec, controller.signal);
      if (this.search !== found) return;
      found.results = r.hits.map((hit) => {
        const dir = hit.dir ? joinPath(this.path, hit.dir) : this.path;
        return { ...hit, dir: hit.dir || ".", path: joinPath(dir, hit.name) };
      });
      found.partial = r.partial;
      found.scanned = r.scanned;
    } catch (e) {
      if (e.name !== "AbortError") errorToast(e);
    } finally {
      if (this.search === found) {
        found.running = false;
        this.loading = false;
        this.refilter();
        this.render();
      }
    }
  }

  setSearchMode(on) {
    if (on) this.flat = false;
    if (on && isRemote(this.path)) {
      toast(t("files.pane.remote_connections_folder_filter_only"));
      on = false;
    }
    this.searchMode = on;
    this.renderFilterMode();
    if (!on) {
      this.search?.controller?.abort();
      this.search = null;
    }
    this.onFilterInput();
  }

  async runSearch() {
    const q = this.filter.trim();
    this.search?.controller?.abort();
    if (!q || this.path === "/") {
      this.search = null;
      this.refilter();
      this.render();
      return;
    }
    const controller = new AbortController();
    this.search = { query: q, results: [], partial: false, controller, running: true };
    this.loading = true;
    this.render();
    try {
      const r = await api.search(this.path, q, controller.signal);
      if (this.search?.controller !== controller) return;
      this.search.results = r.hits.map((hit) => {
        const dir = hit.dir ? joinPath(this.path, hit.dir) : this.path;
        return { ...hit, dir: hit.dir || ".", path: joinPath(dir, hit.name) };
      });
      this.search.partial = r.partial;
      this.search.scanned = r.scanned;
    } catch (e) {
      if (e.name !== "AbortError") errorToast(e);
    } finally {
      if (this.search?.controller === controller) {
        this.search.running = false;
        this.loading = false;
        this.cursor = this.anchor = 0;
        this.refilter();
        this.render();
      }
    }
  }

  clearFilter(render = true) {
    // the flat view: Escape clears the filter first, and leaves the view the next time
    if (this.flat && render) {
      if (this.filter) {
        this.filterInput.value = "";
        this.filterState();
        this.filter = "";
        this.refilter();
        this.render();
        return;
      }
      return this.setFlat(false);
    }
    this.filterInput.value = "";
    this.filterState();
    this.filter = "";
    this.search?.controller?.abort();
    this.search = null;
    if (this.searchMode) {
      this.searchMode = false;
      this.renderFilterMode();
    }
    if (render) {
      this.refilter();
      this.render();
    }
  }

  // ---------- selection ----------
  selected() {
    const list = this.outermost(this.visible.filter((e) => this.sel.has(e.path)));
    if (list.length) return list;
    const cur = this.visible[this.cursor];
    return cur && this.sel.size === 0 && this.cursorShown ? [cur] : [];
  }

  /** What an action applies to: the selection, or the item under the cursor. */
  targets() {
    const list = this.outermost(this.visible.filter((e) => this.sel.has(e.path)));
    if (list.length) return list;
    const cur = this.visible[this.cursor];
    return cur ? [cur] : [];
  }

  selectPath(path) {
    const i = this.visible.findIndex((e) => e.path === path);
    if (i < 0) return;
    this.cursor = this.anchor = i;
    this.sel = new Set([path]);
    this.render();
    this.ensureVisible();
  }

  selectAll() {
    this.sel = new Set(this.visible.map((e) => e.path));
    this.render();
  }

  invertSelection() {
    this.sel = new Set(this.visible.filter((e) => !this.sel.has(e.path)).map((e) => e.path));
    this.render();
  }

  moveCursor(to, { extend = false, toggle = false } = {}) {
    if (!this.visible.length) return;
    to = Math.max(0, Math.min(this.visible.length - 1, to));
    this.cursor = to;
    this.cursorShown = true;
    if (extend) {
      const [a, b] = [Math.min(this.anchor, to), Math.max(this.anchor, to)];
      this.sel = new Set(this.visible.slice(a, b + 1).map((e) => e.path));
    } else if (!toggle) {
      this.anchor = to;
      this.sel = new Set([this.visible[to].path]);
    }
    this.paint();
    this.ensureVisible();
    this.renderStatus();
    this.app.selectionChanged(this);
  }

  toggleAtCursor() {
    const e = this.visible[this.cursor];
    if (!e) return;
    if (this.sel.has(e.path)) this.sel.delete(e.path);
    else this.sel.add(e.path);
    this.paint();
    this.renderStatus();
    this.app.selectionChanged(this);
  }

  pageSize() {
    const rh = this.view === "grid" ? this.tileH : this.rowHeight();
    return Math.max(1, Math.floor(this.scroller.clientHeight / rh) - 1) * (this.view === "grid" ? this.perRow : 1);
  }

  ensureVisible() {
    const i = this.cursor;
    let top;
    let hgt;
    if (this.view === "grid") {
      top = Math.floor(i / this.perRow) * this.tileH;
      hgt = this.tileH;
    } else {
      hgt = this.rowHeight();
      top = this.rowTop(i);
      // the first item of a group brings its header into view too
      if (this.firstOfGroup(i)) {
        top -= hgt;
        hgt *= 2;
      }
    }
    const s = this.scroller;
    if (top < s.scrollTop) s.scrollTop = top;
    else if (top + hgt > s.scrollTop + s.clientHeight) s.scrollTop = top + hgt - s.clientHeight;
  }

  /** Type to jump: the next name that starts with what was typed. */
  typeAhead(ch) {
    const now = Date.now();
    this.typeahead.text = now - this.typeahead.at > 900 ? ch : this.typeahead.text + ch;
    this.typeahead.at = now;
    const q = this.typeahead.text.toLowerCase();
    const n = this.visible.length;
    const start = this.typeahead.text.length === 1 ? this.cursor + 1 : this.cursor;
    for (let k = 0; k < n; k++) {
      const i = (start + k) % n;
      if (this.visible[i].name.toLowerCase().startsWith(q)) return this.moveCursor(i);
    }
  }

  // ---------- rendering ----------
  translateToolbar() {
    for (const [selector, key, shortcut] of TOOLBAR_TITLES) {
      const label = t(key);
      $(selector, this.el).title = shortcut ? label + " (" + keyText(shortcut) + ")" : label;
    }
    const flat = $(".b-flat", this.el);
    flat.setAttribute("aria-label", t("files.menus.flat_view"));
    this.renderFlatTitle(flat);
    $(".filter-box .mode", this.el).setAttribute("aria-label", t("files.pane.subfolders"));
    this.renderFilterMode();
  }

  renderFilterMode() {
    const mode = $(".filter-box .mode", this.el);
    mode.classList.toggle("on", this.searchMode);
    mode.setAttribute("aria-pressed", String(this.searchMode));
    this.filterInput.placeholder = this.searchMode
      ? t("files.pane.search_in_p", { p: baseName(this.path) || t("files.pane.all_folders") })
      : t("files.pane.filter");
    this.filterInput.title = this.searchMode ? "" : t("files.pane.filter_forms_tip");
  }

  renderFlatTitle(button) {
    button.disabled = !this.flatAllowed();
    button.title = button.disabled
      ? t("files.pane.flat_view_nas_folders")
      : t("files.menus.flat_view") + " (" + keyText("Ctrl+Shift+F") + ")";
  }

  render() {
    this.renderChrome();
    this.renderHead();
    this.paint(true);
    this.renderStatus();
    this.renderInfo();
    this.renderColumns();
  }

  renderChrome() {
    $(".b-back", this.el).disabled = !this.back.length;
    $(".b-fwd", this.el).disabled = !this.fwd.length;
    $(".b-up", this.el).disabled = this.path === "/";
    // the flat view lights up instead of the view under it
    this.el.querySelectorAll(".views button[data-v]").forEach((b) => b.classList.toggle("on", !this.flat && b.dataset.v === this.view));
    const flatBtn = $(".b-flat", this.el);
    flatBtn.classList.toggle("on", this.flat);
    flatBtn.setAttribute("aria-pressed", String(this.flat));
    // a button that cannot be pressed says why
    this.renderFlatTitle(flatBtn);
    const hb = $(".b-hidden", this.el);
    hb.classList.toggle("on", prefs.showHidden);
    hb.innerHTML = svg(prefs.showHidden ? "eye" : "eyeOff");
    $(".b-info", this.el).classList.toggle("on", prefs.info);
    $(".b-split", this.el).classList.toggle("on", this.app.isSplit());
    if (!this.editingPath) this.renderCrumbs();
    let bar = $(".loading-bar", this.el);
    if (this.loading && !bar) $(".view", this.el).append(h(`<div class="loading-bar"></div>`));
    if (!this.loading && bar) bar.remove();
  }

  renderCrumbs() {
    const parts = this.path.split("/").filter(Boolean);
    const name = (label) => `<span class="crumb-name">${esc(label)}</span>`;
    let html = `<button class="crumb" data-path="/"><i class="gi keep">${shareGlyph("homes")}</i>${name(t("files.common.nas"))}</button>`;
    let acc = "";
    if (isRemote(this.path)) {
      // a connection starts its own trail, under its name
      acc = "/" + parts.shift();
      html = `<button class="crumb" data-path="${esc(acc)}"><i class="gi keep">${connGlyph(this.app.connOf(acc))}</i>${name(this.app.connName(acc))}</button>`;
    }
    for (const p of parts) {
      acc += "/" + p;
      const label = acc === APPS_PATH ? t("files.common.app_data") : acc === BACKUPS_PATH ? t("files.common.backups") : pathLabel(acc) || p;
      html += `<span class="crumb-sep">${svg("chev")}</span><button class="crumb" data-path="${esc(acc)}">${name(label)}</button>`;
    }
    this.crumbsEl.innerHTML = html;
    const crumbs = [...this.crumbsEl.querySelectorAll(".crumb")];
    crumbs.forEach((b) => {
      b.onclick = () => {
        this.go(b.dataset.path);
        // the crumbs are drawn again and the one clicked goes with them: the keys go to the list
        this.focus();
      };
      this.app.makeDropTarget(b, () => b.dataset.path, null, { here: () => this.path, open: (d) => this.go(d) });
    });
    // the folder shown keeps its full name on hover, should it be cut
    const last = crumbs[crumbs.length - 1];
    const label = (b) => b.querySelector(".crumb-name").textContent;
    last.title = label(last);
    // a path too long for the strip: the folders from the left give way to a "…" that lists
    // them, nearest first, until the rest fits; the folder shown always stays, cut at the
    // end when even it alone does not fit. Measured again once laid out: right after a load
    // it may not be yet.
    const more = h(`<button class="crumb crumb-more" hidden>${svg("more")}</button>`);
    more.title = t("files.pane.parent_folders");
    more.setAttribute("aria-label", more.title);
    this.crumbsEl.prepend(more);
    more.onclick = (e) => {
      e.stopPropagation();
      const r = more.getBoundingClientRect();
      const hidden = crumbs.filter((b) => b.hidden).reverse();
      openMenu(r.left, r.bottom + 2, hidden.map((b) => ({ label: label(b), action: () => (this.go(b.dataset.path), this.focus()) })));
    };
    const fit = () => {
      const el = this.crumbsEl;
      if (!el.isConnected) return;
      el.scrollLeft = 0;
      for (const n of el.children) n.hidden = false;
      more.hidden = true;
      // measured at its full width: the parents give way before the folder shown is cut;
      // a crumb hidden takes the separator after it along
      last.style.flexShrink = "0";
      const over = () => el.scrollWidth - el.clientWidth > 2;
      if (over()) {
        more.hidden = false;
        for (const b of crumbs.slice(0, -1)) {
          if (!over()) break;
          b.hidden = true;
          if (b.nextElementSibling?.classList.contains("crumb-sep")) b.nextElementSibling.hidden = true;
        }
      }
      last.style.flexShrink = "";
    };
    this.fitCrumbs = fit;
    fit();
    requestAnimationFrame(fit);
  }

  editPath() {
    this.editingPath = true;
    const input = h(`<input class="path-input" spellcheck="false" value="${esc(this.path)}">`);
    this.crumbsEl.replaceWith(input);
    input.focus();
    input.select();
    const done = (go) => {
      if (!this.editingPath) return;
      this.editingPath = false;
      input.replaceWith(this.crumbsEl);
      this.renderCrumbs();
      // \\server\share, smb://, sftp://, /volume1/share…: the app knows where they go
      if (!go) return;
      // the field is gone: the keys go to the list again
      this.focus();
      if (input.value.trim()) this.app.goAddress(input.value.trim(), this);
    };
    input.onkeydown = (e) => {
      e.stopPropagation();
      if (e.key === "Enter") done(true);
      if (e.key === "Escape") done(false), this.focus();
    };
    input.onblur = () => done(false);
  }

  columns() {
    if (this.view === "columns") return [{ key: "name", label: "files.common.name", width: "minmax(0, 1fr)" }];
    // a search or the flat view adds the Folder column: it gives way first, Name next; on a
    // phone Name gives up 40 px more
    const width = this.listWidth();
    const nameMin = (this.search ? 120 : 160) - (width && width < 480 ? 40 : 0);
    const cols = [{ key: "name", label: "files.common.name", width: `minmax(${nameMin}px, 1fr)` }];
    if (this.search) cols.push({ key: "dir", label: "files.common.folder", width: "minmax(70px, .6fr)", cls: "" });
    const wanted = Object.keys(COLS).filter((key) => prefs.columns[key]);
    // Every column shown whole, never scrolled sideways. Beside Name (and Folder) at their
    // minimum, each column narrows down to its own (colMin); when those no longer fit, the
    // columns give way one at a time, Type first and Size last (DROP_ORDER).
    const room = width ? width - nameMin - (this.search ? 70 + 12 : 0) : Infinity;
    const shown = new Set(wanted);
    const need = () => [...shown].reduce((n, key) => n + colMin(key) + 12, 0);
    for (const key of DROP_ORDER) if (need() > room) shown.delete(key);
    // a column narrowed by hand keeps its width; one widened by hand takes what is left
    const base = (key) => Math.min(prefs.colWidths?.[key] || Infinity, colDefault(key, this));
    let left = room - [...shown].reduce((n, key) => n + base(key) + 12, 0);
    for (const key of wanted) {
      if (!shown.has(key)) continue;
      let w = base(key);
      const saved = prefs.colWidths?.[key];
      if (saved > w) {
        const more = Math.min(saved - w, Math.max(0, Math.min(480 - w, left)));
        w += more;
        left -= more;
      }
      // from its minimum to its width: the grid gives the columns their width first, then
      // Name the rest; short of room they shrink together, Name staying at its minimum
      cols.push({ key, ...COLS[key], width: `minmax(${Math.min(colMin(key), w)}px, ${w}px)`, resizable: true });
    }
    this.colLeft = left;
    // the Name column's room: its minimum plus its share of what is left (Folder takes .6 of it)
    this.nameRoom = Number.isFinite(left) ? nameMin + Math.max(0, left) / (this.search ? 1.6 : 1) : Infinity;
    return cols;
  }

  /** The list's room for its columns: the view (the info panel is beside it) less the rows' padding and the scrollbar; 0 before it is laid out. */
  listWidth() {
    const w = this.viewEl.clientWidth;
    return w ? w - 2 * (this.strip() + 13) - (this.scroller.offsetWidth - this.scroller.clientWidth) : 0;
  }

  /** The empty space on each side of the rows, in px (--strip in app.css). */
  strip() {
    return parseFloat(getComputedStyle(this.viewEl).getPropertyValue("--strip")) || 0;
  }

  /**
   * The widest a resizable column now `w` px wide may be: saved widths follow the user to
   * every screen, and must not squeeze the Name column below its minimum nor push a column out.
   */
  colMax(w) {
    return Math.max(48, Math.min(480, w + (Number.isFinite(this.colLeft) ? this.colLeft : 480)));
  }

  renderHead() {
    this.barWidth = null;
    const grid = this.view === "list";
    this.headEl.hidden = !grid;
    const cols = (this.cols = this.columns());
    this.template = cols.map((c) => c.width).join(" ");
    if (!grid) return;
    this.headEl.style.gridTemplateColumns = this.template;
    this.headEl.innerHTML = cols
      .map((c) => {
        const arrow = this.sort.key === c.key ? `<span class="arrow">${this.sort.dir > 0 ? "▲" : "▼"}</span>` : "";
        const grip = c.resizable
          ? `<span class="col-grip" data-r="${c.key}" role="separator" aria-orientation="vertical" tabindex="0" aria-valuemin="48" aria-label="${esc(t("files.pane.resize_column", { column: t(c.label) }))}"></span>`
          : "";
        return `<div data-k="${c.key}" class="${/(^| )r( |$)/.test(c.cls || "") ? "r" : ""}">${grip}<span class="lbl">${t(c.label)}</span>${arrow}</div>`;
      })
      .join("");
    this.headEl.querySelectorAll("div").forEach((d) => (d.onclick = () => this.setSort(d.dataset.k)));
    this.headEl.querySelectorAll(".col-grip").forEach((g) => this.gripColumn(g, cols));
    this.headEl.oncontextmenu = (e) => {
      e.preventDefault();
      this.app.columnsMenu(e.clientX, e.clientY, this);
    };
  }

  /**
   * A column's left edge in the list header: dragging it sets the column's width (the name
   * column takes what is left), double-clicking it goes back to the default width.
   */
  gripColumn(grip, cols) {
    const key = grip.dataset.r;
    let w = Math.round(grip.parentElement.getBoundingClientRect().width);
    // widening stops at the room left; a column already wider is never snapped narrower
    const max = Math.max(this.colMax(w), w);
    grip.setAttribute("aria-valuemax", max);
    grip.setAttribute("aria-valuenow", w);
    const resize = (nw) => {
      w = Math.round(Math.min(max, Math.max(48, nw)));
      grip.setAttribute("aria-valuenow", w);
      this.template = cols.map((c) => (c.key === key ? `${w}px` : c.width)).join(" ");
      this.headEl.style.gridTemplateColumns = this.template;
      this.el.querySelectorAll(".row").forEach((r) => (r.style.gridTemplateColumns = this.template));
    };
    const store = () => {
      if (w !== prefs.colWidths?.[key]) save({ colWidths: { ...prefs.colWidths, [key]: w } });
    };
    grip.onclick = (e) => e.stopPropagation();
    grip.ondblclick = (e) => {
      e.stopPropagation();
      const { [key]: _, ...rest } = prefs.colWidths || {};
      save({ colWidths: rest });
    };
    // the separator is the column's left edge: Left moves it left and widens the column
    let timer = 0;
    grip.onkeydown = (e) => {
      const step = e.shiftKey ? 32 : 8;
      if (e.key === "ArrowLeft") resize(w + step);
      else if (e.key === "ArrowRight") resize(w - step);
      else return;
      e.preventDefault();
      e.stopPropagation();
      clearTimeout(timer);
      // saving repaints the header: keep the focus on this separator
      timer = setTimeout(() => {
        store();
        this.headEl.querySelector(`.col-grip[data-r="${key}"]`)?.focus();
      }, 600);
    };
    grip.onblur = () => {
      if (timer) {
        clearTimeout(timer);
        timer = 0;
        store();
      }
    };
    grip.onpointerdown = (e) => {
      if (e.button !== 0) return;
      e.preventDefault();
      e.stopPropagation();
      grip.setPointerCapture(e.pointerId);
      const x0 = e.clientX;
      const w0 = w;
      // the columns are right of the name: dragging the left edge to the left widens it
      grip.onpointermove = (ev) => resize(w0 + x0 - ev.clientX);
      grip.onpointerup = grip.onpointercancel = () => {
        grip.onpointermove = grip.onpointerup = grip.onpointercancel = null;
        if (w !== w0) store();
      };
    };
  }

  /** Draws the rows (or tiles) in view, and only those. */
  paint(full = false) {
    const list = this.visible;
    const s = this.scroller;
    let empty = $(".empty-state", this.el);
    if (!list.length && !this.loading) {
      const msg = this.error
        ? `<div style="color:var(--crit)">${esc(this.error)}</div>`
        : this.search
          ? t("files.pane.no_results")
          : this.filter
            ? t("files.pane.nothing_matches_filter")
            : t("files.pane.empty_folder");
      const html = `<div><i class="gi">${glyph({ kind: "d", name: "" })}</i>${msg}</div>`;
      // in columns the message stays in the column of this folder
      if (!empty) (this.view === "columns" ? this.scroller : this.viewEl).append(h(`<div class="empty-state">${html}</div>`));
      else empty.innerHTML = html;
    } else if (empty) empty.remove();

    if (this.view === "grid") return this.paintGrid(full);
    // the header stops where the rows do: before the scrollbar
    const bar = s.offsetWidth - s.clientWidth;
    if (bar !== this.barWidth) {
      this.barWidth = bar;
      this.headEl.style.paddingRight = `calc(var(--strip) + ${13 + bar}px)`;
    }
    const rh = this.rowHeight();
    this.rowsEl.className = "rows";
    // the rows: the items, and the groups' headers between them (groups)
    const n = this.slotCount();
    const slots = this.groups?.slots;
    this.rowsEl.style.height = n * rh + "px";
    const first = Math.max(0, Math.floor(s.scrollTop / rh) - 8);
    const last = Math.min(n, Math.ceil((s.scrollTop + s.clientHeight) / rh) + 8);
    // the same rows as last time: only selection, cursor and cut change, so the
    // nodes stay (rebuilding them under the mouse breaks double clicks)
    const key = `l:${first}:${last}:${n}:${this.template}:${rh}`;
    if (!full && key === this.paintKey && list === this.paintList) return this.refreshMarks();
    this.paintKey = key;
    this.paintList = list;
    const cols = this.cols || this.columns();
    const cut = this.app.cutPaths();
    let html = "";
    // the items drawn, first…last
    let from = -1;
    let to = -1;
    for (let k = first; k < last; k++) {
      const i = slots ? slots[k] : k;
      if (typeof i !== "number") {
        html += this.groupHTML(i, k * rh);
        continue;
      }
      if (from < 0) from = i;
      to = i + 1;
      const e = list[i];
      const cls = ["row", isHidden(e) ? "hidden-file" : "", this.sel.has(e.path) ? "sel" : "", i === this.cursor ? "cursor" : "", cut.has(e.path) ? "cut" : ""].join(" ");
      html += `<div class="${cls}" data-i="${i}" draggable="true" style="top:${k * rh}px;grid-template-columns:${this.template}">`;
      for (const c of cols) html += this.cell(e, c, i);
      html += `</div>`;
    }
    this.rowsEl.innerHTML = html;
    this.paintFirst = Math.max(0, from);
    this.paintLast = Math.max(0, to);
    this.askKids(list, this.paintFirst, this.paintLast);
    this.askMedia(list, this.paintFirst, this.paintLast);
    this.askGit();
  }

  cell(e, c, i) {
    switch (c.key) {
      case "name": {
        const link = e.kind === "l" ? `<span class="link-target">→</span>` : "";
        // the volume by its name (never its mount path); the home is under "Personal" already.
        // Only where Name has room for both: on a phone or in a narrow pane the badge would
        // squeeze the name to a letter, and the name is what tells the shares apart
        const share = e.share?.volume && !e.share.home && !(this.nameRoom < NAME_ROOM_FOR_BADGE) ? `<span class="si-badge" style="margin-left:6px">${esc(this.app.volumeTitle(e.share.volume).title)}</span>` : "";
        const m = this.matches?.get(e.path);
        // a PC's snapshot: its subvolume, then its short date (the real name in the tooltip)
        const parts = !m && entryParts(e);
        if (parts) return `<div class="cell name-cell" title="${esc(e.name)}">${iconHTML(e)}<span class="nm ${colorClass(e)}"><strong>${esc(parts.what)}</strong> <span class="nm-when">${esc(parts.when)}</span></span></div>`;
        // the backups' place: the newest version and a USB drive's job by their labels
        const label = !m && atVersions(e.path) ? versionsEntryLabel(e) : null;
        return `<div class="cell name-cell"${label ? ` title="${esc(e.name)}"` : ""}>${this.twisty(e, i)}${iconHTML(e)}<span class="nm ${colorClass(e)}">${m ? highlight(e.name, m.positions, esc) : esc(label || e.name)}</span>${link}${marksHTML(e, !(this.nameRoom < NAME_ROOM_FOR_BADGE))}${share}</div>`;
      }
      case "dir":
        return `<div class="cell" style="color:var(--muted)" title="${esc(e.dir)}">${esc(e.dir)}</div>`;
      case "mode":
        return `<div class="cell ${c.cls}">${this.modeHTML(e)}</div>`;
      case "size": {
        if (isDirLike(e)) {
          const u = this.dirSizes.get(e.path);
          return `<div class="cell ${c.cls}">${u ? this.sizeHTML(u.bytes) + (u.partial ? "+" : "") : '<span class="dash">-</span>'}</div>`;
        }
        return `<div class="cell ${c.cls}">${this.sizeHTML(e.size)}</div>`;
      }
      case "mtime": {
        // a PC's snapshot: when the PC took it (the name's time), not when it arrived
        const taken = entryTime(e);
        if (taken) return `<div class="cell ${c.cls}" title="${esc(taken)}">${esc(entryTime(e, true))}</div>`;
        return `<div class="cell ${c.cls}${prefs.todayHighlight && isToday(e.mtime) ? " today" : ""}" title="${esc(dateTime(e.mtime))}">${esc(prefs.relativeDates ? relative(e.mtime, prefs.fullDates) : ezaDate(e.mtime, prefs.fullDates))}</div>`;
      }
      case "kind":
        return `<div class="cell" style="color:var(--muted)">${esc(kindLabel(e))}</div>`;
      case "btime":
      case "atime": {
        const sec = e[c.key];
        if (!sec || atBackups(this.path) || atVersions(this.path)) return `<div class="cell ${c.cls}"></div>`;
        return `<div class="cell ${c.cls}" title="${esc(dateTime(sec))}">${esc(prefs.relativeDates ? relative(sec, prefs.fullDates) : ezaDate(sec, prefs.fullDates))}</div>`;
      }
      case "res":
      case "dur":
        return `<div class="cell ${c.cls}">${this.mediaText(e, c.key)}</div>`;
      case "git": {
        const g = this.gitOf(e);
        return `<div class="cell ${c.cls}">${g ? `<span class="g-${GIT_ORDER.indexOf(g)}">${esc(g)}</span>` : ""}</div>`;
      }
      case "owner": {
        // user and group on one line: narrower, the group drops out first, then the user is cut;
        // nobody in particular owns a backup's or an archive's items
        if (e.owner == null || atBackups(this.path) || atVersions(this.path)) return `<div class="cell ${c.cls}"></div>`;
        const group = e.group != null ? `<span class="g">:${esc(e.group)}</span>` : "";
        return `<div class="cell ${c.cls}" title="${esc(e.owner)}${e.group != null ? `:${esc(e.group)}` : ""}"><span class="u">${esc(e.owner)}</span>${group}</div>`;
      }
    }
    return "";
  }

  /** The Resolution (w×h) or Duration (a clock) of a file, as far as known. */
  mediaText(e, key) {
    const m = mediaOf(e);
    if (key === "res") return m?.w ? `${m.w}×${m.h}` : "";
    return m?.d ? esc(clock(m.d)) : "";
  }

  /** The Git state of an item of the folder shown (the letter of `git status --short`), or "". */
  gitOf(e) {
    return (this.gitStates && parentOf(e.path) === this.path && this.gitStates.get(e.name)) || "";
  }

  /**
   * The Resolution and Duration of the files in rows first…last, while one of those columns is
   * shown: asked once each (then kept by path, date and size), a batch at a time; scrolling on
   * cancels the batch that has not answered yet.
   */
  askMedia(list, first, last) {
    if (!this.cols?.some((c) => c.key === "res" || c.key === "dur")) return;
    if (this.archive || isRemote(this.path) || atBackups(this.path) || atVersions(this.path)) return;
    clearTimeout(this.mediaTimer);
    this.mediaTimer = setTimeout(() => {
      const want = [];
      for (let i = first; i < last && want.length < MEDIA_ASK_MAX; i++) {
        const e = list[i];
        if (e && e.kind === "f" && MEDIA_COL_EXT.test(e.name) && !mediaCols.has(mediaKey(e))) want.push(e);
      }
      const keys = want.map(mediaKey).join("\n");
      if (this.mediaRun?.keys === keys) return;
      this.mediaRun?.controller.abort();
      this.mediaRun = null;
      if (!want.length) return;
      const run = (this.mediaRun = { keys, controller: new AbortController() });
      const onLine = (line) => {
        const e = line.i == null ? null : want[line.i];
        if (!e) return;
        const { i, ...v } = line;
        rememberMedia(e, v);
        this.fillMedia(e);
      };
      api
        .mediaColumns(want.map((e) => e.path), onLine, run.controller.signal)
        .catch(() => {})
        .finally(() => {
          if (this.mediaRun === run) this.mediaRun = null;
        });
    }, 120);
  }

  /** A file's Resolution and Duration cells, already drawn, filled in once known. */
  fillMedia(e) {
    if (this.view !== "list") return;
    for (const row of this.rowsEl.children) {
      if (this.visible[+row.dataset.i] !== e) continue;
      const rs = row.querySelector(".cell.rs");
      if (rs) rs.innerHTML = this.mediaText(e, "res");
      const du = row.querySelector(".cell.du");
      if (du) du.innerHTML = this.mediaText(e, "dur");
    }
  }

  /** The Git states of the folder's items, once for each listing, while the Git column is shown. */
  askGit() {
    if (!this.cols?.some((c) => c.key === "git")) return;
    if (this.gitFor === this.entries) return;
    this.gitFor = this.entries;
    this.gitStates = null;
    this.gitAbort?.abort();
    if (this.search || this.archive || this.path === "/" || isRemote(this.path) || atBackups(this.path) || atVersions(this.path)) return;
    const controller = (this.gitAbort = new AbortController());
    const asked = this.entries;
    api
      .git(this.path, controller.signal)
      .then((r) => {
        if (this.gitFor !== asked) return;
        const states = new Map(Object.entries(r?.states || {}));
        if (!states.size) return;
        this.gitStates = states;
        this.paint(true);
      })
      .catch(() => {});
  }

  /**
   * For each row, the levels whose line goes on below it, one bit each (the levels past the
   * indent share the last): worked out from the bottom, once for each list.
   */
  branches() {
    const list = this.visible;
    if (this.branchList === list) return this.branchBits;
    const bits = new Uint8Array(list.length);
    let below = 0;
    for (let i = list.length - 1; i >= 0; i--) {
      const own = 1 << Math.min(this.depthOf(list[i]), MAX_INDENT);
      // what is further in below this row belongs to it, or to a row after it
      bits[i] = below & (own | (own - 1));
      below = bits[i] | own;
      // a group's lines stop at its header
      if (this.firstOfGroup(i)) below = 0;
    }
    this.branchList = list;
    this.branchBits = bits;
    return bits;
  }

  /** The lines that join row `i` to its folder and to the items beside it, with a gap around its arrow. */
  branchHTML(e, i, arrow) {
    const own = Math.min(this.depthOf(e), MAX_INDENT);
    const below = this.branches()[i];
    const rh = this.rowHeight();
    const mid = Math.floor(rh / 2) + 0.5;
    const x = (level) => level * 16 + 8.5;
    let d = "";
    for (let level = 0; level < own; level++) if (below & (1 << level)) d += `M${x(level)} 0V${rh}`;
    if (i > 0 && !this.firstOfGroup(i)) d += `M${x(own)} 0V${mid - (arrow ? 6 : 0)}`;
    if (below & (1 << own)) d += `M${x(own)} ${mid + (arrow ? 6 : 0)}V${rh}`;
    d += `M${x(own) + (arrow ? 3 : 0)} ${mid}H${x(own) + 8}`;
    return `<svg class="branch" width="${own * 16 + 20}" height="${rh}" aria-hidden="true"><path d="${d}"/></svg>`;
  }

  /** The lines of the tree and the arrow that opens a folder in place, indented by its level (details view). */
  twisty(e, i) {
    if (!this.treeOn()) return "";
    const pad = Math.min(this.depthOf(e), MAX_INDENT) * 16;
    const style = pad ? ` style="margin-left:${pad}px"` : "";
    const arrow = this.canOpen(e) && !this.holdsNothing(e);
    const lines = this.branchHTML(e, i, arrow);
    if (!arrow) return `${lines}<span class="twisty leaf"${style}></span>`;
    const state = this.tree.has(e.path) ? (this.tree.get(e.path) ? "open" : "open wait") : "";
    const label = esc(t(this.tree.has(e.path) ? "files.pane.collapse_folder" : "files.pane.expand_folder"));
    return `${lines}<span class="twisty ${state}" data-twisty role="button" aria-expanded="${this.tree.has(e.path)}" aria-label="${label}" title="${label}"${style}>${svg("chev")}</span>`;
  }

  modeHTML(e) {
    const s = modeString(e.kind, e.mode);
    const cls = (ch, i) => {
      if (i === 0) return ch === "d" ? "t-d" : ch === "l" ? "t-l" : "t-n";
      if (ch === "-") return "t-n";
      const user = i <= 3;
      if (ch === "r") return user ? "t-ur" : "t-r";
      if (ch === "w") return user ? "t-uw" : "t-w";
      if (ch === "x") return user ? (e.kind === "f" ? "t-ux" : "t-x") : "t-x";
      return "t-s";
    };
    return [...s].map((ch, i) => `<span class="${cls(ch, i)}">${ch}</span>`).join("");
  }

  sizeHTML(bytes) {
    const [n, u, mag] = sizeParts(bytes);
    const k = "bkmgtt"[mag] || "t";
    // always "number unit" with the translated unit, bytes included
    return `<span class="n-${k}">${n}</span> <span class="u-${k}">${u}</span>`;
  }

  /** Selection, cursor and cut marks on the nodes already drawn. */
  refreshMarks() {
    const cut = this.app.cutPaths();
    for (const el of this.rowsEl.children) {
      const i = +el.dataset.i;
      const e = this.visible[i];
      if (!e) continue;
      el.classList.toggle("sel", this.sel.has(e.path));
      el.classList.toggle("cursor", i === this.cursor);
      el.classList.toggle("cut", cut.has(e.path));
    }
  }

  paintGrid(full) {
    const list = this.visible;
    const s = this.scroller;
    const w = s.clientWidth - 16;
    const tw = prefs.size === "large" ? 150 : prefs.size === "small" ? 110 : 128;
    this.perRow = Math.max(1, Math.floor(w / tw));
    const cw = w / this.perRow;
    this.tileH = tw + 22;
    const rows = Math.ceil(list.length / this.perRow);
    this.rowsEl.className = "grid-rows";
    this.rowsEl.style.height = rows * this.tileH + 8 + "px";
    const firstRow = Math.max(0, Math.floor(s.scrollTop / this.tileH) - 2);
    const lastRow = Math.min(rows, Math.ceil((s.scrollTop + s.clientHeight) / this.tileH) + 2);
    const key = `g:${firstRow}:${lastRow}:${list.length}:${this.perRow}:${cw}`;
    if (!full && key === this.paintKey && list === this.paintList) return this.refreshMarks();
    this.paintKey = key;
    this.paintList = list;
    const cut = this.app.cutPaths();
    const slow = isRemote(this.path) || !!this.app.removableShare(this.path);
    // a phone on USB answers one request at a time and has no thumbnails: each picture would
    // be read in full, every other request of the page waiting behind them; icons only there
    const device = this.remote?.kind === "mtp";
    // a backup's version: each picture would be read out of the repository, no thumbnails
    const imageMax = device || atVersions(this.path) ? 0 : slow ? GRID_IMAGE_MAX_SLOW : GRID_IMAGE_MAX;
    let html = "";
    for (let r = firstRow; r < lastRow; r++) {
      for (let c = 0; c < this.perRow; c++) {
        const i = r * this.perRow + c;
        if (i >= list.length) break;
        const e = list[i];
        const cls = ["tile", isHidden(e) ? "hidden-file" : "", this.sel.has(e.path) ? "sel" : "", i === this.cursor ? "cursor" : "", cut.has(e.path) ? "cut" : ""].join(" ");
        const kind = previewKind(e);
        let thumb = iconHTML(e, "keep");
        if (e.thumb) thumb = `<img loading="lazy" src="${api.thumb(e.path)}" alt="">`;
        else if (kind === "image" && e.size < imageMax && !/\.(heic|heif|tiff?)$/i.test(e.name)) thumb = `<img loading="lazy" src="${api.view(e.path)}" alt="">`;
        else if (isHeic(e.name) && e.size < Math.min(HEIC_LIMIT, imageMax)) thumb += `<img data-heic alt="">`;
        const sub = isDirLike(e) ? "" : size(e.size);
        html += `<div class="${cls}" data-i="${i}" draggable="true" style="left:${8 + c * cw}px;top:${4 + r * this.tileH}px;width:${cw - 6}px;height:${this.tileH - 6}px">
          <div class="thumb">${thumb}</div><div class="tname ${colorClass(e)}" title="${esc(e.name)}">${marksHTML(e, false)}${esc(entryLabel(e) || e.name)}</div>${sub ? `<div class="tsub">${sub}</div>` : ""}</div>`;
      }
    }
    this.rowsEl.innerHTML = html;
    this.rowsEl.querySelectorAll("img").forEach((img) => (img.onerror = () => {
      const tile = img.closest(".tile");
      const e = list[+tile.dataset.i];
      img.replaceWith(h(iconHTML(e, "keep")));
    }));
    fillHeic(this.rowsEl, (img) => list[+img.closest(".tile").dataset.i], 384);
  }

  renderStatus() {
    const n = this.visible.length;
    const selList = this.visible.filter((e) => this.sel.has(e.path));
    let html = `<span>${count(n, "files.common.count.items", int)}</span>`;
    if (this.archive) html += `<span class="ro">${svg("archive")} ${t("files.pane.archive_read_only")}</span>`;
    const hidden = (this.search ? this.search.results : this.entries).filter(isHidden).length;
    if (!prefs.showHidden && hidden) html += `<span>${t("files.pane.n_hidden", { n: int(hidden) })}</span>`;
    if (selList.length) {
      const bytes = this.outermost(selList).reduce((a, e) => a + (isDirLike(e) ? this.dirSizes.get(e.path)?.bytes || 0 : e.size), 0);
      html += `<span><b>${count(selList.length, "files.pane.count.selected", int)}</b> · ${size(bytes)}</span>`;
    }
    if (this.search?.flat) {
      html += `<span>${this.search.running ? t("files.pane.reading_subfolders") : t("files.pane.flat_view")}${this.search.partial ? " · " + t("files.pane.partial_results") : ""}</span>`;
    } else if (this.search) {
      html += `<span>${this.search.advanced ? t("files.find.advanced_search") + " · " : ""}${this.search.running ? t("files.pane.searching") : t("files.pane.n_items_scanned", { n: int(this.search.scanned || 0) })}${this.search.partial ? " · " + t("files.pane.partial_results") : ""}</span>`;
    }
    html += `<span class="grow"></span>`;
    const tab = this.app.current;
    if (tab?.lock && tab.panes.includes(this)) html += `<button class="lock-on" title="${t("files.tabs.unlock_navigation")} (Ctrl+Shift+L)">${svg("lock")} ${t("files.tabs.locked")}</button>`;
    const cb = this.app.clipboard;
    if (cb) html += `<span>${t(cb.op === "cut" ? "files.pane.n_move" : "files.pane.n_copy", { n: int(cb.paths.length) })}</span>`;
    if (this.space && this.space.total) {
      const used = 1 - this.space.free / this.space.total;
      html += `<span class="space">${t("files.common.f_free_t", { f: size(this.space.free), t: size(this.space.total) })}<span class="vol-bar ${used > 0.95 ? "full" : used > 0.85 ? "high" : ""}"><div style="width:${(used * 100).toFixed(1)}%"></div></span></span>`;
    }
    this.statusEl.innerHTML = html;
    const lock = $(".lock-on", this.statusEl);
    if (lock)
      lock.onclick = () => {
        this.app.toggleLock(tab);
        // the button goes with the lock: the keys stay with the pane
        this.focus();
      };
  }

  /**
   * The info panel follows the selection once it settles: arrows held
   * down do not read every item's preview and owner on the way.
   */
  renderInfo() {
    if (this.view === "columns") {
      clearTimeout(this.nextTimer);
      this.nextTimer = setTimeout(() => this.drawNext(), INFO_DELAY);
    }
    this.infoEl.hidden = !prefs.info;
    clearTimeout(this.infoTimer);
    this.infoAbort?.abort();
    this.infoAbort = null;
    if (!prefs.info) return;
    this.infoTimer = setTimeout(() => this.drawInfo(), INFO_DELAY);
  }

  async drawInfo() {
    if (!prefs.info) return;
    // a folder just opened shows itself, not its first item
    const list = this.selected();
    // a checksum being computed goes on only while its file is shown
    // (a run of the checksum dialog belongs to the dialog)
    if (this.sumRun && !this.sumRun.dialog && !(list.length === 1 && list[0].path === this.sumRun.path)) this.sumRun.controller.abort();
    if (!list.length) {
      const name = (this.path.split("/").length === 2 && isRemote(this.path) ? this.app.connName(this.path) : baseName(this.path)) || t("files.common.shared_folders");
      const dirEntry = { name, kind: "d", mode: 0o755, path: this.path };
      const pickable = this.path !== "/" && !this.archive && !(isRemote(this.path) && this.path.split("/").length === 2);
      this.infoEl.innerHTML = `<div class="preview-box ${pickable ? "pick" : ""}"${pickable ? ` title="${t("files.pane.change_icon")}"` : ""}>${iconHTML(dirEntry, "keep")}</div><h3>${esc(name)}</h3><div class="kind">${t("files.common.folder")}</div>
        <dl class="facts"><dt>${t("files.pane.items")}</dt><dd>${int(this.visible.length)}</dd>${this.space ? `<dt>${t("files.pane.free_space")}</dt><dd>${size(this.space.free)}</dd>` : ""}</dl>`;
      if (pickable) $(".preview-box", this.infoEl).onclick = (ev) => pickIcon(ev.currentTarget, this.path);
      return;
    }
    if (list.length > 1) {
      const files = list.filter((e) => !isDirLike(e));
      const dirs = list.filter(isDirLike);
      // Folder sizes join the total once computed (Calcola, or earlier).
      const known = dirs.map((e) => this.dirSizes.get(e.path)).filter(Boolean);
      const done = known.length === dirs.length;
      const bytes = files.reduce((a, e) => a + e.size, 0) + known.reduce((a, u) => a + u.bytes, 0);
      const partial = known.some((u) => u.partial);
      const inside = known.reduce((a, u) => [a[0] + u.files, a[1] + Math.max(0, u.dirs - 1)], [0, 0]);
      this.infoEl.innerHTML = `<div class="preview-box">${svg("copy", "i")}</div><h3>${count(list.length, "files.common.count.items_selected", int)}</h3>
        <dl class="facts"><dt>${t("files.common.file")}</dt><dd>${int(files.length)}</dd><dt>${t("files.pane.folders")}</dt><dd>${int(dirs.length)}</dd>
        ${dirs.length && done
          ? `<dt>${t("files.pane.total_size")}</dt><dd>${size(bytes)}${partial ? "+" : ""} <span style="color:var(--faint)">(${int(bytes)} B)</span></dd>
             <dt>${t("files.pane.contents")}</dt><dd>${count(files.length + inside[0], "files.common.count.files", int)}, ${count(inside[1], "files.common.count.folders", int)}</dd>`
          : `<dt>${t("files.pane.file_size")}</dt><dd>${size(bytes)}${known.length ? "+" : ""}</dd>`}</dl>
        ${dirs.length && !done && !isBackupTop(this.path) ? `<div class="actions"><button class="btn small calc">${t("files.pane.compute_total_size")}</button></div>` : ""}`;
      $(".calc", this.infoEl)?.addEventListener("click", () => this.app.computeSizes(this, list));
      return;
    }
    const e = list[0];
    const kind = previewKind(e);
    let preview = iconHTML(e, "keep");
    // the panel's box grows with the panel: the big thumbnail once the small one would blur
    const box = this.infoEl.clientWidth - 32;
    const big = this.infoEl.clientWidth > 300 || box * (window.devicePixelRatio || 1) > 320;
    if (e.thumb) preview = `<img src="${api.thumb(e.path, big)}" alt="">`;
    else if (kind === "image" && e.size < 15 * 1024 * 1024 && !/\.(heic|heif|tiff?)$/i.test(e.name)) preview = `<img src="${api.view(e.path)}" alt="">`;
    else if (isHeic(e.name) && e.size < HEIC_LIMIT) preview += `<img data-heic alt="">`;
    const u = this.dirSizes.get(e.path);
    const sizeText = isDirLike(e) ? (u ? `${size(u.bytes)}${u.partial ? "+" : ""}` : isWholeBackup(e.path) ? "—" : `<button class="btn small calc">${t("files.pane.compute")}</button>`) : `${size(e.size)} <span style="color:var(--faint)">(${int(e.size)} B)</span>`;
    const pickable = isDirLike(e) && !this.archive && !(isRemote(e.path) && e.path.split("/").length === 2);
    this.infoEl.innerHTML = `<div class="preview-box ${pickable ? "pick" : ""}"${pickable ? ` title="${t("files.pane.change_icon")}"` : ""}>${preview}</div><h3 title="${esc(e.name)}">${esc(entryLabel(e) || e.name)}</h3><div class="kind">${esc(kindLabel(e))}</div>
      <dl class="facts">
        <dt>${t("files.common.size")}</dt><dd>${sizeText}</dd>
        ${u ? `<dt>${t("files.pane.contents")}</dt><dd>${count(u.files, "files.common.count.files", int)}, ${count(Math.max(0, u.dirs - 1), "files.common.count.folders", int)}</dd>` : ""}
        <dt>${t("files.common.modified")}</dt><dd>${esc(entryTime(e) || dateTime(e.mtime))}</dd>
        <dt>${t("files.common.permissions")}</dt><dd class="pm" style="font-family:var(--mono)">${this.modeHTML(e)}</dd>
        <dt>${t("files.pane.owner")}</dt><dd class="owner">…</dd>
        <dt>${t("files.pane.path")}</dt><dd style="font-family:var(--mono);font-size:11.5px">${esc(this.app.displayPath(e.path))}</dd>
        ${this.app.markable(this, [e]) ? this.marksFacts(e) : ""}
      </dl>
      <div class="actions">
        ${isDirLike(e) ? "" : this.infoButtons(e, kind)}
        <button class="btn small cp">${svg("link")} ${t("files.common.copy_path")}</button>
        ${hasVersions(e, this) && !isWholeBackup(e.path) ? `<button class="btn small info-versions">${svg("clock")} ${t("files.versions.versions_button")}</button>` : ""}
        ${this.app.hasPerms(this, [e]) ? `<button class="btn small info-perms">${svg("shield")} ${t("files.common.permissions_menu")}</button>` : ""}
      </div>
      ${this.summable(e) ? this.checksumHTML() : ""}`;
    $(".info-perms", this.infoEl)?.addEventListener("click", () => {
      this.focus(); // the panel is drawn again after the change, this button with it
      permsDialog(this.app, [e]);
    });
    $(".info-versions", this.infoEl)?.addEventListener("click", () => openVersions(this.app, e));
    $(".calc", this.infoEl)?.addEventListener("click", () => this.app.computeSizes(this, [e]));
    if ($(".checksum", this.infoEl)) this.bindChecksum(e);
    if (pickable) $(".preview-box", this.infoEl).onclick = (ev) => pickIcon(ev.currentTarget, e.path);
    $(".dl", this.infoEl)?.addEventListener("click", () => this.app.download([e]));
    $(".info-preview", this.infoEl)?.addEventListener("click", () => this.app.quickLook(this));
    $(".info-play", this.infoEl)?.addEventListener("click", () => this.playInInfo(e, kind));
    $(".info-open", this.infoEl)?.addEventListener("click", () => open(api.view(e.path), "_blank", "noopener"));
    $(".info-edit", this.infoEl)?.addEventListener("click", () => this.app.edit(this, e));
    $(".cp", this.infoEl).onclick = () => this.app.copyPaths([e], "nas");
    $(".marks-edit", this.infoEl)?.addEventListener("click", () => this.app.marksDialog(this, [e]));
    fillHeic(this.infoEl, () => e, 1024);
    if (e.share) {
      $(".owner", this.infoEl).textContent = e.share.comment || "—";
      return;
    }
    const controller = (this.infoAbort = new AbortController());
    try {
      const st = await api.stat(e.path, controller.signal);
      if (controller.signal.aborted) return;
      if (st.archive) {
        $(".owner", this.infoEl).textContent = "—";
        $(".facts", this.infoEl).insertAdjacentHTML("beforeend", `<dt>${t("files.common.archive")}</dt><dd>${esc(st.owner)}</dd>`);
      } else if (st.remote) $(".owner", this.infoEl).textContent = st.server;
      else $(".owner", this.infoEl).textContent = `${st.owner} : ${st.group}`;
      if (st.target) $(".facts", this.infoEl).insertAdjacentHTML("beforeend", `<dt>${t("files.pane.target")}</dt><dd style="font-family:var(--mono)">${esc(st.target)}</dd>`);
      if (!st.archive && !st.remote && isMedia(e)) {
        const m = await api.media(e.path, controller.signal);
        if (controller.signal.aborted) return;
        const html = mediaFacts(m);
        if (html) $(".facts", this.infoEl).insertAdjacentHTML("afterend", `<dl class="facts media">${html}</dl>`);
      }
    } catch {
      if (!controller.signal.aborted) $(".owner", this.infoEl).textContent = "—";
    } finally {
      if (this.infoAbort === controller) this.infoAbort = null;
    }
  }

  /** The info panel's rows of an item's label and tags, rating and comment, with their Edit button. */
  marksFacts(e) {
    const m = e.marks || {};
    const tags = m.tags?.length ? marksHTML(e, false) + (m.tags.filter((x) => labelOf(x) < 0).map((x) => `<span class="tag-chip">${esc(x)}</span>`).join("") || "") : `<span class="dash">—</span>`;
    return `<dt>${t("files.marks.tags")}</dt><dd class="info-tags">${tags} <button class="btn small marks-edit" title="Ctrl+Alt+1…7">${svg("tag")} ${t("files.marks.edit")}</button></dd>
      ${m.rating ? `<dt>${t("files.marks.rating")}</dt><dd>${starsHTML(m.rating)}</dd>` : ""}
      ${m.comment ? `<dt>${t("files.marks.comment")}</dt><dd class="info-comment">${esc(m.comment)}</dd>` : ""}`;
  }

  /** A file the NAS can hash: on the NAS (not a remote server), not inside an archive. */
  summable(e) {
    return e.kind === "f" && !e.share && !isRemote(e.path) && !this.archive;
  }

  /** The checksum box: the algorithm, Compute, then the hash and the comparison. */
  checksumHTML() {
    return `<div class="checksum"><div class="sum-row"><span class="sum-k">${t("files.pane.checksum")}</span>
        <select class="input sum-algo" aria-label="${esc(t("files.pane.algorithm"))}">${SUM_ALGOS.map(([v, l]) => `<option value="${v}"${v === sumAlgo ? " selected" : ""}>${l}</option>`).join("")}</select>
        <button class="btn small sum-go">${t("files.pane.compute")}</button></div><div class="sum-out"></div></div>`;
  }

  /**
   * The checksum of a file in a dialog of its own (the item menu): where the info panel is
   * not shown (a phone) the same box, the run stopped when the dialog closes.
   */
  checksumDialog(e) {
    if (!this.summable(e)) return;
    const dlg = dialog(`
      <div class="dlg-head"><div class="dlg-icon">${svg("hash")}</div><h2 title="${esc(e.name)}">${esc(e.name)}</h2></div>
      <div class="dlg-body">${this.checksumHTML()}</div>
      <div class="dlg-foot"><button class="btn primary d-close">${esc(t("files.common.close"))}</button></div>`, { cls: "checksum-dlg" });
    $(".d-close", dlg).onclick = () => dlg.close();
    dlg.addEventListener("close", () => {
      if (this.sumRun?.dialog) this.sumRun.controller.abort();
    });
    this.bindChecksum(e, dlg);
  }

  /**
   * The info panel's checksum (or the dialog's, `root`): computed on the NAS when asked (a
   * big file takes a while, with a bar), kept for the file as long as it does not change,
   * copied with a click, compared with a pasted one.
   */
  /**
   * The info panel's left edge: drag it (or focus it and press Left/Right) to widen the panel,
   * and its preview with it; a double click gives back the default width. The CSS keeps the
   * files at least 420 px wide whatever was saved.
   */
  gripInfo(grip) {
    const main = this.el;
    const apply = (w) => (w ? main.style.setProperty("--info-w", `${w}px`) : main.style.removeProperty("--info-w"));
    apply(prefs.infoWidth);
    const now = () => Math.round(this.infoEl.getBoundingClientRect().width);
    const max = () => Math.max(INFO_MIN, Math.min(INFO_MAX, Math.round(main.getBoundingClientRect().width) - 420));
    let w = 0;
    const resize = (nw) => {
      w = Math.round(Math.min(max(), Math.max(INFO_MIN, nw)));
      grip.setAttribute("aria-valuenow", w);
      apply(w);
    };
    const store = () => {
      if (w && w !== prefs.infoWidth) {
        save({ infoWidth: w });
        for (const p of this.app.allPanes()) if (p !== this) p.el.style.setProperty("--info-w", `${w}px`);
      }
      // a picture now too small (or bigger than needed) is asked again
      this.renderInfo();
    };
    grip.ondblclick = () => {
      w = 0;
      save({ infoWidth: 0 });
      for (const p of this.app.allPanes()) p.el.style.removeProperty("--info-w");
      this.renderInfo();
    };
    let timer = 0;
    grip.onkeydown = (e) => {
      const step = e.shiftKey ? 32 : 8;
      if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
      grip.setAttribute("aria-valuemax", max());
      resize(now() + (e.key === "ArrowLeft" ? step : -step));
      e.preventDefault();
      e.stopPropagation();
      clearTimeout(timer);
      timer = setTimeout(store, 600);
    };
    grip.onpointerdown = (e) => {
      if (e.button !== 0) return;
      e.preventDefault();
      grip.setPointerCapture(e.pointerId);
      const x0 = e.clientX;
      const w0 = now();
      w = w0;
      grip.setAttribute("aria-valuemax", max());
      grip.classList.add("drag");
      // the panel is on the right: dragging its left edge to the left widens it
      grip.onpointermove = (ev) => resize(w0 + x0 - ev.clientX);
      grip.onpointerup = grip.onpointercancel = () => {
        grip.onpointermove = grip.onpointerup = grip.onpointercancel = null;
        grip.classList.remove("drag");
        if (w !== w0) store();
      };
    };
  }

  /** The info panel's buttons for a file: what shows it (by kind), Open, Edit (text), Download. */
  infoButtons(e, kind) {
    const media = kind === "video" || kind === "audio";
    const show = media
      ? `<button class="btn small info-play">${svg("play")} ${t("files.pane.play")}</button>`
      : `<button class="btn small info-preview" title="${t("files.common.preview")} (${keyText("Space")})">${svg("eye")} ${t(kind === "image" ? "files.pane.view" : "files.common.preview")}</button>`;
    // a browser tab shows what the browser can show; the rest it downloads (the Download button)
    const opens = kind !== "other" && kind !== "dir" && !this.archive;
    return `${show}
      ${opens ? `<button class="btn small info-open" title="${t("files.preview.open_in_new_browser_tab")}">${svg("external")} ${t("files.common.open")}</button>` : ""}
      ${this.app.editable(this, e) ? `<button class="btn small info-edit">${svg("rename")} ${t("files.common.edit")}</button>` : ""}
      <button class="btn small dl">${svg("download")} ${t("files.common.download")}</button>`;
  }

  /** A video or a song played in the info panel's box, where its picture was. */
  playInInfo(e, kind) {
    const box = $(".preview-box", this.infoEl);
    if (!box) return;
    const src = api.view(e.path);
    const poster = e.thumb ? ` poster="${api.thumb(e.path, true)}"` : "";
    box.classList.add("playing");
    box.innerHTML = kind === "video" ? `<video src="${src}"${poster} controls autoplay playsinline></video>` : `${iconHTML(e, "keep")}<audio src="${src}" controls autoplay></audio>`;
    const el = box.querySelector("video, audio");
    el.onerror = () => toast(t("files.preview.browser_cannot_play_format"), { kind: "error" });
    $(".info-play", this.infoEl)?.remove();
  }

  bindChecksum(e, root = this.infoEl) {
    const box = $(".checksum", root);
    const inDialog = root !== this.infoEl;
    const algoSel = $(".sum-algo", box);
    const go = $(".sum-go", box);
    const out = $(".sum-out", box);
    const key = () => `${e.path}\n${e.size}\n${e.mtime}\n${algoSel.value}`;
    const show = (hash) => {
      if ($(".sum-hash", out)?.dataset.hash === hash) return;
      out.innerHTML = `<button type="button" class="sum-hash" data-hash="${esc(hash)}" title="${esc(t("files.common.copy"))}">${esc(hash)}</button>
        <input class="input sum-cmp" placeholder="${esc(t("files.pane.paste_checksum_compare"))}" aria-label="${esc(t("files.pane.paste_checksum_compare"))}" spellcheck="false" autocomplete="off"><div class="sum-verdict" role="status"></div>`;
      // copyText says it was copied
      $(".sum-hash", out).onclick = () => copyText(hash);
      const cmp = $(".sum-cmp", out);
      cmp.oninput = () => {
        // "hash  name" as the *sum tools print it: the first word
        const v = cmp.value.trim().toLowerCase().split(/\s/)[0];
        const verdict = $(".sum-verdict", out);
        verdict.className = "sum-verdict" + (v ? (v === hash ? " ok" : " bad") : "");
        verdict.textContent = v ? (v === hash ? t("files.pane.checksum_match") : t("files.pane.checksum_different")) : "";
      };
    };
    // the panel is drawn again often: what it shows comes from the pane's state
    const refresh = () => {
      if (!box.isConnected) return;
      const known = this.sums.get(key());
      const run = this.sumRun?.key === key() && this.sumRun.dialog === inDialog ? this.sumRun : null;
      go.hidden = !!(known || run);
      if (known) show(known);
      else if (run) {
        if (!$(".sum-prog", out)) {
          out.innerHTML = `<div class="sum-prog"><div class="pbar thin"><div class="fill"></div></div><button type="button" class="icon-btn sum-stop" title="${esc(t("files.common.cancel"))}" aria-label="${esc(t("files.common.cancel"))}">${svg("stop")}</button></div>`;
          $(".sum-stop", out).onclick = () => run.controller.abort();
        }
        $(".pbar", out).style.setProperty("--p", `${run.pct}%`);
      } else out.innerHTML = "";
    };
    algoSel.onchange = () => {
      sumAlgo = algoSel.value;
      this.sumRun?.controller.abort();
      refresh();
    };
    go.onclick = async () => {
      this.sumRun?.controller.abort();
      const run = (this.sumRun = { key: key(), path: e.path, pct: 0, controller: new AbortController(), refresh, dialog: inDialog });
      refresh();
      try {
        let hash = null;
        let failed = null;
        await api.checksum(
          e.path,
          algoSel.value,
          (line) => {
            if (line.size) {
              run.pct = Math.min(100, (line.done / line.size) * 100);
              run.refresh();
            }
            if (line.hash) hash = line.hash;
            if (line.error) failed = errText(line.code) || line.error;
          },
          run.controller.signal,
        );
        if (failed) throw new Error(failed);
        if (!hash) throw new Error(t("files.pane.incomplete_answer"));
        this.sums.set(run.key, hash);
        if (this.sums.size > 200) this.sums.delete(this.sums.keys().next().value);
      } catch (err) {
        if (!run.controller.signal.aborted) errorToast(err);
      } finally {
        if (this.sumRun === run) this.sumRun = null;
      }
      run.refresh();
    };
    // a run started before this drawing reports to it from now on
    if (this.sumRun?.key === key() && this.sumRun.dialog === inDialog) this.sumRun.refresh = refresh;
    refresh();
  }

  // ---------- pointer ----------
  // ---------- columns view ----------
  // The folders above this one stand in columns on the left, each with the
  // way down marked; this folder is the list in the middle, with all the
  // usual keys and actions; the folder under the cursor peeks on the right.

  cacheColumn(path, entries) {
    this.colCache.delete(path);
    this.colCache.set(path, entries);
    // the 40 latest are plenty: a long path, and a few folders peeked at
    while (this.colCache.size > 40) this.colCache.delete(this.colCache.keys().next().value);
  }

  async columnList(path) {
    if (this.colCache.has(path)) return this.colCache.get(path);
    let entries;
    if (path === "/") {
      const shares = await this.app.freshShares();
      entries = shares.map((s) => ({ name: s.name, kind: "d", size: 0, mtime: 0, mode: 0o755, path: "/" + s.name, share: s }));
    } else {
      const data = await api.list(path);
      entries = data.entries.map((e) => ({ ...e, path: joinPath(path, e.name) }));
    }
    this.cacheColumn(path, entries);
    return entries;
  }

  /** The other columns: by name, folders first, hidden files as the pane shows them. */
  sortColumn(entries, path) {
    const list = prefs.showHidden ? [...entries] : entries.filter((e) => !isHidden(e));
    const byName = (a, b) => collator.compare(a.name, b.name);
    // a PC's snapshots by their time, newest first, as in the other views
    const order = isPcFolder(path) ? (a, b) => compareSnapshots(a, b, byName) : byName;
    return list.sort((a, b) => (prefs.foldersFirst ? (isDirLike(b) ? 1 : 0) - (isDirLike(a) ? 1 : 0) : 0) || order(a, b));
  }

  columnHTML(path, entries, on) {
    let html = `<div class="mcol" data-path="${esc(path)}">`;
    for (const e of this.sortColumn(entries, path)) {
      const dir = isDirLike(e);
      html += `<div class="mrow${e.path === on ? " on" : ""}${isHidden(e) ? " hidden-file" : ""}${dir ? " dir" : ""}" data-p="${esc(e.path)}" title="${esc(e.name)}">${iconHTML(e)}<span class="nm ${colorClass(e)}">${esc(entryLabel(e) || e.name)}</span>${dir ? `<span class="mchev">${svg("chev")}</span>` : ""}</div>`;
    }
    return html + `</div>`;
  }

  /** A column's rows: a click opens that folder with the row picked, as Finder does. */
  bindColumn(col) {
    const path = col.dataset.path;
    col.addEventListener("click", (ev) => {
      const row = ev.target.closest(".mrow");
      if (row) this.go(path, { select: row.dataset.p });
    });
    col.addEventListener("dblclick", (ev) => {
      const row = ev.target.closest(".mrow");
      const e = row && !row.classList.contains("dir") && this.colCache.get(path)?.find((x) => x.path === row.dataset.p);
      if (e) this.app.open(this, e);
    });
    col.addEventListener("contextmenu", (ev) => ev.preventDefault());
    this.app.makeDropTarget(col, (ev) => {
      const row = ev?.target.closest(".mrow.dir");
      return row ? row.dataset.p : path === "/" ? null : path;
    }, (ev) => ev.target.closest(".mrow.dir") || col, { here: () => path, open: (d) => this.go(d) });
    const on = $(".mrow.on", col);
    if (on) col.scrollTop = on.offsetTop - col.clientHeight / 2 + on.offsetHeight / 2;
  }

  /** The columns of the folders above this one, from the shared folders (or the connection) down. */
  async renderColumns() {
    if (this.view !== "columns") {
      this.mcolsEl.replaceChildren();
      this.mnextEl.replaceChildren();
      this.viewEl.classList.remove("columns");
      return;
    }
    this.viewEl.classList.add("columns");
    const parts = this.path.split("/").filter(Boolean);
    let base = "/";
    if (isRemote(this.path)) base = "/" + parts.shift();
    const chain = [];
    let acc = base === "/" ? "" : base;
    let at = base;
    for (const p of parts) {
      acc += "/" + p;
      chain.push([at, acc]);
      at = acc;
    }
    const key = `${prefs.showHidden}:${prefs.foldersFirst}:` + chain.map((c) => c.join(">")).join("|");
    const seq = ++this.colSeq;
    // the same columns as now (a selection change, a repaint): leave them be
    if (key === this.colKey && this.mcolsEl.childElementCount === chain.length) return this.scrollColumns();
    this.colKey = key;
    const lists = await Promise.all(chain.map(([dir]) => this.columnList(dir).catch(() => [])));
    if (seq !== this.colSeq || this.view !== "columns") return;
    this.mcolsEl.innerHTML = chain.map(([dir, on], i) => this.columnHTML(dir, lists[i], on)).join("");
    this.mcolsEl.querySelectorAll(".mcol").forEach((c) => this.bindColumn(c));
    this.scrollColumns();
  }

  /** Keep the folder in view and the one peeked at beside it. */
  scrollColumns() {
    // this folder's column always whole; the one peeked at beside it as far as it fits
    const v = this.viewEl;
    v.scrollLeft = Math.max(0, Math.min(this.scroller.offsetLeft, v.scrollWidth - v.clientWidth));
  }

  /** The right-hand column: what the folder under the cursor holds, or the file itself. */
  async drawNext() {
    if (this.view !== "columns") return;
    const list = this.selected();
    const e = list.length === 1 ? list[0] : null;
    const seq = ++this.nextSeq;
    if (!e) return this.mnextEl.replaceChildren();
    if (isDirLike(e) && !this.search) {
      let entries;
      try {
        entries = await this.columnList(e.path);
      } catch (err) {
        if (seq === this.nextSeq) this.mnextEl.innerHTML = `<div class="mnote" style="color:var(--crit)">${esc(err.message)}</div>`;
        return;
      }
      if (seq !== this.nextSeq) return;
      this.mnextEl.innerHTML = entries.length ? this.columnHTML(e.path, entries, null) : `<div class="mnote">${t("files.pane.empty_folder")}</div>`;
      const col = $(".mcol", this.mnextEl);
      if (col) this.bindColumn(col);
    } else if (!isDirLike(e) && !prefs.info) {
      // with the info panel open the file is shown there already
      const kind = previewKind(e);
      let preview = iconHTML(e, "keep");
      if (e.thumb) preview = `<img src="${api.thumb(e.path, true)}" alt="">`;
      else if (kind === "image" && e.size < 15 * 1024 * 1024 && !/\.(heic|heif|tiff?)$/i.test(e.name)) preview = `<img src="${api.view(e.path)}" alt="">`;
      else if (isHeic(e.name) && e.size < HEIC_LIMIT) preview += `<img data-heic alt="">`;
      this.mnextEl.innerHTML = `<div class="mfile"><div class="preview-box">${preview}</div><div class="mfname">${esc(e.name)}</div><div class="mfsub">${esc(kindLabel(e))} · ${size(e.size)}</div><div class="mfsub">${esc(dateTime(e.mtime))}</div></div>`;
      fillHeic(this.mnextEl, () => e, 1024);
    } else this.mnextEl.replaceChildren();
    this.scrollColumns();
  }

  indexAt(target) {
    const el = target.closest(".row, .tile");
    return el ? +el.dataset.i : -1;
  }

  bindPointer() {
    const s = this.scroller;
    s.addEventListener("click", (ev) => {
      const head = ev.target.closest(".grp-row");
      if (head) return this.toggleGroup(head.dataset.g);
      const i = this.indexAt(ev.target);
      if (i < 0) return;
      // the arrow opens or closes the folder in place, the selection stays as it is
      if (ev.target.closest("[data-twisty]")) return this.toggleOpen(this.visible[i]);
      if (ev.shiftKey) this.moveCursor(i, { extend: true });
      else if (ev.ctrlKey || ev.metaKey) {
        this.cursor = i;
        this.anchor = i;
        this.toggleAtCursor();
      } else {
        this.moveCursor(i);
        if (prefs.singleClick) this.app.open(this, this.visible[i]);
      }
    });
    s.addEventListener("dblclick", (ev) => {
      if (ev.target.closest("[data-twisty]")) return;
      const i = this.indexAt(ev.target);
      if (i >= 0 && !prefs.singleClick) this.app.open(this, this.visible[i]);
    });
    s.addEventListener("auxclick", (ev) => {
      const i = this.indexAt(ev.target);
      if (ev.button === 1 && i >= 0 && isDirLike(this.visible[i])) {
        ev.preventDefault();
        this.app.newTab(this.visible[i].path, false);
      }
    });
    s.addEventListener("contextmenu", (ev) => {
      ev.preventDefault();
      // the Menu key or Shift+F10: the item under the cursor, not the empty space
      if (ev.button !== 2 && !["mouse", "pen", "touch"].includes(ev.pointerType) && this.indexAt(ev.target) < 0) return this.keyboardMenu();
      const i = this.indexAt(ev.target);
      if (i >= 0 && !this.sel.has(this.visible[i].path)) this.moveCursor(i);
      if (i < 0) {
        this.sel.clear();
        this.paint();
        this.renderStatus();
      }
      this.app.contextMenu(this, i >= 0 ? this.visible[i] : null, ev.clientX, ev.clientY);
    });
    // rubber band selection from the empty space
    s.addEventListener("mousedown", (ev) => {
      if (ev.button !== 0 || this.indexAt(ev.target) >= 0 || ev.target.closest(".rename-input, .grp-row")) return;
      if (ev.offsetX > s.clientWidth) return; // the scrollbar
      const box = s.getBoundingClientRect();
      const x0 = ev.clientX - box.left + s.scrollLeft;
      const y0 = ev.clientY - box.top + s.scrollTop;
      const base = ev.ctrlKey || ev.shiftKey ? new Set(this.sel) : new Set();
      if (!ev.ctrlKey && !ev.shiftKey) {
        this.sel.clear();
        this.paint();
      }
      let band = null;
      const strip = this.strip();
      const move = (m) => {
        const x1 = m.clientX - box.left + s.scrollLeft;
        const y1 = m.clientY - box.top + s.scrollTop;
        if (!band && Math.abs(x1 - x0) + Math.abs(y1 - y0) < 5) return;
        if (!band) band = this.rowsEl.parentElement.appendChild(h(`<div class="marquee"></div>`));
        const [l, r, tp, b] = [Math.min(x0, x1), Math.max(x0, x1), Math.min(y0, y1), Math.max(y0, y1)];
        Object.assign(band.style, { left: l + "px", top: tp + "px", width: r - l + "px", height: b - tp + "px" });
        const hit = new Set(base);
        if (this.view === "grid") {
          const cw = (s.clientWidth - 16) / this.perRow;
          // only the rows of tiles the band crosses, not every item of the folder
          const a = Math.max(0, Math.floor((tp - 4) / this.tileH));
          const z = Math.min(Math.ceil(this.visible.length / this.perRow) - 1, Math.floor((b - 4) / this.tileH));
          for (let row = a; row <= z; row++) {
            for (let c = 0; c < this.perRow; c++) {
              const e = this.visible[row * this.perRow + c];
              if (!e) break;
              const cx = 8 + c * cw;
              const cy = 4 + row * this.tileH;
              if (cx < r && cx + cw > l && cy < b && cy + this.tileH > tp) hit.add(e.path);
            }
          }
        } else {
          // the rows the band crosses, the groups' headers skipped
          const rh = this.rowHeight();
          const a = Math.max(0, Math.floor(tp / rh));
          const z = Math.min(this.slotCount() - 1, Math.floor(b / rh));
          // a band still inside the strip beside the rows touches none of them
          if (r > strip && l < s.clientWidth - strip)
            for (let k = a; k <= z; k++) {
              const i = this.rowAt(k * rh);
              if (i >= 0) hit.add(this.visible[i].path);
            }
        }
        this.sel = hit;
        this.paint();
        // scroll while dragging at the edges
        if (m.clientY > box.bottom - 20) s.scrollTop += 20;
        if (m.clientY < box.top + 20) s.scrollTop -= 20;
      };
      const up = () => {
        removeEventListener("mousemove", move);
        removeEventListener("mouseup", up);
        band?.remove();
        this.renderStatus();
        this.renderInfo();
        this.app.selectionChanged(this);
      };
      addEventListener("mousemove", move);
      addEventListener("mouseup", up);
    });
    s.addEventListener("dragend", () => (this.app.dragPaths = null));
    s.addEventListener("dragstart", (ev) => {
      const i = this.indexAt(ev.target);
      if (i < 0) return ev.preventDefault();
      if (!this.sel.has(this.visible[i].path)) this.moveCursor(i);
      const list = this.targets();
      const paths = list.map((e) => e.path);
      // out of a snapshot nothing moves: a drop copies
      const fixed = this.writable === false || list.some((e) => e.readonly || isProtectedFolder(e));
      ev.dataTransfer.setData("application/x-rynas-files", JSON.stringify({ paths, from: this.path }));
      // read by the spring-loaded folders (the drag's data is hidden until the drop)
      this.app.dragPaths = paths;
      if (fixed) ev.dataTransfer.setData("application/x-rynas-files-fixed", "1");
      ev.dataTransfer.setData("text/plain", paths.join("\n"));
      ev.dataTransfer.effectAllowed = fixed ? "copy" : "copyMove";
      const ghost = h(`<div style="position:fixed;top:-100px;padding:6px 12px;border-radius:8px;background:var(--accent);color:var(--on-accent);font-weight:600">${esc(paths.length === 1 ? baseName(paths[0]) : t("files.pane.n_items", { n: paths.length }))}</div>`);
      mount(ghost);
      ev.dataTransfer.setDragImage(ghost, 10, 10);
      setTimeout(() => ghost.remove());
    });
  }

  /** The context menu opened from the keyboard, under the cursor's row. */
  keyboardMenu() {
    if (!this.visible.length) {
      const r = this.scroller.getBoundingClientRect();
      return this.app.contextMenu(this, null, r.left + 40, r.top + 20);
    }
    const cur = this.visible[this.cursor];
    if (!this.sel.has(cur.path)) this.moveCursor(this.cursor);
    else this.ensureVisible();
    // scrolled into view just now: draw the rows there before measuring
    this.paint();
    const row = this.rowsEl.querySelector(`[data-i="${this.cursor}"]`);
    const r = (row || this.scroller).getBoundingClientRect();
    this.app.contextMenu(this, cur, r.left + Math.min(60, r.width / 2), row ? r.bottom : r.top + 20);
  }

  bindDrop() {
    // folder rows take drops; the empty space means this folder
    this.app.makeDropTarget(this.scroller, (ev) => {
      const i = ev ? this.indexAt(ev.target) : -1;
      const e = i >= 0 ? this.visible[i] : null;
      if (e && isDirLike(e)) return e.path;
      return this.path === "/" ? null : this.path;
    }, (ev) => {
      const i = this.indexAt(ev.target);
      const e = i >= 0 ? this.visible[i] : null;
      return e && isDirLike(e) ? ev.target.closest(".row, .tile") : null;
    }, { here: () => this.path, open: (d) => this.go(d) });
  }

  // ---------- inline rename ----------
  rename() {
    // a folder and things inside it (opened in place) are all renamed, the deepest first
    const chosen = this.visible.filter((e) => this.sel.has(e.path));
    const many = (chosen.length ? chosen : this.targets()).filter((x) => !x.share);
    if (many.length > 1) return this.app.renameMany(this, many);
    const e = this.visible[this.cursor];
    if (!e || e.share) return;
    this.app.renamePrompt(this, e);
  }
}
