// The tabs of the window, and the one or two panes each holds: restoring,
// opening, closing, reordering and switching them. Methods of App (main.js).

import { prefs, save } from "./prefs.js";
import { t, count } from "./i18n.js";
import { esc, int, parentOf, baseName } from "./format.js";
import { api } from "./api.js";
import { svg, glyph, shareGlyph, folderGlyphHTML, connGlyph } from "./icons.js";
import { isRemote } from "./conns.js";
import { $, h, openMenu, promptBox, confirmBox, toast } from "./ui.js";
import { mount } from "./host.js";
import { Pane } from "./pane.js";

export class Tab {
  constructor(app, state) {
    this.id = Math.random().toString(36).slice(2);
    this.panes = (state.panes || [{ path: state.path || "/" }]).map((p) => new Pane(app, p));
    this.split = this.panes.length > 1;
    this.active = Math.min(state.active || 0, this.panes.length - 1);
    this.loaded = false; // the panes of a tab restored in the background load when first shown
    // a pinned tab stays first in the bar, small, and is not closed by Ctrl+W
    this.pinned = !!state.pinned;
  }

  /** Loads the panes' folders, the first time only. */
  ensureLoaded() {
    if (this.loaded) return;
    this.loaded = true;
    this.ready = Promise.all(this.panes.map((p) => p.load()));
  }
  get pane() {
    return this.panes[this.active];
  }
  get state() {
    return { panes: this.panes.map((p) => p.state), active: this.active, ...(this.pinned && { pinned: true }) };
  }
}

export const tabMethods = {
  /**
   * The tabs of last time (or the start folder), the current one shown; `show` false: a
   * folder the shell asked for opens next (main.js), so the current tab is only marked, its
   * folder read when it is shown (no listing, no disk woken, no server reached for nothing).
   */
  restoreTabs(show = true) {
    const saved = prefs.tabs;
    let list = saved?.list?.length ? saved.list : [{ panes: [{ path: "/" }] }];
    // the pinned tabs come back whatever the start folder
    const pinned = list.filter((s) => s.pinned);
    if (prefs.startIn === "shares") list = [...pinned, { panes: [{ path: "/" }] }];
    else if (prefs.startIn === "folder") list = [...pinned, { panes: [{ path: prefs.startFolder || "/" }] }];
    for (const s of list) this.tabs.push(new Tab(this, s));
    this.tabs.sort((a, b) => b.pinned - a.pinned);
    const cur = this.tabs[prefs.startIn === "last" ? Math.min(saved?.current || 0, this.tabs.length - 1) : this.tabs.length - 1];
    // the other tabs load their folders when first shown
    if (show) this.switchTab(cur);
    else this.current = cur;
    // ?space=/path opens its analysis; a folder asked by the shell (/files/<path>)
    // comes through openFromShell once the tabs exist (main.js)
    const space = new URLSearchParams(location.search).get("space");
    if (space) this.analyseSpace(space);
  },

  /** A new tab at path, with select (a name in it, or a full path) picked. */
  openAt(path, select) {
    const tab = this.newTab(path);
    if (select) this.selectWhenReady(tab, select);
  },

  selectWhenReady(tab, select) {
    tab.ensureLoaded();
    const pane = tab.pane;
    const full = select.startsWith("/") ? select : pane.path.replace(/\/$/, "") + "/" + select;
    tab.ready?.then(() => pane.selectPath(full));
  },

  saveTabs() {
    clearTimeout(this.tabTimer);
    this.tabTimer = setTimeout(() => {
      save({ tabs: { list: this.tabs.map((t) => t.state), current: this.tabs.indexOf(this.current) } });
    }, 400);
  },

  /** Where Ctrl+T and the + of the tab bar open (Settings → Behaviour). */
  newTabPath() {
    if (prefs.newTabIn === "shares") return "/";
    if (prefs.newTabIn === "folder") return prefs.startFolder || "/";
    return this.pane?.path || "/";
  },

  newTab(path = "/", activate = true) {
    const tab = new Tab(this, { panes: [{ path, view: this.pane?.view }] });
    // after the current tab, never among the pinned ones
    const at = Math.max(this.current ? this.tabs.indexOf(this.current) + 1 : this.tabs.length, this.tabs.filter((x) => x.pinned).length);
    this.tabs.splice(at, 0, tab);
    tab.ensureLoaded();
    if (activate) this.switchTab(tab);
    else this.renderTabs();
    this.saveTabs();
    return tab;
  },

  closeTab(tab = this.current, force = false) {
    if (tab.pinned && !force) return toast(t("files.tabs.pinned_cannot_close"));
    if (this.tabs.length === 1) {
      // the last tab goes back to the start instead of closing
      tab.panes.forEach((p) => p.go("/"));
      return;
    }
    const i = this.tabs.indexOf(tab);
    this.closed.push(tab.state);
    this.tabs.splice(i, 1);
    if (tab === this.current) this.switchTab(this.tabs[Math.min(i, this.tabs.length - 1)]);
    else this.renderTabs();
    this.saveTabs();
  },

  reopenTab() {
    const s = this.closed.pop();
    if (!s) return;
    const tab = new Tab(this, s);
    this.tabs.push(tab);
    this.switchTab(tab);
  },

  switchTab(tab) {
    if (!tab) return;
    this.current = tab;
    // the order of use, for Alt+` (the newest first)
    this.used = [tab, ...(this.used || []).filter((x) => x !== tab && this.tabs.includes(x))];
    tab.ensureLoaded();
    const ws = $("#workspace");
    ws.innerHTML = "";
    ws.classList.toggle("split", tab.split);
    tab.panes.forEach((p, i) => {
      p.el.classList.toggle("active", i === tab.active);
      ws.append(p.el);
      p.render();
    });
    this.renderTabs();
    this.renderSidebar();
    this.pane.focus();
    this.saveTabs();
  },

  cycleTab(d) {
    const i = this.tabs.indexOf(this.current);
    this.switchTab(this.tabs[(i + d + this.tabs.length) % this.tabs.length]);
  },

  /**
   * Alt+` (the key left of 1; Ctrl+Tab where the browser lets it through): the tabs in the
   * order they were last used, listed while the key held (Alt, Ctrl) is down; letting it go
   * opens the one picked, Shift goes backwards, Escape keeps the tab shown. Alt+PageDown and
   * Alt+PageUp follow the bar instead.
   */
  usedTab(d, hold = "Alt") {
    const list = [...(this.used || []).filter((x) => this.tabs.includes(x)), ...this.tabs.filter((x) => !this.used?.includes(x))];
    if (list.length < 2) return;
    if (!this.picking) {
      const el = mount(h(`<div class="tab-switch" role="listbox" aria-label="${t("files.tabs.recent_tabs")}"></div>`));
      const done = (ok) => {
        removeEventListener("keyup", up, true);
        removeEventListener("keydown", key, true);
        removeEventListener("blur", cancel);
        const pick = this.picking;
        this.picking = null;
        el.remove();
        if (ok) this.switchTab(pick.list[pick.i]);
      };
      // letting the key held go opens the tab picked
      const up = (e) => {
        if (e.key !== hold) return;
        e.preventDefault();
        done(true);
      };
      const key = (e) => {
        if (e.key !== "Escape") return;
        e.preventDefault();
        e.stopPropagation();
        done(false);
      };
      const cancel = () => done(false);
      addEventListener("keyup", up, true);
      addEventListener("keydown", key, true);
      addEventListener("blur", cancel);
      this.picking = { list, i: 0, el, done };
    }
    const pick = this.picking;
    pick.i = (pick.i + d + pick.list.length) % pick.list.length;
    pick.el.innerHTML = pick.list
      .map((tab, i) => `<div class="ts-item${i === pick.i ? " on" : ""}" role="option" aria-selected="${i === pick.i}" data-i="${i}"><span class="tab-icon">${this.tabIcon(tab.pane.path)}</span><span class="ts-name">${tab.pinned ? svg("pin") : ""}${esc(this.tabName(tab))}</span><small>${esc(this.displayPath(tab.pane.path))}</small></div>`)
      .join("");
    pick.el.querySelector(".ts-item.on")?.scrollIntoView({ block: "nearest" });
    pick.el.querySelectorAll(".ts-item").forEach((x) => (x.onmousedown = (e) => {
      e.preventDefault();
      pick.i = +x.dataset.i;
      pick.done(true);
    }));
  },

  tabIcon(path) {
    const name = this.pathName(path) || t("files.common.shared_folders");
    return path === "/" ? shareGlyph("homes") : isRemote(path) ? connGlyph(this.connOf(path)) : folderGlyphHTML(path, name, glyph({ kind: "d", name }));
  },

  tabName(tab) {
    const name = this.pathName(tab.pane.path) || t("files.common.shared_folders");
    return tab.split ? `${name} ${tab.lock ? "⇄" : "|"} ${this.pathName(tab.panes[1 - tab.active].path) || t("files.common.nas")}` : name;
  },

  pinTab(tab) {
    tab.pinned = !tab.pinned;
    // the pinned ones first, in the order they were pinned
    const pinned = this.tabs.filter((x) => x.pinned && x !== tab);
    const rest = this.tabs.filter((x) => !x.pinned && x !== tab);
    this.tabs = [...pinned, tab, ...rest];
    this.renderTabs();
    this.saveTabs();
  },

  /** The menu of a tab (right click), or of the bar's empty part (no tab): pin, close, the layouts. */
  tabMenu(tab, x, y) {
    const others = this.tabs.filter((o) => o !== tab && !o.pinned);
    openMenu(x, y, [
      tab && { label: tab.pinned ? t("files.tabs.unpin_tab") : t("files.tabs.pin_tab"), icon: "pin", action: () => this.pinTab(tab) },
      tab && { label: t("files.common.close_tab"), icon: "close", key: tab.pinned ? "" : "Ctrl+W", action: () => this.closeTab(tab, true) },
      tab && others.length && { label: t("files.tabs.close_other_tabs"), action: () => others.forEach((o) => this.closeTab(o)) },
      tab?.split && { label: (tab.lock ? "✓ " : "") + t("files.tabs.lock_navigation"), icon: "lock", key: "Ctrl+Shift+L", action: () => this.toggleLock(tab) },
      "-",
      ...this.layoutItems(),
    ]);
  },

  /** Layouts: the open tabs (both panes of each) saved under a name, to open again all together. */
  layoutItems() {
    const layouts = prefs.layouts || [];
    return [
      { title: t("files.tabs.layouts") },
      { label: t("files.tabs.save_layout"), icon: "save", action: () => this.saveLayout() },
      ...layouts.map((l) => ({ label: l.name, icon: "layers", key: int(l.tabs.length), action: () => this.openLayout(l) })),
      layouts.length && { label: t("files.tabs.delete_layout"), icon: "trash", action: () => this.deleteLayoutMenu() },
    ];
  },

  async saveLayout() {
    const layouts = prefs.layouts || [];
    // the pinned tabs stay open anyway: not part of a layout
    const tabs = this.tabs.filter((x) => !x.pinned);
    if (!tabs.length) return toast(t("files.tabs.only_pinned_tabs"));
    const name = await promptBox({
      title: t("files.tabs.save_layout_title"),
      label: t("files.tabs.layout_name"),
      value: "",
      icon: "layers",
      note: count(tabs.length, "files.tabs.count.layout_note", int),
      validate: (v) => (v.trim() ? "" : t("files.tabs.write_a_name")),
    });
    if (!name?.trim()) return;
    const entry = { name: name.trim(), tabs: tabs.map((x) => x.state), current: Math.max(0, tabs.indexOf(this.current)) };
    save({ layouts: [...layouts.filter((l) => l.name !== entry.name), entry].sort((a, b) => a.name.localeCompare(b.name)) });
    toast(t("files.tabs.layout_saved", { s: entry.name }), { kind: "ok" });
  },

  /** Opens a layout in place of the tabs not pinned. */
  openLayout(l) {
    const keep = this.tabs.filter((x) => x.pinned);
    for (const x of this.tabs) if (!x.pinned) this.closed.push(x.state);
    const tabs = l.tabs.map((s) => new Tab(this, { ...s, pinned: false }));
    this.tabs = [...keep, ...tabs];
    this.used = [];
    this.switchTab(tabs[Math.min(l.current || 0, tabs.length - 1)] || this.tabs[0]);
  },

  deleteLayoutMenu() {
    const r = $("#tabs").getBoundingClientRect();
    openMenu(r.left + 20, r.bottom, [
      { title: t("files.tabs.delete_layout_title") },
      ...(prefs.layouts || []).map((l) => ({
        label: l.name,
        icon: "trash",
        action: async () => {
          if (await confirmBox({ title: t("files.tabs.delete_layout_ask"), message: esc(l.name), ok: t("files.common.delete"), danger: true, icon: "trash" }))
            save({ layouts: (prefs.layouts || []).filter((x) => x.name !== l.name) });
        },
      })),
    ]);
  },

  renderTabs() {
    const el = $("#tabs");
    el.innerHTML = "";
    // the bar's empty part: the layouts
    $("#tabbar").oncontextmenu = (e) => {
      if (e.target.closest(".tab, button")) return;
      e.preventDefault();
      this.tabMenu(null, e.clientX, e.clientY);
    };
    for (const tab of this.tabs) {
      const p = tab.pane;
      const name = this.pathName(p.path) || t("files.common.shared_folders");
      // a folder on a server or a phone: its icon in place of the folder's, its name after the
      // folder's (at its root the title is that name already)
      const on = (path) => (isRemote(path) && path.split("/").filter(Boolean).length > 1 ? `<span class="tab-conn"> · ${esc(this.connName(path))}</span>` : "");
      const other = tab.split ? tab.panes[1 - tab.active].path : null;
      // two panes locked together: ⇄ between their names
      const label = `<span class="tab-name">${esc(name)}</span>${on(p.path)}` + (other === null ? "" : `<span class="tab-name"> ${tab.lock ? "⇄" : "|"} ${esc(this.pathName(other) || t("files.common.nas"))}</span>${on(other)}`);
      const icon = this.tabIcon(p.path);
      const tip = esc(isRemote(p.path) ? this.displayPath(p.path) : p.path) + (tab.pinned ? ` · ${esc(t("files.tabs.pinned"))}` : "");
      const b = h(`<div class="tab ${tab === this.current ? "active" : ""}${tab.pinned ? " pinned" : ""}" role="tab" title="${tip}" draggable="true">
        <span class="tab-icon">${icon}</span>
        <span class="tab-label">${label}</span>
        <button class="tab-close" title="${t("files.common.close_tab")} (Ctrl+W)">${svg("close")}</button></div>`);
      b.onclick = (e) => {
        if (!e.target.closest(".tab-close")) this.switchTab(tab);
      };
      b.onauxclick = (e) => e.button === 1 && this.closeTab(tab);
      b.oncontextmenu = (e) => {
        e.preventDefault();
        e.stopPropagation();
        this.tabMenu(tab, e.clientX, e.clientY);
      };
      b.querySelector(".tab-close").onclick = () => this.closeTab(tab);
      // reorder by dragging the tab itself
      b.addEventListener("dragstart", (e) => {
        if (e.target !== b) return;
        e.dataTransfer.setData("application/x-rynas-files-tab", tab.id);
        e.dataTransfer.effectAllowed = "move";
      });
      b.addEventListener("dragover", (e) => {
        if (e.dataTransfer.types.includes("application/x-rynas-files-tab")) {
          e.preventDefault();
          b.classList.add("drop");
        }
      });
      b.addEventListener("dragleave", () => b.classList.remove("drop"));
      b.addEventListener("drop", (e) => {
        const id = e.dataTransfer.getData("application/x-rynas-files-tab");
        if (!id) return;
        e.preventDefault();
        e.stopPropagation();
        b.classList.remove("drop");
        const from = this.tabs.findIndex((x) => x.id === id);
        const to = this.tabs.indexOf(tab);
        if (from < 0 || from === to) return;
        const [moved] = this.tabs.splice(from, 1);
        this.tabs.splice(to, 0, moved);
        // a pinned tab stays among the pinned ones, the others after them
        if (moved.pinned !== tab.pinned) this.tabs.sort((a, b) => b.pinned - a.pinned);
        this.renderTabs();
        this.saveTabs();
      });
      // files dragged over a tab: wait a moment, then switch to it
      this.makeDropTarget(b, () => (tab.pane.path === "/" ? null : tab.pane.path));
      b.addEventListener("dragenter", (e) => {
        if (e.dataTransfer.types.includes("application/x-rynas-files-tab")) return;
        clearTimeout(this.tabHover);
        this.tabHover = setTimeout(() => tab !== this.current && this.switchTab(tab), 650);
      });
      b.addEventListener("dragleave", () => clearTimeout(this.tabHover));
      el.append(b);
    }
  },

  isSplit() {
    return !!this.current?.split;
  },

  activate(pane) {
    const tab = this.current;
    const i = tab.panes.indexOf(pane);
    if (i < 0 || i === tab.active) return;
    tab.active = i;
    tab.panes.forEach((p, k) => p.el.classList.toggle("active", k === i));
    this.renderTabs();
    this.renderSidebar();
  },

  other() {
    const tab = this.current;
    return tab.split ? tab.panes[1 - tab.active] : null;
  },

  /**
   * Navigation lock (Ctrl+Shift+L, with two panes): the other pane follows. A move inside a
   * shared folder (down, up, to a sibling) is made by the other pane from its own folder; a
   * jump to another shared folder takes it to the folder paired with that one, if a lock was
   * ever started there. A folder the other side does not have: it stays, and a hint says so.
   */
  toggleLock(tab = this.current) {
    if (!tab.split) return toast(t("files.tabs.lock_needs_two_panes"));
    tab.lock = !tab.lock;
    if (tab.lock) {
      // the two folders as a pair, both ways
      const [a, b] = tab.panes.map((p) => p.path);
      save({ folderPairs: { ...prefs.folderPairs, [a]: b, [b]: a } });
    }
    toast(tab.lock ? t("files.tabs.navigation_locked") : t("files.tabs.navigation_unlocked"));
    this.renderTabs();
    tab.panes.forEach((p) => p.renderStatus());
  },

  followLock(pane, from, to) {
    const tab = this.current;
    if (!tab?.lock || !tab.split || this.following || from === to || !tab.panes.includes(pane)) return;
    const other = tab.panes.find((p) => p !== pane);
    const parts = (p) => p.split("/").filter(Boolean);
    const [f, g, o] = [parts(from), parts(to), parts(other.path)];
    let common = 0;
    while (common < f.length && common < g.length && f[common] === g[common]) common++;
    let dest = null;
    if (common > 0 || f.length === 0) {
      // the same move from the other pane's folder: up as many levels, then down the same names
      const up = f.length - common;
      if (up > o.length) return toast(t("files.tabs.lock_no_folder", { p: to }));
      dest = "/" + [...o.slice(0, o.length - up), ...g.slice(common)].join("/");
    } else dest = prefs.folderPairs?.[to] || null;
    if (!dest || dest === other.path) return;
    this.following = true;
    // a folder the other side does not have: it stays where it is, and a hint says so
    const there = parentOf(dest) === "/" || dest === "/" ? Promise.resolve(true) : api.exists(parentOf(dest), [baseName(dest)]).then((r) => (r.taken || []).some((x) => x.dir), () => false);
    there
      .then((ok) => {
        if (!tab.lock) return;
        if (ok) return other.go(dest);
        toast(t("files.tabs.lock_no_folder", { p: this.displayPath(dest) }));
      })
      .finally(() => (this.following = false));
    // other.go() calls followLock at once for its own move: `following` keeps it from coming back
  },

  toggleSplit() {
    const tab = this.current;
    if (tab.split) {
      tab.lock = false;
      tab.panes.splice(1 - tab.active, 1);
      tab.active = 0;
      tab.split = false;
    } else {
      const p = new Pane(this, { path: this.pane.path, view: this.pane.view, sort: { ...this.pane.sort } });
      tab.panes.push(p);
      tab.split = true;
      p.load();
    }
    this.switchTab(tab);
  },
};
