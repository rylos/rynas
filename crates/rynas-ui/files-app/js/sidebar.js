// The sidebar: favourites, shared folders by volume, remote connections;
// reordering them, their menus, ejecting USB drives. Methods of App (main.js).

import { api } from "./api.js";
import { sharePermissions, shareDescription } from "./perms.js";
import { prefs, save, userKey } from "./prefs.js";
import { t } from "./i18n.js";
import { esc, size, baseName, isDirLike, collator } from "./format.js";
import { svg, glyph, shareGlyph, folderGlyphHTML, isProtectedFolder, isSystemFolder, connGlyph } from "./icons.js";
import { $, toast, errorToast, openMenu, confirmBox, promptBox, copyText } from "./ui.js";
import { host } from "./host.js";
import * as transfers from "./transfers.js";
import { pickIcon } from "./iconpick.js";
import { isRemote, connId, isDevice, editConnection, renameConnection, parseAddress, serverAddress, startPath } from "./conns.js";
import { APPS, APPS_PATH, setAppFolders, appFolders } from "./appdata.js";
import { BACKUPS, BACKUPS_PATH, setBackupFolders, backupFolders, isBackupTop, pathLabel, backupsDisplay } from "./backups.js";
import { VERSIONS_PATH, loadNasBackups, nasBackupsShown } from "./nasbackups.js";

// a shared folder on a removable drive: `removable` from the server, or the
// volume names of USB and eSATA drives on volumes migrated as they are
// (volumeUSB1, volumeSATA1…)
const REMOVABLE = /^volume(USB|SATA)\d/i;
// the shared folders and subfolders whose tree is open (this browser only, for each user:
// `${TREE_KEY}:<user>`; the plain key is the one list for everybody of older versions)
const TREE_KEY = "rynas.files.tree";
// subfolders listed per folder at most
const TREE_MAX = 400;
// a folder whose subfolders could not be read (a busy NAS, a network blip) is asked again at a
// drawing of the sidebar after this long, or when its arrow is used; never in a loop
const TREE_RETRY_MS = 10_000;
// the File app's width at and below which the sidebar is an overlay (app.css, @container sf)
const NARROW_PX = 760;
const isRemovable = (s) => s.removable === true || REMOVABLE.test(s.volume || "");

// a moment within which the shared folders just read are not read again
const SHARES_FRESH_MS = 1500;

// the phones on USB followed (followDevices): the stream is opened again after this pause when
// it ends or fails, the pause doubling up to the longest while the NAS does not answer
const DEVICES_RETRY_MS = 3000;
const DEVICES_RETRY_MAX_MS = 60_000;
// a phone that is not ready: what its line under the name says (`state`, or `error` once failed)
const DEVICE_STATES = { starting: "files.sidebar.device_starting", disconnected: "files.sidebar.device_disconnected" };
const DEVICE_ERRORS = { timeout: "files.sidebar.device_timeout", permission_denied: "files.sidebar.device_permission_denied", remote_unreachable: "files.sidebar.device_unreachable" };

export const sidebarMethods = {
  /** The name a volume is shown with: the one given to it (the system volume's reserved
   * label "system" translated), else "Volume 1" from its mount; `plain` is the latter. */
  volumeTitle(vol) {
    if (vol === "home") return { title: t("files.sidebar.personal"), plain: t("files.sidebar.personal") };
    const plain = vol.replace("volume", t("files.sidebar.volume") + " ").replace("USB", "USB ");
    const given = this.volumeNames?.[vol];
    if (given === "system") return { title: t("files.sidebar.system"), plain: t("files.sidebar.system") };
    return { title: (prefs.volumeNames && given) || plain, plain };
  },

  applyShares(data) {
    this.shares = data.shares || [];
    // the apps' folders (administrators, when the Docker setting shows them)
    setAppFolders(data.apps);
    // the PCs' backups (administrators, when PCs send btrfs snapshots)
    setBackupFolders(data.backups);
    // the NAS backups' versions (every user shown a job): the entry comes when the answer does
    const had = nasBackupsShown();
    loadNasBackups().then((shown) => shown !== had && this.renderSidebar());
    this.user = data.user || this.user;
    this.volumeNames = data.volumes || {};
    this.hostname = data.hostname || "";
    this.sharesAt = Date.now();
    this.renderSidebar();
  },

  /** Reads the shared folders again (one request at a time); throws on failure. */
  fetchShares() {
    this.sharesReq ??= api
      .shares()
      .then((data) => {
        this.applyShares(data);
        return this.shares;
      })
      .finally(() => (this.sharesReq = null));
    return this.sharesReq;
  },

  /** The shared folders, for the pane at the top: those just read, else asked again. */
  async freshShares() {
    if (this.sharesAt && Date.now() - this.sharesAt < SHARES_FRESH_MS) return this.shares;
    return this.fetchShares();
  },

  async loadShares() {
    try {
      await this.fetchShares();
    } catch (e) {
      // a 401 has its banner already
      if (e.status === 403) this.adminOnly();
    }
  },

  applyConns(data) {
    const before = this.conns || [];
    this.conns = data.conns || [];
    this.connKey = data.key || null;
    // every phone the user may use, ready or not ({id, name, writable, state, error}): the ready
    // ones are connections already, the others show their state (an older NAS has none)
    this.deviceStates = Array.isArray(data.devices) ? data.devices : [];
    // a phone unplugged: the panes that showed it go home
    const gone = new Set(before.filter((c) => isDevice(c) && !this.conns.some((n) => n.id === c.id)).map((c) => c.id));
    if (gone.size) for (const p of this.allPanes()) if (gone.has(connId(p.path))) p.go("/");
    this.renderSidebar();
    const remote = this.allPanes().filter((p) => isRemote(p.path));
    remote.forEach((p) => p.renderChrome());
    // the tabs carry the connections' names and icons
    if (remote.length) this.renderTabs();
  },

  /** The connections the user saved (the phones on USB come and go on their own). */
  savedConns() {
    return (this.conns || []).filter((c) => !isDevice(c));
  },

  devices() {
    return (this.conns || []).filter(isDevice);
  },

  /** The phones plugged in that cannot be opened now: still starting, failed (`error`), or disconnected by a user. */
  offDevices() {
    const ready = new Set(this.devices().map((c) => c.id));
    return (this.deviceStates || []).filter((d) => !ready.has(d.id) && (d.state === "starting" || d.state === "failed" || d.state === "disconnected"));
  },

  /** The line under a phone that is not ready: its state, or why it failed. */
  deviceStateText(d) {
    if (d.state === "failed") return t(DEVICE_ERRORS[d.error] || "files.sidebar.device_unreachable");
    return t(DEVICE_STATES[d.state] || "files.sidebar.device_unreachable");
  },

  /**
   * Connect again (route `mtp/connect`): a phone that failed or was disconnected, still
   * plugged in, gets a new session; it shows as starting at once, then ready or failed (the
   * devices' stream, or the NAS's event, says when).
   */
  async connectDevice(d) {
    try {
      await api.connectDevice(d.id);
    } catch (e) {
      // unplugged meanwhile: the list as it is now
      if (e.code === "not_found") return void this.loadConns();
      return errorToast(e);
    }
    await this.loadConns();
  },

  deviceOffMenu(d, x, y) {
    if (!d || d.state === "starting") return;
    openMenu(x, y, [{ title: d.name }, { label: t("files.sidebar.connect_device_again"), icon: "refresh", action: () => this.connectDevice(d) }]);
  },

  /**
   * Follows the phones on USB (route `devices/stream`): a line `{"devices":true}` when it
   * opens, which covers what changed meanwhile, and at every change (plugged in, ready,
   * failed, gone) reads the connections again, for every user who may use the devices (the
   * shell's event `rynas-files:devices` reaches administrators only). Opened again after a
   * pause when it ends or fails; never again after a 204 (no devices for this user) or a 404
   * (a NAS without the route); after a 401 or 403, when the session is back (sessionBack).
   */
  async followDevices() {
    if (this.devicesFollow) return;
    const follow = (this.devicesFollow = {});
    let pause = DEVICES_RETRY_MS;
    for (;;) {
      let stop = false;
      try {
        const streamed = await api.devicesStream((line) => {
          if (!this.devicesLive) {
            this.devicesLive = true;
            pause = DEVICES_RETRY_MS;
          }
          if (line?.devices) this.loadConns();
        });
        stop = streamed === false;
      } catch (e) {
        stop = e?.status === 404 || e?.status === 401 || e?.status === 403;
      }
      this.devicesLive = false;
      if (stop) break;
      await new Promise((r) => setTimeout(r, pause));
      pause = Math.min(pause * 2, DEVICES_RETRY_MAX_MS);
    }
    if (this.devicesFollow === follow) this.devicesFollow = null;
  },

  deviceMenu(conn, x, y) {
    const path = startPath(conn);
    const fav = (prefs.favorites || []).some((f) => f.path === path);
    openMenu(x, y, [
      { title: conn.name },
      { label: t("files.common.open"), icon: "forward", action: () => this.pane.go(path) },
      { label: t("files.common.open_in_new_tab"), icon: "plus", action: () => this.newTab(path) },
      this.isSplit() && { label: t("files.common.open_in_other_pane"), icon: "split", action: () => this.other().go(path) },
      "-",
      fav ? { label: t("files.common.remove_favorites"), icon: "star", action: () => this.toggleFavorite(path) } : { label: t("files.common.add_favorites"), icon: "star", action: () => this.toggleFavorite(path) },
      "-",
      { label: t("files.sidebar.disconnect_device"), icon: "eject", action: () => this.disconnectDevice(conn) },
    ]);
  },

  /**
   * Closes a phone's session (route `mtp/disconnect`): it can be unplugged, and comes back when
   * plugged in again. The NAS refuses (`busy`) while a job goes through the device, whoever's:
   * this user's are told here before asking (an upload from this computer into it included,
   * which is no job of the NAS), another user's by that answer, in the same words.
   */
  async disconnectDevice(conn) {
    const inUse = (p) => connId(p) === conn.id;
    const busy = () => toast(t("files.sidebar.transfers_running_on_s_wait", { s: conn.name }), { kind: "error" });
    if (transfers.all().some((j) => !transfers.finished(j) && [...(j.info.sources || []), j.info.dest].some(inUse))) return busy();
    try {
      await api.disconnectDevice(conn.id);
    } catch (e) {
      return e.code === "busy" ? busy() : errorToast(e);
    }
    toast(t("files.sidebar.d_disconnected_can_unplugged", { d: conn.name }), { kind: "ok" });
    for (const p of this.allPanes()) if (inUse(p.path)) p.go("/");
    await this.loadConns();
  },

  async loadConns() {
    // the devices' events come in bursts (gone, plugged): only the latest answer is applied, an
    // older one landing last would show a list that is no longer true
    const seq = (this.connsSeq = (this.connsSeq || 0) + 1);
    try {
      const data = await api.conns();
      if (seq === this.connsSeq) this.applyConns(data);
    } catch {}
  },

  connOf(path) {
    const id = connId(path);
    return id ? this.conns.find((c) => c.id === id) || null : null;
  },

  /** The last part of a path; a connection's root goes by its name. */
  pathName(path) {
    if (path === APPS_PATH) return t("files.common.app_data");
    if (path === BACKUPS_PATH) return t("files.common.backups");
    // a PC's snapshot by its date (the tab's tooltip keeps the real path)
    const snapshot = pathLabel(path);
    if (snapshot) return snapshot;
    return isRemote(path) && path.split("/").filter(Boolean).length === 1 ? this.connName(path) : baseName(path);
  },

  connName(path) {
    return this.connOf(path)?.name || t("files.sidebar.connection_deleted");
  },

  /** A path as people read it: a server's own address for a remote one. */
  displayPath(path) {
    const c = this.connOf(path);
    return c ? serverAddress(c, path, "smb") : backupsDisplay(path);
  },

  /** A path to copy: the real one ("PC backups/…" is only for reading), a server's own
   *  address for a remote one. */
  copyPath(path) {
    const c = this.connOf(path);
    return c ? serverAddress(c, path, "smb") : path;
  },

  async addConnection(draft = {}) {
    const saved = await editConnection(draft, this.connKey);
    if (!saved) return null;
    await this.loadConns();
    return saved;
  },

  async editConn(conn) {
    const saved = await editConnection(conn, this.connKey);
    if (saved) await this.loadConns();
  },

  async renameConn(conn) {
    const name = await promptBox({ title: t("files.sidebar.rename_connection"), label: t("files.common.name_in_sidebar"), value: conn.name, ok: t("files.common.rename"), validate: (v) => (!v.trim() ? t("files.sidebar.name_cannot_empty") : null) });
    if (!name || name.trim() === conn.name) return;
    try {
      await renameConnection(conn, name.trim());
      await this.loadConns();
    } catch (e) {
      errorToast(e);
    }
  },

  async deleteConn(conn) {
    const ok = await confirmBox({ title: t("files.sidebar.delete_connection_ask"), message: t("files.sidebar.n_leaves_sidebar_saved_password", { n: esc(conn.name) }), ok: t("files.common.delete"), danger: true });
    if (!ok) return;
    try {
      await api.deleteConn(conn.id);
      await this.loadConns();
      for (const p of this.allPanes()) if (connId(p.path) === conn.id) p.go("/");
    } catch (e) {
      errorToast(e);
    }
  },

  async moveConn(from, to) {
    const ids = this.savedConns().map((c) => c.id);
    to = Math.max(0, Math.min(ids.length - 1, to));
    if (from === to) return;
    const [moved] = ids.splice(from, 1);
    ids.splice(to, 0, moved);
    // the devices stay after the saved connections
    const rank = (c) => (isDevice(c) ? ids.length : ids.indexOf(c.id));
    this.conns.sort((a, b) => rank(a) - rank(b));
    this.renderSidebar();
    try {
      await api.orderConns(ids);
    } catch (e) {
      errorToast(e);
    }
  },

  connMenu(conn, x, y) {
    if (isDevice(conn)) return this.deviceMenu(conn, x, y);
    const saved = this.savedConns();
    const i = saved.indexOf(conn);
    const path = startPath(conn);
    const fav = (prefs.favorites || []).some((f) => f.path === path);
    openMenu(x, y, [
      { title: conn.host },
      { label: t("files.common.open"), icon: "forward", action: () => this.pane.go(path) },
      { label: t("files.common.open_in_new_tab"), icon: "plus", action: () => this.newTab(path) },
      this.isSplit() && { label: t("files.common.open_in_other_pane"), icon: "split", action: () => this.other().go(path) },
      conn.kind === "smb" && conn.path && { label: t("files.sidebar.server_shared_folders"), icon: "server", action: () => this.pane.go("/:" + conn.id) },
      "-",
      { label: t("files.sidebar.rename"), icon: "rename", action: () => this.renameConn(conn) },
      { label: t("files.sidebar.edit"), icon: "settings", action: () => this.editConn(conn) },
      i > 0 && { label: t("files.sidebar.move_up"), icon: "up", action: () => this.moveConn(i, i - 1) },
      i < saved.length - 1 && { label: t("files.sidebar.move_down"), icon: "up", action: () => this.moveConn(i, i + 1) },
      "-",
      fav ? { label: t("files.common.remove_favorites"), icon: "star", action: () => this.toggleFavorite(path) } : { label: t("files.common.add_favorites"), icon: "star", action: () => this.toggleFavorite(path) },
      { label: t("files.common.copy_address"), icon: "link", action: () => copyText(serverAddress(conn, path, "smb")) },
      "-",
      { label: t("files.sidebar.delete_connection"), icon: "trash", danger: true, action: () => this.deleteConn(conn) },
    ]);
  },

  /**
   * An address typed in the path bar: \\server\share, smb://, sftp://,
   * the NAS itself, /volume1/share… A server with no connection yet opens
   * the dialog to add one.
   */
  async goAddress(text, pane = this.pane) {
    const v = text.trim();
    if (isRemote(v)) return pane.go(v);
    const a = /^(\\\\|\/\/|smb:|cifs:|sftp:|ssh:)/i.test(v) ? parseAddress(v) : null;
    if (!a) return pane.go(v.replace(/\\/g, "/").replace(/^\/volume\d+/, ""));
    const host = a.host.toLowerCase();
    const short = (h) => h.split(".")[0];
    const nas = [location.hostname, this.hostname].filter(Boolean).map((h) => h.toLowerCase());
    if (a.kind !== "sftp" && nas.some((n) => n === host || short(n) === short(host))) return pane.go("/" + a.path);
    const conn = this.conns.find((c) => (c.host.toLowerCase() === host || short(c.host.toLowerCase()) === short(host)) && (!a.kind || c.kind === a.kind) && (!a.port || !c.port || c.port === a.port));
    if (conn) return pane.go("/:" + conn.id + (a.path ? "/" + a.path : ""));
    const saved = await this.addConnection({ kind: a.kind || "smb", host: v });
    if (saved) pane.go(startPath(saved));
  },

  // ---- the folder tree under each shared folder ----
  // Opened with its arrow; inside an open shared folder it follows the folder
  // the pane shows. The subfolders are read when first opened.

  treeState() {
    if (!this.tree) {
      let open = [];
      try {
        // the one list for everybody of older versions: whose it is cannot be told
        localStorage.removeItem(TREE_KEY);
        const key = userKey(TREE_KEY);
        open = key ? JSON.parse(localStorage.getItem(key) || "[]") : [];
      } catch {
        open = [];
      }
      // failed: path → when its subfolders could not be read (TREE_RETRY_MS)
      this.tree = { open: new Set(Array.isArray(open) ? open.filter((p) => typeof p === "string") : []), closed: new Set(), kids: new Map(), loading: new Set(), failed: new Map() };
    }
    return this.tree;
  },

  /** Whether `path`'s subfolders show: opened by hand, or on the way to the folder shown (a close wins). */
  treeOpen(path, cur) {
    const tr = this.treeState();
    if (tr.closed.has(path)) return false;
    if (tr.open.has(path)) return true;
    const top = "/" + path.split("/")[1];
    return top !== path && tr.open.has(top) && !tr.closed.has(top) && (cur === path || cur.startsWith(path + "/"));
  },

  treeToggle(path) {
    const tr = this.treeState();
    if (this.treeOpen(path, this.pane?.path || "/")) {
      tr.open.delete(path);
      tr.closed.add(path);
    } else {
      tr.open.add(path);
      tr.closed.delete(path);
      // opened by hand: a read that failed is tried again now
      tr.failed.delete(path);
    }
    try {
      const key = userKey(TREE_KEY);
      if (key) localStorage.setItem(key, JSON.stringify([...tr.open].slice(-200)));
    } catch {
      // not kept: the tree opens as before next time
    }
    this.renderSidebar();
  },

  /** The subfolders of `path` (names), or undefined while they are read. */
  treeKids(path) {
    const tr = this.treeState();
    if (tr.kids.has(path)) return tr.kids.get(path);
    // at start the folder shown is read first (boot): the trees wait for it, drawn as "…"
    if (!this.treesReady) return undefined;
    // read a moment ago and failed: nothing below for now, asked again at a later drawing
    if (tr.failed.has(path) && Date.now() - tr.failed.get(path) < TREE_RETRY_MS) return [];
    if (!tr.loading.has(path)) {
      tr.loading.add(path);
      api
        .list(path)
        .then(
          (data) => {
            tr.failed.delete(path);
            // the NAS's own folders (#recycle, #snapshot, @eaDir…) and other systems' never show
            const dirs = data.entries.filter((e) => isDirLike(e) && !isProtectedFolder(e) && !isSystemFolder(e.name));
            tr.kids.set(path, dirs.map((e) => e.name).sort(collator.compare));
          },
          (e) => {
            // a refusal (no permission, gone) stays one: nothing below; a busy NAS or a network
            // blip is not kept as "no subfolders", a later drawing asks again
            const refused = e?.status >= 400 && e.status < 500 && e.status !== 408 && e.status !== 429 && e.code !== "busy";
            if (refused) tr.kids.set(path, []);
            else tr.failed.set(path, Date.now());
          },
        )
        .finally(() => {
          tr.loading.delete(path);
          this.renderSidebar();
        });
    }
    return undefined;
  },

  /** Folders changed on the NAS: their subfolders are read again. */
  treeForget(paths) {
    const tr = this.tree;
    if (!tr) return;
    let hit = false;
    for (const p of paths) {
      const known = tr.kids.delete(p);
      const failed = tr.failed.delete(p);
      hit = known || failed || hit;
    }
    if (hit) this.renderSidebar();
  },

  treeHTML(path, depth, cur) {
    const kids = this.treeKids(path);
    const pad = `style="padding-left:${10 + Math.min(depth, 8) * 12}px"`;
    if (kids === undefined) return `<div class="tree-wait" ${pad}>…</div>`;
    const visible = (names) => names.filter((n) => prefs.showHidden || !n.startsWith("."));
    const shown = visible(kids);
    let html = "";
    for (const name of shown.slice(0, TREE_MAX)) {
      const p = `${path}/${name}`;
      const open = this.treeOpen(p, cur);
      const known = this.tree.kids.get(p);
      const leaf = known !== undefined && !visible(known).length;
      html += `<button class="side-item tree-item ${cur === p ? "active" : ""}" data-path="${esc(p)}" ${pad}><span class="si-tree ${open ? "open" : ""} ${leaf ? "leaf" : ""}" data-tree="${esc(p)}" role="button" aria-expanded="${open}" aria-label="${esc(t("files.sidebar.subfolders"))}">${svg("chev")}</span><i class="gi">${folderGlyphHTML(p, name, glyph({ kind: "d", name }))}</i><span class="si-text"><span class="si-name">${esc(name)}</span></span></button>`;
      if (open) html += this.treeHTML(p, depth + 1, cur);
    }
    if (shown.length > TREE_MAX) html += `<div class="tree-wait" ${pad}>… ${esc(t("files.common.n_more", { n: shown.length - TREE_MAX }))}</div>`;
    return html;
  },

  renderSidebar() {
    const el = $("#sidebar");
    const cur = this.pane?.path || "/";
    const item = (path, name, gl, sub = "", extra = "", fav = null, gone = false, arrow = "") => {
      // with its tree open, a shared folder is lit only when it is the folder shown
      const active = cur === path || (path !== "/" && cur.startsWith(path + "/") && !extra.includes("nested") && !arrow.includes(" open"));
      const favAttrs = fav === null ? "" : ` data-fav="${fav}" draggable="true"`;
      return `<button class="side-item ${active ? "active" : ""} ${gone ? "gone" : ""} ${arrow ? "has-tree" : ""}" data-path="${esc(path)}"${favAttrs}>${arrow}<i class="gi">${gl}</i><span class="si-text"><span class="si-name">${esc(name)}</span>${sub}</span>${extra.replace("nested", "")}</button>`;
    };
    let html = "";
    const favs = prefs.favorites || [];
    if (prefs.showFavorites) {
      html += `<div class="side-title fav-title">${t("files.sidebar.favorites")}</div>`;
      // a favourite on a shared folder that is gone (a USB drive unplugged)
      const there = new Set(this.shares.map((s) => s.name));
      // …or an app's folder no longer shown (the app removed, the setting off)
      const appGone = (p) => !appFolders().length || (p !== APPS_PATH && !appFolders().some((a) => a.name === p.split("/")[2]));
      // …or a PC's backup no longer there
      const backupGone = (p) => !backupFolders().length || (p !== BACKUPS_PATH && !backupFolders().some((b) => b.name === p.split("/")[2]));
      const top = (f) => f.path.split("/")[1];
      const gone = (f) => (isRemote(f.path) ? !this.connOf(f.path) : top(f) === APPS ? appGone(f.path) : top(f) === BACKUPS ? backupGone(f.path) : this.shares.length && !there.has(top(f)));
      if (favs.length) html += favs.map((f, i) => item(f.path, f.name || baseName(f.path), f.path.split("/").length === 2 && isRemote(f.path) ? connGlyph(this.connOf(f.path)) : folderGlyphHTML(f.path, baseName(f.path), glyph({ kind: "d", name: baseName(f.path) })), gone(f) ? `<span class="si-sub">${t("files.sidebar.not_available")}</span>` : "", "nested" + (gone(f) ? "" : this.ejectButton(f.path)), i, gone(f))).join("");
      else html += `<div class="hint" style="padding:2px 10px 6px">${t("files.sidebar.ctrl_d_adds_open_folder")}</div>`;
    }
    const volumes = new Map();
    for (const s of this.shares) {
      const v = s.home ? "home" : s.volume;
      if (!volumes.has(v)) volumes.set(v, []);
      volumes.get(v).push(s);
    }
    for (const vol of this.volumeOrder([...volumes.keys()])) {
      const list = volumes.get(vol);
      const first = list[0];
      const used = first.total ? 1 - first.free / first.total : 0;
      // the name given to the volume, with the plain one as the tooltip
      const { title, plain } = this.volumeTitle(vol);
      html += `<div class="side-title vol-title" data-vol="${esc(vol)}" draggable="true"${title !== plain ? ` title="${esc(plain)}"` : ""}><span>${esc(title)}</span>${first.total && vol !== "home" ? `<span title="${t("files.common.f_free_t", { f: size(first.free), t: size(first.total) })}">${size(first.free)}</span>` : ""}</div>`;
      if (first.total && vol !== "home") html += `<div class="vol-bar ${used > 0.95 ? "full" : used > 0.85 ? "high" : ""}" style="margin:0 10px 6px"><div style="width:${(used * 100).toFixed(1)}%"></div></div>`;
      for (const s of list) {
        const badges = (s.encrypted ? `<span class="si-lock" title="${t("files.sidebar.encrypted_folder")}">${svg("lock")}</span>` : "") + (s.hidden ? `<span class="si-badge" title="${t("files.sidebar.hidden_on_network")}">${t("files.sidebar.hidden_badge")}</span>` : "") + (s.holds_backup ? `<span class="si-badge" title="${esc(t("files.sidebar.overlaps_backup_folder_pc_pc", { pc: s.holds_backup }))}">${t("files.common.read_only")}</span>` : "") + this.ejectButton("/" + s.name);
        const top = "/" + s.name;
        const open = this.treeOpen(top, cur);
        const arrow = `<span class="si-tree${open ? " open" : ""}" data-tree="${esc(top)}" role="button" aria-expanded="${open}" title="${esc(t("files.sidebar.subfolders"))}" aria-label="${esc(t("files.sidebar.subfolders"))}">${svg("chev")}</span>`;
        html += item(top, s.home ? t("files.sidebar.home_u", { u: this.user }) : s.name, folderGlyphHTML(top, s.name, s.home ? shareGlyph("home") : shareGlyph(s.name)), s.comment ? `<span class="si-sub">${esc(s.comment)}</span>` : "", badges, null, false, arrow);
        if (open) html += this.treeHTML(top, 1, cur);
      }
    }
    const apps = appFolders();
    if (apps.length) {
      html += `<div class="side-title"><span>${t("files.sidebar.apps")}</span></div>`;
      html += item(APPS_PATH, t("files.common.app_data"), svg("box"), `<span class="si-sub">${t("files.sidebar.n_folders", { n: apps.length })}</span>`);
    }
    const backups = backupFolders();
    if (backups.length) {
      // one entry, no section title of its own (it would say "Backups" twice): a rule sets it apart
      html += `<div class="side-sep"></div>`;
      // the same icon as its tab
      html += item(BACKUPS_PATH, t("files.common.backups"), folderGlyphHTML(BACKUPS_PATH, t("files.common.backups"), glyph({ kind: "d", name: t("files.common.backups") })), `<span class="si-sub">${t("files.common.read_only")}</span>`);
    }
    // the versions of the NAS backup jobs (rynasd says whether this user is shown any)
    if (nasBackupsShown()) {
      if (!backups.length) html += `<div class="side-sep"></div>`;
      const title = t("files.nasbackups.title");
      html += item(VERSIONS_PATH, title, folderGlyphHTML(VERSIONS_PATH, title, svg("clock")), `<span class="si-sub">${t("files.common.read_only")}</span>`);
    }
    const devices = this.devices();
    const off = this.offDevices();
    if (devices.length || off.length) {
      html += `<div class="side-title"><span>${t("files.sidebar.devices")}</span></div>`;
      html += devices
        .map((c) => {
          const path = startPath(c);
          const active = connId(cur) === c.id;
          const sub = c.auth === "read-only" ? `USB · ${t("files.common.read_only")}` : "USB";
          return `<button class="side-item ${active ? "active" : ""}" data-path="${esc(path)}" data-device="${esc(c.id)}"><i class="gi">${connGlyph(c)}</i><span class="si-text"><span class="si-name">${esc(c.name)}</span><span class="si-sub">${esc(sub)}</span></span><span class="si-eject si-disconnect" role="button" data-device="${esc(c.id)}" title="${t("files.sidebar.disconnect_device")}">${svg("eject")}</span></button>`;
        })
        .join("");
      // not ready: a turning ring while it opens; failed (with why) or disconnected, a click
      // connects it again
      html += off
        .map((d) => {
          const starting = d.state === "starting";
          const state = this.deviceStateText(d);
          const again = t("files.sidebar.connect_device_again");
          const icon = starting ? `<span class="si-spin" aria-hidden="true"></span>` : svg("phone");
          const action = starting ? "" : `<span class="si-again" aria-hidden="true">${svg("refresh")}</span>`;
          const attrs = starting ? ` aria-disabled="true"` : ` title="${esc(again)}" aria-label="${esc(`${d.name} · ${state} · ${again}`)}"`;
          return `<button class="side-item device-off${starting ? "" : " gone"}" data-device-off="${esc(d.id)}"${attrs}><i class="gi">${icon}</i><span class="si-text"><span class="si-name">${esc(d.name)}</span><span class="si-sub">${esc(state)}</span></span>${action}</button>`;
        })
        .join("");
    }
    html += `<div class="side-title conn-title"><span>${t("files.sidebar.connections")}</span><button class="side-add" title="${t("files.common.new_connection")}">${svg("plus")}</button></div>`;
    const saved = this.savedConns();
    if (saved.length) {
      html += saved
        .map((c, i) => {
          const path = startPath(c);
          const active = connId(cur) === c.id;
          return `<button class="side-item ${active ? "active" : ""}" data-path="${esc(path)}" data-conn="${i}" draggable="true"><i class="gi">${connGlyph(c)}</i><span class="si-text"><span class="si-name">${esc(c.name)}</span><span class="si-sub">${esc((c.kind === "sftp" ? "SFTP · " : "") + c.host)}</span></span></button>`;
        })
        .join("");
    } else html += `<div class="hint" style="padding:2px 10px 6px">${t("files.sidebar.smb_sftp_servers_server_in")}</div>`;
    el.innerHTML = html;
    el.querySelector(".side-add").onclick = async () => {
      const saved = await this.addConnection();
      if (saved) this.pane.go(startPath(saved));
    };
    this.bindConnDrag(el);
    el.querySelectorAll(".si-tree").forEach((c) => {
      c.onclick = (e) => {
        e.stopPropagation();
        if (!c.classList.contains("leaf")) this.treeToggle(c.dataset.tree);
      };
    });
    el.querySelectorAll(".si-eject").forEach((b) => {
      b.onclick = (e) => {
        e.stopPropagation();
        const device = b.dataset.device && this.devices().find((c) => c.id === b.dataset.device);
        if (device) this.disconnectDevice(device);
        else this.eject(b.dataset.share);
      };
    });
    // a phone that is not ready opens nothing: a click connects it again (not while it starts)
    el.querySelectorAll("[data-device-off]").forEach((b) => {
      const d = this.offDevices().find((x) => x.id === b.dataset.deviceOff);
      b.onclick = () => d && d.state !== "starting" && this.connectDevice(d);
      b.oncontextmenu = (e) => {
        e.preventDefault();
        this.deviceOffMenu(d, e.clientX, e.clientY);
      };
    });
    el.querySelectorAll(".side-item[data-path]").forEach((b) => {
      b.onclick = () => {
        // laid over the panes (narrow widths): out of the way of the folder opened
        this.sideOverlay(false);
        this.pane.go(b.dataset.path);
        // the sidebar is drawn again and the button clicked goes with it: the keys go to the list
        this.pane.focus();
      };
      b.onauxclick = (e) => e.button === 1 && this.newTab(b.dataset.path, false);
      b.oncontextmenu = (e) => {
        e.preventDefault();
        if (b.dataset.conn !== undefined) return this.connMenu(this.savedConns()[+b.dataset.conn], e.clientX, e.clientY);
        if (b.dataset.device !== undefined) return this.deviceMenu(this.devices().find((c) => c.id === b.dataset.device), e.clientX, e.clientY);
        this.sideMenu(b.dataset.path, e.clientX, e.clientY, b.dataset.fav === undefined ? null : +b.dataset.fav);
      };
      this.makeDropTarget(b, () => b.dataset.path, null, { here: () => this.pane.path, open: (d) => this.pane.go(d) });
    });
    this.bindFavoriteDrag(el);
    this.bindVolumeDrag(el);
  },

  // ---- narrow widths ----
  // At NARROW_PX and below (a phone) the panes take the whole width and the sidebar is laid
  // over them, opened from the button at the start of the tab bar (or Ctrl+B): shared folders
  // stay one tap away, and so do what only the sidebar lists (phones on USB, connections, the
  // apps' data, the PCs' backups). Wider, it is beside the panes, shown or hidden by Ctrl+B.

  narrow() {
    return (host.box?.clientWidth || Infinity) <= NARROW_PX;
  },

  /** Lays the sidebar over the panes, or takes it away (only drawn so at narrow widths: app.css). */
  sideOverlay(open) {
    const app = $("#app");
    if (!app || app.classList.contains("side-open") === !!open) return;
    app.classList.toggle("side-open", !!open);
    $("#side-btn")?.setAttribute("aria-expanded", String(!!open));
  },

  /** Ctrl+B: the sidebar shown or hidden for good, or at narrow widths laid over the panes or taken away. */
  toggleSidebar() {
    if (this.narrow()) return this.sideOverlay(!$("#app").classList.contains("side-open"));
    save({ sidebar: !prefs.sidebar });
  },

  /** The tab bar's button of narrow widths, and what takes the overlay away. */
  bindSidebarButton() {
    const b = $("#side-btn");
    if (!b) return;
    b.innerHTML = svg("sidebar");
    b.onclick = () => this.sideOverlay(!$("#app").classList.contains("side-open"));
    // a tap on the panes or the tab bar (the button aside) closes it, as a menu
    for (const sel of ["#workspace", "#tabs"]) $(sel).addEventListener("pointerdown", () => this.sideOverlay(false));
  },

  /**
   * The groups of the sidebar: the order chosen (dragging a title,
   * or its menu), the others after it in the natural one: personal home,
   * volume1, volume2…, then USB and the rest.
   */
  volumeOrder(vols) {
    const rank = (v) => {
      if (v === "home") return [0, 0];
      const m = v.match(/^volume(\d+)$/);
      if (m) return [1, +m[1]];
      const u = v.match(/^volumeUSB(\d+)$/);
      if (u) return [2, +u[1]];
      return [3, 0];
    };
    const natural = [...vols].sort((a, b) => {
      const [x, y] = [rank(a), rank(b)];
      return x[0] - y[0] || x[1] - y[1] || a.localeCompare(b);
    });
    const saved = (prefs.volumeOrder || []).filter((v) => vols.includes(v));
    return [...saved, ...natural.filter((v) => !saved.includes(v))];
  },

  moveVolume(vol, to) {
    const order = this.volumeOrder([...new Set(this.shares.map((s) => (s.home ? "home" : s.volume)))]);
    const from = order.indexOf(vol);
    if (from < 0) return;
    to = Math.max(0, Math.min(order.length - 1, to));
    if (from === to) return;
    order.splice(from, 1);
    order.splice(to, 0, vol);
    save({ volumeOrder: order });
  },

  /**
   * Items of the sidebar that reorder by dragging (favourites, connections,
   * volume groups): a line shows where the item lands, `move(from, to)`
   * gets the indexes in `items`.
   */
  bindReorder(items, type, move) {
    const clear = () => items.forEach((x) => x.classList.remove("fav-before", "fav-after"));
    items.forEach((b, i) => {
      b.addEventListener("dragstart", (e) => {
        e.dataTransfer.setData(type, String(i));
        e.dataTransfer.effectAllowed = "move";
      });
      b.addEventListener("dragover", (e) => {
        if (!e.dataTransfer.types.includes(type)) return;
        e.preventDefault();
        e.stopPropagation();
        const r = b.getBoundingClientRect();
        clear();
        b.classList.add(e.clientY < r.top + r.height / 2 ? "fav-before" : "fav-after");
      });
      b.addEventListener("dragleave", () => b.classList.remove("fav-before", "fav-after"));
      b.addEventListener("drop", (e) => {
        if (!e.dataTransfer.types.includes(type)) return;
        e.preventDefault();
        e.stopPropagation();
        const after = b.classList.contains("fav-after");
        clear();
        const from = +e.dataTransfer.getData(type);
        let to = i + (after ? 1 : 0);
        if (from < to) to--;
        move(from, to);
      });
      b.addEventListener("dragend", clear);
    });
  },

  bindVolumeDrag(el) {
    const titles = [...el.querySelectorAll(".vol-title")];
    this.bindReorder(titles, "application/x-rynas-files-vol", (from, to) => titles[from] && this.moveVolume(titles[from].dataset.vol, to));
    titles.forEach((b, i) => {
      b.oncontextmenu = (e) => {
        e.preventDefault();
        openMenu(e.clientX, e.clientY, [
          i > 0 && { label: t("files.sidebar.move_up"), icon: "up", action: () => this.moveVolume(b.dataset.vol, i - 1) },
          i < titles.length - 1 && { label: t("files.sidebar.move_down"), icon: "up", action: () => this.moveVolume(b.dataset.vol, i + 1) },
          (prefs.volumeOrder || []).length > 0 && "-",
          (prefs.volumeOrder || []).length > 0 && { label: t("files.sidebar.default_order"), icon: "refresh", action: () => save({ volumeOrder: [] }) },
          ...(() => {
            const share = this.shares.find((s) => s.volume === b.dataset.vol && isRemovable(s));
            return share ? ["-", { label: t("files.common.eject"), icon: "eject", action: () => this.eject(share.name) }] : [];
          })(),
        ]);
      };
    });
  },

  /** Connections reorder by dragging, like the favourites. */
  bindConnDrag(el) {
    this.bindReorder([...el.querySelectorAll("[data-conn]")], "application/x-rynas-files-conn", (from, to) => this.moveConn(from, to));
  },

  /** Favourites reorder by dragging; a folder dropped on their title becomes one. */
  bindFavoriteDrag(el) {
    this.bindReorder([...el.querySelectorAll("[data-fav]")], "application/x-rynas-files-fav", (from, to) => this.moveFavorite(from, to));
    const title = el.querySelector(".fav-title");
    if (!title) return;
    title.addEventListener("dragover", (e) => {
      if (!e.dataTransfer.types.includes("application/x-rynas-files")) return;
      e.preventDefault();
      title.classList.add("drop");
    });
    title.addEventListener("dragleave", () => title.classList.remove("drop"));
    title.addEventListener("drop", (e) => {
      title.classList.remove("drop");
      const raw = e.dataTransfer.getData("application/x-rynas-files");
      if (!raw) return;
      e.preventDefault();
      const known = new Set((prefs.favorites || []).map((f) => f.path));
      const dirs = JSON.parse(raw).paths.filter((p) => !known.has(p) && this.allPanes().some((pane) => pane.visible.some((x) => x.path === p && isDirLike(x))));
      if (dirs.length) save({ favorites: [...(prefs.favorites || []), ...dirs.map((p) => ({ path: p, name: baseName(p) }))] });
    });
  },

  moveFavorite(from, to) {
    const favs = [...(prefs.favorites || [])];
    if (from < 0 || from >= favs.length) return;
    to = Math.max(0, Math.min(favs.length - 1, to));
    if (from === to) return;
    const [moved] = favs.splice(from, 1);
    favs.splice(to, 0, moved);
    save({ favorites: favs });
  },

  sideMenu(path, x, y, favIndex = null) {
    const fav = (prefs.favorites || []).some((f) => f.path === path);
    const share = this.shares.find((s) => "/" + s.name === path);
    const last = (prefs.favorites || []).length - 1;
    openMenu(x, y, [
      favIndex !== null && favIndex > 0 && { label: t("files.sidebar.move_up"), icon: "up", action: () => this.moveFavorite(favIndex, favIndex - 1) },
      favIndex !== null && favIndex < last && { label: t("files.sidebar.move_down"), icon: "up", action: () => this.moveFavorite(favIndex, favIndex + 1) },
      favIndex !== null && (favIndex > 0 || favIndex < last) && "-",
      { label: t("files.common.open"), icon: "forward", action: () => this.pane.go(path) },
      { label: t("files.common.open_in_new_tab"), icon: "plus", action: () => this.newTab(path) },
      this.isSplit() && { label: t("files.common.open_in_other_pane"), icon: "split", action: () => this.other().go(path) },
      share?.recycle && { label: t("files.sidebar.open_recycle_bin"), icon: "trash", action: () => this.pane.go(path + "/#recycle") },
      share?.recycle && { label: t("files.common.empty_recycle_bin"), icon: "trash", danger: true, action: () => this.emptyBin(path + "/#recycle") },
      !isRemote(path) && !isBackupTop(path) && { label: t("files.common.space_analysis"), icon: "pie", action: () => this.analyseSpace(path) },
      "-",
      fav ? { label: t("files.common.remove_favorites"), icon: "star", action: () => this.toggleFavorite(path) } : { label: t("files.common.add_favorites"), icon: "star", action: () => this.toggleFavorite(path) },
      { label: t("files.common.copy_path"), icon: "link", action: () => copyText(this.copyPath(path)) },
      !(isRemote(path) && path.split("/").length === 2) && { label: t("files.sidebar.icon"), icon: "palette", action: () => pickIcon({ x, y }, path) },
      share && !share.home && share.volume && !this.removableShare(path) && { label: t("files.sidebar.description"), icon: "rename", action: () => shareDescription(share) },
      share && !share.home && share.volume && !this.removableShare(path) && { label: t("files.common.permissions_menu"), icon: "shield", action: () => sharePermissions(share) },
      this.removableShare(path) && "-",
      this.removableShare(path) && { label: t("files.common.eject"), icon: "eject", action: () => this.eject(this.removableShare(path).name) },
    ]);
  },

  /** The shared folder on a USB or eSATA drive that holds `path`, if any. */
  removableShare(path) {
    if (!path || isRemote(path)) return null;
    const name = path.split("/")[1];
    return this.shares.find((s) => s.name === name && isRemovable(s)) || null;
  },

  ejectButton(path) {
    const share = this.removableShare(path);
    return share ? `<span class="si-eject" role="button" data-share="${esc(share.name)}" title="${t("files.common.eject")}">${svg("eject")}</span>` : "";
  },

  /**
   * Ejects the drive of a shared folder (route `eject` of the files API:
   * unmounts every partition of the drive and powers it off). The shared
   * folders of the same drive go with it.
   */
  async eject(shareName) {
    const share = this.shares.find((s) => s.name === shareName);
    if (!share) return toast(t("files.sidebar.drive_s_not_appear_connected", { s: shareName }), { kind: "error" });
    // the other shared folders of the same drive (`device` from the server, else the volume)
    const same = (s) => (share.device ? s.device === share.device : s.volume === share.volume);
    const names = this.shares.filter((s) => isRemovable(s) && same(s)).map((s) => s.name);
    const inUse = (p) => names.some((n) => p === "/" + n || p?.startsWith("/" + n + "/"));
    if (transfers.all().some((j) => !transfers.finished(j) && [...(j.info.sources || []), j.info.dest].some(inUse))) {
      return toast(t("files.sidebar.transfers_running_on_s_wait", { s: shareName }), { kind: "error" });
    }
    const title = share.device_name || shareName;
    const ok = await confirmBox({
      title: t("files.sidebar.eject_d", { d: title }),
      message: t("files.sidebar.drive_shared_folders_not_available"),
      items: names.map((n) => `<i class="gi">${shareGlyph(n)}</i>${esc(n)}`),
      ok: t("files.common.eject"),
      icon: "eject",
    });
    if (!ok) return;
    try {
      await api.eject(shareName);
    } catch (e) {
      return toast(t("files.sidebar.cannot_eject_d_e_may", { d: title, e: e.message }), { kind: "error", timeout: 9000 });
    }
    toast(t("files.sidebar.d_ejected_can_unplugged", { d: title }), { kind: "ok" });
    for (const p of this.allPanes()) if (inUse(p.path)) p.go("/");
    await this.loadShares();
  },

  toggleFavorite(path = this.pane.path) {
    if (path === "/") return;
    let favs = [...(prefs.favorites || [])];
    if (favs.some((f) => f.path === path)) {
      favs = favs.filter((f) => f.path !== path);
      toast(t("files.sidebar.removed_favorites"), { timeout: 1500 });
    } else {
      favs.push({ path, name: this.pathName(path) });
      toast(t("files.sidebar.added_favorites"), { kind: "ok", timeout: 1500 });
    }
    save({ favorites: favs });
  },
};
