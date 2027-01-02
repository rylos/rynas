// Small pieces of interface shared by everything: toasts, the context
// menu, modal dialogs and the folder picker.

import { esc, isDirLike } from "./format.js";
import { svg, FOLDER_GLYPH, shareGlyph, connGlyph } from "./icons.js";
import { t, keyText } from "./i18n.js";
import { api } from "./api.js";
import { host, mount, activeElement, realTarget, place, bounds } from "./host.js";
import { userKey } from "./prefs.js";

// lookups start at the app inside the shadow root (document.querySelector cannot see it)
export const $ = (sel, root = host.box) => root.querySelector(sel);
export const $$ = (sel, root = host.box) => [...root.querySelectorAll(sel)];

export function h(html) {
  const tpl = document.createElement("template");
  tpl.innerHTML = html.trim();
  return tpl.content.firstElementChild;
}

// ---- toasts ----
// the toasts on screen without a button, by kind and text: the same one again only
// stays longer, it never piles up (a refused paste pressed five times)
const shown = new Map();

export function toast(message, { kind = "info", action, onAction, timeout = 4200 } = {}) {
  const key = `${kind}\n${message}`;
  const same = !action && shown.get(key);
  if (same) {
    clearTimeout(same.timer);
    same.timer = setTimeout(same.close, timeout);
    return same.close;
  }
  const icon = kind === "error" ? "alert" : kind === "ok" ? "check" : "info";
  const el = h(`<div class="toast ${kind}">${svg(icon)}<span class="msg">${esc(message)}</span>${action ? `<button>${esc(action)}</button>` : ""}</div>`);
  $("#toasts").append(el);
  const close = () => {
    el.remove();
    if (shown.get(key)?.close === close) shown.delete(key);
  };
  if (action) el.querySelector("button").onclick = () => {
    close();
    onAction?.();
  };
  const timer = setTimeout(close, timeout);
  if (!action) shown.set(key, { close, timer });
  return close;
}

export function errorToast(e) {
  toast(e?.message || String(e), { kind: "error", timeout: 6500 });
}

// ---- context menu ----
let menuClose = null;

/** items: {label, icon, key, action, danger, disabled} | "-" | {title} */
export function openMenu(x, y, items) {
  closeMenu();
  const menu = $("#menu");
  // the focus stays where it was: an entry that took it would be hidden with it, and the keys
  // (Ctrl+Z, Ctrl+V) would reach nobody after the action or the dialog it opens
  menu.onmousedown = (e) => e.target !== menu && e.preventDefault();
  menu.innerHTML = "";
  const buttons = [];
  for (const item of items) {
    if (!item) continue;
    if (item === "-") {
      // no divider at the top, twice in a row or right under a title: empty groups leave none
      const last = menu.lastElementChild;
      if (last && last.tagName !== "HR" && !last.classList.contains("mlabel")) menu.append(document.createElement("hr"));
      continue;
    }
    if (item.title) {
      menu.append(h(`<div class="mlabel">${esc(item.title)}</div>`));
      continue;
    }
    const b = h(
      `<button class="${item.danger ? "danger" : ""}" ${item.disabled ? "disabled" : ""}>${item.icon ? svg(item.icon) : '<span style="width:16px"></span>'}<span>${esc(item.label)}</span>${item.key ? `<span class="k">${esc(keyText(item.key))}</span>` : ""}</button>`,
    );
    b.onclick = () => {
      closeMenu();
      item.action?.();
    };
    menu.append(b);
    buttons.push(b);
  }
  if (menu.lastElementChild?.tagName === "HR") menu.lastElementChild.remove();
  menu.hidden = false;
  // at the pointer, down and to the right; pushed back only where it would leave the app
  const r = menu.getBoundingClientRect();
  const b = bounds();
  place(menu, Math.max(b.left + 4, Math.min(x, b.right - r.width - 6)), Math.max(b.top + 4, Math.min(y, b.bottom - r.height - 6)));
  let hot = -1;
  const onKey = (e) => {
    if (e.key === "Escape") return closeMenu(), e.preventDefault();
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      hot = (hot + (e.key === "ArrowDown" ? 1 : -1) + buttons.length) % buttons.length;
      buttons.forEach((b, i) => b.classList.toggle("hot", i === hot));
    }
    if (e.key === "Enter" && hot >= 0) {
      e.preventDefault();
      buttons[hot].click();
    }
    e.stopPropagation();
  };
  const onDown = (e) => {
    if (!menu.contains(realTarget(e))) closeMenu();
  };
  // closed before the listeners went on (two menus asked for in a row): they never go on,
  // or they would stay for good and take every key of the page
  let closed = false;
  setTimeout(() => {
    if (closed) return;
    document.addEventListener("mousedown", onDown, true);
    document.addEventListener("keydown", onKey, true);
  });
  menuClose = () => {
    closed = true;
    document.removeEventListener("mousedown", onDown, true);
    document.removeEventListener("keydown", onKey, true);
    menu.hidden = true;
  };
}

export function closeMenu() {
  menuClose?.();
  menuClose = null;
}

// ---- dialogs ----
export function dialog(html, { wide = false, cls = "" } = {}) {
  const dlg = h(`<dialog class="dlg ${wide ? "wide" : ""} ${cls}" tabindex="-1">${html}</dialog>`);
  mount(dlg);
  dlg.addEventListener("close", () => setTimeout(() => dlg.remove(), 50));
  dlg.addEventListener("keydown", (e) => e.stopPropagation());
  dlg.showModal();
  // no button should look pressed on opening; callers focus their fields
  dlg.focus();
  return dlg;
}

export function confirmBox({ title, message, items = [], ok = t("files.ui.ok"), danger = false, icon = "alert", extra = "" }) {
  return new Promise((resolve) => {
    const list = items.length
      ? `<div class="item-list">${items.slice(0, 50).map((i) => `<div>${i}</div>`).join("")}${items.length > 50 ? `<div>… ${t("files.common.n_more", { n: items.length - 50 })}</div>` : ""}</div>`
      : "";
    const dlg = dialog(`
      <div class="dlg-head"><div class="dlg-icon ${danger ? "danger" : ""}">${svg(icon)}</div><h2>${esc(title)}</h2></div>
      <div class="dlg-body"><p>${message}</p>${list}${extra}</div>
      <div class="dlg-foot"><button class="btn" value="no">${t("files.common.cancel")}</button><button class="btn ${danger ? "danger" : "primary"}" value="ok">${esc(ok)}</button></div>`);
    let result = false;
    dlg.querySelectorAll(".dlg-foot button").forEach((b) => (b.onclick = () => {
      result = b.value === "ok";
      dlg.close();
    }));
    dlg.addEventListener("close", () => resolve(result ? dlg : null));
    dlg.querySelector(".dlg-foot .btn:last-child").focus();
  });
}

export function promptBox({ title, label, value = "", ok = t("files.ui.ok"), select, icon = "rename", validate, note = "" }) {
  return new Promise((resolve) => {
    const dlg = dialog(`
      <form method="dialog">
        <div class="dlg-head"><div class="dlg-icon">${svg(icon)}</div><h2>${esc(title)}</h2></div>
        <div class="dlg-body">${note ? `<p class="hint">${esc(note)}</p>` : ""}<label class="field"><span>${esc(label)}</span><input type="text" value="${esc(value)}" spellcheck="false" autocomplete="off"></label><div class="hint err"></div></div>
        <div class="dlg-foot"><button type="button" class="btn cancel">${t("files.common.cancel")}</button><button class="btn primary">${esc(ok)}</button></div>
      </form>`);
    const input = dlg.querySelector("input");
    const err = dlg.querySelector(".err");
    let result = null;
    input.focus();
    if (select) input.setSelectionRange(...select(value));
    else input.select();
    dlg.querySelector(".cancel").onclick = () => dlg.close();
    dlg.querySelector("form").onsubmit = (e) => {
      const v = input.value;
      const problem = validate?.(v);
      if (problem) {
        e.preventDefault();
        err.textContent = problem;
        err.style.color = "var(--crit)";
        return;
      }
      result = v;
    };
    dlg.addEventListener("close", () => resolve(result));
  });
}

/** Most folders the picker lists under Recent. */
const RECENT_MAX = 5;
const RECENT_KEY = "rynas.files.picker.recent";
const LAST_KEY = "rynas.files.picker.last";

function stored(name, fallback) {
  try {
    const key = userKey(name);
    return (key && JSON.parse(localStorage.getItem(key) || "null")) ?? fallback;
  } catch {
    return fallback;
  }
}

function store(name, value) {
  try {
    const key = userKey(name);
    if (key) localStorage.setItem(key, JSON.stringify(value));
  } catch {}
}

/** The longest start every name shares (case folded, the first name's own letters). */
function commonStart(names) {
  let n = names[0].length;
  for (const x of names.slice(1)) {
    let i = 0;
    while (i < n && i < x.length && x[i].toLowerCase() === names[0][i].toLowerCase()) i++;
    n = i;
  }
  return names[0].slice(0, n);
}

/**
 * Lets the user choose a folder on the NAS: resolves its path or null. A
 * click picks a folder of the list, a double click opens it; OK takes the
 * one picked, else the folder shown. A path can be typed (Tab completes a
 * folder's name, Enter opens it); the folders chosen last are under Recent.
 * `purpose`: the folder chosen last for it is where the picker opens next
 * (`start` when there is none, or it is gone). `label`: a path as people read
 * it (the app's displayPath: a phone or a server by its name, never "/:<id>").
 */
export function pickFolder({ title, start, ok, label = (p) => p, purpose = null }) {
  return new Promise((resolve) => {
    const dlg = dialog(`
      <div class="dlg-head"><div class="dlg-icon">${svg("move")}</div><h2>${esc(title)}</h2></div>
      <div class="dlg-body">
        <div class="picker-recent" hidden></div>
        <div class="picker"><div class="picker-path">${svg("drive")}<input class="picker-input" spellcheck="false" autocomplete="off" aria-label="${esc(t("files.ui.folder_path"))}" placeholder="${esc(t("files.ui.type_path_tab"))}"></div><div class="picker-list"></div></div>
      </div>
      <div class="dlg-foot"><div class="left"><button class="btn small mk">${svg("folderPlus")} ${t("files.common.new_folder")}</button></div><button class="btn cancel">${t("files.common.cancel")}</button><button class="btn primary ok">${esc(ok)}</button></div>`, { cls: "picker-dlg" });
    const fallback = start && start !== "/" ? start : "/";
    const last = purpose ? stored(LAST_KEY, {})[purpose] : null;
    let current = last || fallback;
    let picked = null;
    let result = null;
    let seq = 0;
    const input = dlg.querySelector(".picker-input");
    const list = dlg.querySelector(".picker-list");
    const okBtn = dlg.querySelector(".ok");
    // a phone or a server is shown by its name, which cannot be typed back: only the
    // folders of the NAS are paths to edit
    const typed = (p) => !p.startsWith("/:");
    const shown = (p) => (p === "/" ? "" : typed(p) ? p : label(p));
    const showPath = () => {
      const p = picked || current;
      okBtn.disabled = p === "/";
      input.value = shown(p);
      input.readOnly = !typed(p);
      input.title = p === "/" ? t("files.common.shared_folders") : label(p);
    };
    const recent = dlg.querySelector(".picker-recent");
    const recents = stored(RECENT_KEY, []).filter((p) => typeof p === "string" && p !== "/");
    if (recents.length) {
      recent.hidden = false;
      recent.innerHTML = `<span class="picker-recent-title">${t("files.ui.recent")}</span>`;
      for (const p of recents) {
        const b = h(`<button class="chip-btn" title="${esc(label(p))}"><i class="gi ez-dir">${FOLDER_GLYPH}</i><span>${esc((typed(p) ? p : label(p)).split("/").pop())}</span></button>`);
        b.onclick = () => go(p);
        recent.append(b);
      }
    }
    async function go(path, { first = false } = {}) {
      const mine = ++seq;
      const before = current;
      current = path;
      picked = null;
      dlg.querySelector(".mk").disabled = path === "/";
      showPath();
      list.innerHTML = `<div class="hint" style="padding:8px">${t("files.common.loading")}</div>`;
      try {
        let rows = [];
        if (path === "/") {
          const { shares } = await api.shares();
          if (mine !== seq) return;
          rows = shares.filter((s) => s.writable).map((s) => ({ name: s.name, path: "/" + s.name, glyph: shareGlyph(s.name) }));
          // the remote connections after the shared folders; like a share that takes nothing, a
          // phone that allows no changes is no place to put anything
          const { conns } = await api.conns().catch(() => ({ conns: [] }));
          if (mine !== seq) return;
          rows.push(...conns.filter((c) => !(c.kind === "mtp" && c.auth === "read-only")).map((c) => ({ name: c.name, path: "/:" + c.id, glyph: connGlyph(c) })));
        } else {
          const { entries } = await api.list(path);
          if (mine !== seq) return;
          rows = entries
            .filter(isDirLike)
            .sort((a, b) => a.name.localeCompare(b.name, undefined, { numeric: true }))
            .map((e) => ({ name: e.name, path: path + "/" + e.name, glyph: FOLDER_GLYPH }));
          rows.unshift({ name: "..", path: path.split("/").slice(0, -1).join("/") || "/", glyph: "", up: true });
        }
        list.innerHTML = "";
        for (const r of rows) {
          const b = h(`<button><i class="gi ez-dir">${r.glyph}</i><span>${esc(r.name)}</span></button>`);
          b.ondblclick = () => go(r.path);
          b.onclick = () => {
            // ".." is a way up, not a folder to pick
            if (r.up) return go(r.path);
            const again = picked === r.path;
            list.querySelectorAll("button.sel").forEach((x) => x.classList.remove("sel"));
            picked = again ? null : r.path;
            b.classList.toggle("sel", !again);
            showPath();
          };
          list.append(b);
        }
        if (!rows.length) list.innerHTML = `<div class="hint" style="padding:8px">${t("files.ui.no_subfolders")}</div>`;
        return true;
      } catch (e) {
        if (mine !== seq) return false;
        // the folder chosen last is gone (or out of reach now): where the picker would open
        if (first && path !== fallback) return go(fallback);
        // a typed path that is not a folder there: said, and back to the folder shown
        if (!first && before !== path) {
          errorToast(e);
          go(before);
          return false;
        }
        list.innerHTML = `<div class="hint" style="padding:8px;color:var(--crit)">${esc(e.message)}</div>`;
        return false;
      }
    }
    /** The path typed in the box, when it is not the folder shown (null otherwise). */
    const typedPath = () => {
      if (input.readOnly) return null;
      const v = input.value.trim().replace(/\/+$/, "");
      const p = v.startsWith("/") ? v : v ? "/" + v : "/";
      return p === (picked || current) ? null : p;
    };
    /** "/Share/sub/pa" → the names in "/Share/sub" that start with "pa" (folders only). */
    async function complete() {
      const v = input.value.trim();
      const cut = v.lastIndexOf("/");
      if (input.readOnly || cut < 0) return;
      const parent = v.slice(0, cut) || "/";
      const part = v.slice(cut + 1).toLowerCase();
      let names;
      if (parent === "/") names = (await api.shares()).shares.map((s) => s.name);
      else names = (await api.list(parent)).entries.filter(isDirLike).map((e) => e.name);
      names = names.filter((n) => n.toLowerCase().startsWith(part)).sort((a, b) => a.localeCompare(b, undefined, { numeric: true }));
      if (!names.length || input.value.trim() !== v) return;
      const base = parent === "/" ? "" : parent;
      if (names.length === 1) {
        input.value = `${base}/${names[0]}/`;
        go(`${base}/${names[0]}`).then(() => (input.value = `${base}/${names[0]}/`));
      } else input.value = `${base}/${commonStart(names)}`;
    }
    input.addEventListener("keydown", (e) => {
      if (e.key === "Tab" && !e.shiftKey && input.value.trim()) {
        e.preventDefault();
        complete().catch(() => {});
      } else if (e.key === "Enter") {
        e.preventDefault();
        e.stopPropagation();
        const p = typedPath();
        if (p) go(p);
      } else if (e.key === "Escape" && input.value !== shown(picked || current)) {
        // first Escape puts back the folder shown, the next one closes
        e.preventDefault();
        e.stopPropagation();
        showPath();
      }
    });
    dlg.querySelector(".mk").onclick = async () => {
      const name = await promptBox({ title: t("files.common.new_folder"), label: t("files.common.name"), value: t("files.common.new_folder"), icon: "folderPlus" });
      if (!name) return;
      try {
        await api.mkdir(current, name);
        go(current + "/" + name);
      } catch (e) {
        errorToast(e);
      }
    };
    dlg.querySelector(".cancel").onclick = () => dlg.close();
    okBtn.onclick = async () => {
      // a path typed and not opened yet: opened first, taken only if it is a folder there
      const p = typedPath();
      if (p && !(await go(p))) return;
      if (p === "/" || (picked || current) === "/") return;
      result = picked || current;
      if (purpose) store(LAST_KEY, { ...stored(LAST_KEY, {}), [purpose]: result });
      store(RECENT_KEY, [result, ...recents.filter((p) => p !== result)].slice(0, RECENT_MAX));
      dlg.close();
    };
    dlg.addEventListener("close", () => resolve(result));
    go(current, { first: true });
  });
}

export async function copyText(text) {
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    // plain http: a field selected and copied. With a modal dialog open only what is inside it
    // takes the focus: the field goes there, or nothing is copied
    const back = activeElement();
    const ta = h(`<textarea style="position:fixed;opacity:0"></textarea>`);
    ta.value = text;
    ($$("dialog[open]").pop() || host.box).append(ta);
    ta.select();
    document.execCommand("copy");
    ta.remove();
    back?.focus({ preventScroll: true });
  }
  toast(t("files.ui.copied_clipboard"), { kind: "ok", timeout: 1800 });
}
