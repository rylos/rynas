// The rynas file manager (ported from SynoFile): the application around the
// panes. App holds the state of the page and starts it; its methods live by
// subject in tabs.js, sidebar.js, actions.js, dnd.js, menus.js, keys.js and
// health.js. rynas-files.js mounts it in the shell and imports this module.

import { api, authLost } from "./api.js";
import { prefs, save, loadLocal, loadRemote, onChange } from "./prefs.js";
import { t, loadTable, onLangChange } from "./i18n.js";
import { emit } from "./host.js";
import { baseName, parentOf, joinPath } from "./format.js";
import { svg } from "./icons.js";
import { $, toast } from "./ui.js";
import * as transfers from "./transfers.js";
import { initUndo, jobFinished } from "./undo.js";
import { openSettings } from "./settings.js";
import { moveFolderIcons } from "./iconpick.js";
import { tabMethods } from "./tabs.js";
import { sidebarMethods } from "./sidebar.js";
import { actionMethods } from "./actions.js";
import { dndMethods } from "./dnd.js";
import { menuMethods } from "./menus.js";
import { keyMethods } from "./keys.js";
import { healthMethods } from "./health.js";
import { markMethods } from "./marks.js";
import { changed as appChanged } from "./appdata.js";

// what each preference redraws when it changes (prefsChanged)
const QUIET_PREFS = new Set(["tabs", "folderViews", "sort", "view", "sidebar", "singleClick", "vimKeys", "confirmDelete", "conflict", "limit", "openDialog", "notify", "startIn", "newTabIn", "startFolder", "perFolder"]);
const RESORT_PREFS = new Set(["showHidden", "foldersFirst", "hiddenLast", "expandFolders", "groupBy"]);
const REPAINT_PREFS = new Set(["columns", "colWidths", "binarySizes", "relativeDates", "fullDates", "todayHighlight", "llColumns", "icons", "colors", "size", "density", "folderIcons", "info"]);
const SIDEBAR_PREFS = new Set(["favorites", "showFavorites", "volumeNames", "volumeOrder", "folderIcons"]);

class App {
  constructor() {
    this.tabs = [];
    this.current = null;
    this.closed = [];
    this.clipboard = null;
    this.shares = [];
    this.user = "";
    this.conns = [];
    this.connKey = null;
    this.hostname = "";
  }

  /** `early`: the init request main.js sent while the texts loaded. */
  async start(early) {
    loadLocal();
    this.translateChrome();
    this.popOutButton();
    $("#tab-new").innerHTML = svg("plus");
    $("#tab-new").onclick = () => this.newTab(this.newTabPath());
    $("#open-settings").innerHTML = svg("settings");
    $("#open-settings").onclick = () => openSettings();
    this.bindSidebarButton();
    addEventListener("rynas-files:auth-lost", () => this.needLogin());
    addEventListener("rynas-files:auth", () => this.sessionBack());
    // a new token from the shell: signed in again, maybe as someone else
    addEventListener("rynas-files:session", () => this.sameUser());
    // a phone on USB came or went (the shell passes on the server's event, administrators
    // only): told already while the devices' own stream is open (followDevices)
    addEventListener("rynas-files:devices", () => this.started && !this.devicesLive && this.loadConns());
    onLangChange(() => this.languageChanged());
    await this.boot(early);
  }

  /** What needs the server; run again by "Retry" when the files API did not answer. */
  async boot(early) {
    if (this.started || this.booting) return;
    this.booting = true;
    const init = await this.loadInit(early).finally(() => (this.booting = false));
    if (!init) return;
    this.clearBanner("unavailable");
    // the session's user: the preferences of another one (the local copy) are not theirs
    await loadRemote(init.prefs, init.whoami?.user);
    onChange((keys) => this.prefsChanged(keys));
    if (init.shares) this.applyShares(init.shares);
    if (init.conns) this.applyConns(init.conns);
    // a folder the shell asks for (/files/<path>, "Open in File") is the only one listed: the
    // tab that was current comes back without reading its folder until it is shown
    const asked = this.pendingOpen || [];
    this.pendingOpen = null;
    this.restoreTabs(!asked.length);
    this.bindKeys();
    this.bindGlobalDrop();
    this.bindUploadInputs();
    transfers.init(this);
    initUndo(this);
    if (!init.shares) this.loadShares();
    if (!init.conns) this.loadConns();
    if (init.whoami) this.checkHealth(init.whoami);
    this.started = true;
    for (const m of asked) this.openFromShell(m.path, m.select);
    // the sidebar's open trees are read once the folder shown is: never ahead of it
    // …and so are the phones on USB followed: their stream never delays the first listing
    const trees = () => {
      this.treesReady = true;
      this.renderSidebar();
      this.followDevices();
    };
    Promise.resolve(this.current?.ready).then(trees, trees);
  }

  /**
   * The shell asks for a folder (the address /files/<path>, or another page
   * linking here): a tab showing it, or a new one.
   */
  openFromShell(path, select) {
    if (!path) return;
    if (!this.started) return void (this.pendingOpen ||= []).push({ path, select });
    const p = "/" + path.replace(/^\/+|\/+$/g, "");
    const shown = this.tabs.find((tab) => tab.panes.some((pane) => pane.path === p));
    if (shown) {
      this.switchTab(shown);
      if (select) this.selectWhenReady(shown, select);
    } else this.openAt(p, select);
  }

  /** The shell switched language: what is drawn now is drawn again in the new one. */
  languageChanged() {
    this.translateChrome();
    this.renderTabs();
    this.renderSidebar();
    for (const pane of this.allPanes()) pane.translateToolbar();
    for (const pane of this.current?.panes || []) pane.render();
    transfers.renderAll?.();
  }

  /**
   * What the page needs to start, in one request (`early` when it was sent
   * already): who is there, preferences, shared folders and connections. A
   * part missing is undefined, and asked for later on its own; null: nothing
   * to start.
   */
  async loadInit(early) {
    try {
      return await (early || api.init());
    } catch (e) {
      if (e.status === 401) {
        // the shell's login screen is up already. The early request was refused before the page
        // listened for the session's end: its note now, or, signed in again meanwhile (the
        // page missed that too), the request again under the new session
        if (early && !authLost()) return this.loadInit();
        if (early) this.needLogin();
        return null;
      }
      if (e.status === 403) {
        this.adminOnly();
        return null;
      }
      if (e.status === 0 || e.status >= 500 || e.status === 404) {
        this.unavailable(e);
        return null;
      }
    }
    // a NAS without the init route, or a hiccup: the requests one by one
    const [whoami, prefs] = await Promise.all([api.whoami().catch(() => undefined), api.prefs().catch(() => undefined)]);
    return { whoami, prefs };
  }

  get pane() {
    return this.current?.pane;
  }

  paneChanged(pane) {
    if (this.current?.panes.includes(pane)) {
      this.renderTabs();
      this.renderSidebar();
    }
    this.saveTabs();
    if (pane === this.pane) emit("location", { path: pane.path });
  }

  selectionChanged(pane) {
    pane.renderInfo();
  }

  rememberSort(sort, pane) {
    save({ sort: { ...sort } });
    this.rememberFolder(pane);
  }

  rememberView(view, pane) {
    save({ view });
    this.rememberFolder(pane);
    this.saveTabs();
  }

  /** With "remember for each folder": this folder's view and sort, the 500 latest. */
  rememberFolder(pane) {
    if (!prefs.perFolder || !pane || pane.path === "/") return;
    const all = { ...prefs.folderViews };
    delete all[pane.path];
    all[pane.path] = { view: pane.view, sort: { ...pane.sort } };
    const keys = Object.keys(all);
    for (const k of keys.slice(0, Math.max(0, keys.length - 500))) delete all[k];
    save({ folderViews: all });
  }


  /**
   * Preferences changed (`keys`, or null for any): only what they touch is
   * redrawn. The tabs remembered after each folder opened redraw nothing,
   * so a double click in progress is not lost.
   */
  prefsChanged(keys) {
    const known = (k) => QUIET_PREFS.has(k) || RESORT_PREFS.has(k) || REPAINT_PREFS.has(k) || SIDEBAR_PREFS.has(k);
    const all = !keys || keys.some((k) => !known(k));
    const any = (set) => all || keys.some((k) => set.has(k));
    const resort = any(RESORT_PREFS);
    if (resort || any(REPAINT_PREFS)) {
      // the other tabs draw themselves when shown again
      for (const tab of this.tabs)
        for (const p of tab.panes) {
          if (resort) p.refilter();
          if (tab === this.current) p.render();
        }
    }
    if (all || keys.includes("folderIcons")) this.renderTabs();
    if (any(SIDEBAR_PREFS)) this.renderSidebar();
  }

  toggleHidden() {
    save({ showHidden: !prefs.showHidden });
    toast(prefs.showHidden ? t("files.main.hidden_files_shown") : t("files.main.hidden_files_not_shown"), { timeout: 1500 });
  }

  toggleInfo() {
    save({ info: !prefs.info });
    this.infoRoom();
  }

  /** The info panel on in a pane too narrow to show it: said, instead of nothing happening. */
  infoRoom() {
    // once drawn with the new setting
    requestAnimationFrame(() => {
      const pane = this.pane;
      if (prefs.info && pane?.infoEl && !pane.infoEl.offsetWidth) toast(t("files.pane.info_no_room"));
    });
  }

  allPanes() {
    return this.tabs.flatMap((t) => t.panes);
  }

  /** Reloads every pane showing one of these folders. */
  refreshFolders(paths) {
    this.treeForget(paths);
    const set = new Set(paths);
    // a folder opened in place in the details view counts as shown
    for (const p of this.allPanes()) if (set.has(p.path) || [...p.tree.keys()].some((k) => set.has(k))) p.reload();
  }

  refreshAfter(job) {
    // a copy or a move Ctrl+Z may undo records what it left
    jobFinished(job);
    if (job.op === "move" && job.state === "done" && !job.progress.errors) for (const p of job.info.sources) moveFolderIcons(p, joinPath(job.info.dest, baseName(p)));
    const dirs = new Set(job.info.sources.map(parentOf));
    // a deletion fills or empties a bin: the share's top shows which
    if (job.op === "delete") for (const p of job.info.sources) dirs.add("/" + p.split("/")[1]);
    if (job.info.dest) dirs.add(job.info.dest);
    // a synchronization wrote anywhere below its destination
    if (job.op === "sync") for (const p of this.allPanes()) if (p.path.startsWith(job.info.dest + "/")) dirs.add(p.path);
    this.refreshFolders([...dirs]);
    this.loadShares();
    // what the job changed in an app's folder: the destination, and the sources it removed
    if (job.state === "done") appChanged(["delete", "move", "perms"].includes(job.op) ? job.info.sources : [], job.info.dest ? [job.info.dest] : []);
  }

  openPath(path) {
    this.pane.go(path);
  }
}

// the rest of App's methods, by subject
Object.assign(App.prototype, tabMethods, sidebarMethods, actionMethods, dndMethods, menuMethods, keyMethods, healthMethods, markMethods);

// The first request goes out with the translation file, not after it: the answer needs no text
// (an error is put into words once the texts are in: loadInit, unavailable). The chain to the
// first folder is then one round trip shorter: texts and init together, then the listing.
const early = api.init();
// handled by loadInit: not an unhandled rejection meanwhile
early.catch(() => {});
await loadTable();
export const app = new App();
app.start(early);
