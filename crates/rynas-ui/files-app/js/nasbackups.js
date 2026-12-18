// "Backups": the versions of the NAS backup jobs, "/@versions/<job>/<version>/<source>/…"
// (docs/backup/plan.md "Browsing backups (File and SMB)"). rynasd decides who sees which job,
// version and item (never this code); everything there is read-only: its items are
// previewed, downloaded, compared with the item now, or brought back with "Restore to…".

import { call } from "./api.js";
import { t, count } from "./i18n.js";
import { esc, int, isDirLike } from "./format.js";
import { svg } from "./icons.js";
import { dialog, toast, errorToast, openMenu, pickFolder } from "./ui.js";
import { openVersions, compareBackup } from "./versions.js";

export const VERSIONS = "@versions";
export const VERSIONS_PATH = "/" + VERSIONS;
/** The newest version of a job, as the server names it. */
export const LATEST = "latest";

/** "/@versions" or a path below it. */
export const atVersions = (path) => path === VERSIONS_PATH || (path || "").startsWith(VERSIONS_PATH + "/");

const parts = (path) => (path || "").split("/").filter(Boolean);

// the `backups/info` answer: { jobs, admin }
let info = { jobs: 0, admin: false };

/** Asks whether the user is shown any job (the sidebar's entry); false when it fails. */
export async function loadNasBackups() {
  try {
    info = await call("backups/info");
  } catch {
    info = { jobs: 0, admin: false };
  }
  return info.jobs > 0;
}

export const nasBackupsShown = () => info.jobs > 0;

/** The label of a path of the place: the place itself, a job's newest version; else null. */
export function versionsPathLabel(path) {
  if (!atVersions(path)) return null;
  if (path === VERSIONS_PATH) return t("files.nasbackups.title");
  const p = parts(path);
  if (p.length === 3 && p[2] === LATEST) return t("files.nasbackups.latest");
  return null;
}

/** The label of an entry of the place: the newest version, a USB drive's job with the drive's name. */
export function versionsEntryLabel(e) {
  if (!e?.path || !atVersions(e.path)) return null;
  const fixed = versionsPathLabel(e.path);
  if (fixed) return fixed;
  if (e.label && parts(e.path).length === 2) return t("files.nasbackups.job_drive", { job: e.name, drive: e.label });
  return null;
}

/** A path as people read it: "Backups/<job>/Latest/…". */
export function versionsDisplay(path) {
  const p = parts(path);
  return [t("files.nasbackups.title"), ...p.slice(1).map((x, i) => (i === 1 && x === LATEST ? t("files.nasbackups.latest") : x))].join("/");
}

/** An item inside a version (below a source folder): it can be restored. */
export const insideVersion = (path) => {
  const p = parts(path);
  if (!atVersions(path)) return false;
  // /@versions/<job>/[<month>/]<version>/<source>/…
  const month = p.length > 2 && /^\d{4}-\d{2}$/.test(p[2]);
  return p.length >= (month ? 5 : 4);
};

export function versionsToast() {
  toast(t("files.nasbackups.read_only"));
}

/** Polls a restore's task until it ends. */
async function waitTask(id) {
  for (;;) {
    await new Promise((r) => setTimeout(r, 1000));
    const task = await call("versions/task", { params: { id } });
    if (task.status === "ok") return;
    if (task.status === "error" || task.status === "cancelled") throw new Error(task.error || t("files.versions.restore_failed"));
  }
}

/** What happens to an item already in the folder: skip, overwrite or keep both (null: cancelled). */
function askConflict(n, dest, app) {
  return new Promise((resolve) => {
    const dlg = dialog(
      `<div class="dlg-head"><div class="dlg-icon">${svg("clock")}</div><h2>${esc(t("files.nasbackups.restore_n", { n: count(n, "files.common.count.items", int) }))}</h2></div>
      <div class="dlg-body">
        <p class="hint nb-dest"></p>
        <p>${esc(t("files.nasbackups.when_exists"))}</p>
        <div class="seg nb-conflict" role="radiogroup">
          <button type="button" role="radio" data-c="keep_both">${esc(t("files.nasbackups.keep_both"))}</button>
          <button type="button" role="radio" data-c="skip">${esc(t("files.nasbackups.skip"))}</button>
          <button type="button" role="radio" data-c="overwrite">${esc(t("files.nasbackups.overwrite"))}</button>
        </div>
        <p class="hint nb-hint"></p>
      </div>
      <div class="dlg-foot"><button type="button" class="btn cancel">${esc(t("files.common.cancel"))}</button><button type="button" class="btn primary ok">${esc(t("files.nasbackups.restore"))}</button></div>`,
      { cls: "nb-restore-dlg" },
    );
    const q = (s) => dlg.querySelector(s);
    q(".nb-dest").textContent = t("files.nasbackups.into_x", { x: app.displayPath(dest) });
    const HINT = { keep_both: "files.nasbackups.keep_both_hint", skip: "files.nasbackups.skip_hint", overwrite: "files.nasbackups.overwrite_hint" };
    let choice = "keep_both";
    const set = (c) => {
      choice = c;
      dlg.querySelectorAll(".nb-conflict button").forEach((b) => {
        b.classList.toggle("on", b.dataset.c === c);
        b.setAttribute("aria-checked", String(b.dataset.c === c));
      });
      q(".nb-hint").textContent = t(HINT[c]);
    };
    dlg.querySelectorAll(".nb-conflict button").forEach((b) => (b.onclick = () => set(b.dataset.c)));
    set(choice);
    let result = null;
    q(".cancel").onclick = () => dlg.close();
    q(".ok").onclick = () => {
      result = choice;
      dlg.close();
    };
    dlg.addEventListener("close", () => resolve(result));
    q(".ok").focus();
  });
}

/** Restores `paths` (items of one folder of a version) into `dest`, a folder of a shared folder. */
export async function restoreTo(app, paths, dest) {
  if (!paths.length) return false;
  if (!dest || dest === "/" || atVersions(dest) || dest.startsWith("/@") || dest.startsWith("/:")) {
    toast(t("files.nasbackups.choose_shared_folder"), { kind: "error" });
    return false;
  }
  const conflict = await askConflict(paths.length, dest, app);
  if (!conflict) return false;
  try {
    const r = await call("backups/restore", { body: { paths, dest, conflict } });
    toast(t("files.versions.restoring"), { timeout: 2000 });
    await waitTask(r.task_id);
    toast(t("files.nasbackups.restored_into_x", { x: app.displayPath(dest) }), { kind: "success" });
    app.refreshFolders([dest]);
    return true;
  } catch (e) {
    errorToast(e);
    return false;
  }
}

/** "Restore to…": the folder picker, then the conflict choice. */
export async function pickAndRestore(app, pane, list) {
  const other = app.other();
  const dest = await pickFolder({
    title: t("files.nasbackups.restore_n", { n: count(list.length, "files.common.count.items", int) }),
    start: other && !atVersions(other.path) ? other.path : "/",
    ok: t("files.nasbackups.restore_here"),
    label: (p) => app.displayPath(p),
    purpose: "restore",
  });
  if (dest) return restoreTo(app, list.map((e) => e.path), dest);
  return false;
}

/** The item's path in the shared folders now (Versions, Compare), from the folder's listing. */
const liveOf = (pane, e) => (pane.nasMeta?.live ? pane.nasMeta.live + "/" + e.name : null);

/** The menu of items of the place: open, preview, download, restore, versions, compare. */
export function versionsMenu(app, pane, entry, x, y) {
  const list = pane.targets();
  const many = list.length > 1;
  const dir = isDirLike(entry);
  const inside = insideVersion(entry.path);
  const meta = pane.nasMeta || {};
  const live = !many && inside ? liveOf(pane, entry) : null;
  const anyDir = list.some(isDirLike);
  openMenu(x, y, [
    many ? { title: count(list.length, "files.common.count.items_selected", int) } : null,
    !many && { label: dir ? t("files.common.open") : t("files.common.preview"), icon: dir ? "forward" : "eye", key: dir ? "Enter" : "Space", action: () => app.open(pane, entry) },
    !many && dir && { label: t("files.common.open_in_new_tab"), icon: "plus", key: "Ctrl+Enter", action: () => app.newTab(entry.path) },
    inside && (!anyDir || info.admin) && { label: many || dir ? t("files.menus.download_zip") : t("files.common.download"), icon: "download", action: () => app.download(list) },
    "-",
    inside && (!anyDir || info.admin) && { label: t("files.nasbackups.restore_to"), icon: "move", action: () => pickAndRestore(app, pane, list) },
    inside && { label: t("files.common.copy"), icon: "copy", key: "Ctrl+C", action: () => app.setClipboard("copy", pane) },
    live && { label: t("files.versions.versions_menu"), icon: "clock", action: () => openVersions(app, { ...entry, path: live }) },
    live && !dir && meta.snapshot && { label: t("files.nasbackups.compare_now"), icon: "split", action: () => compareBackup(live, entry.name, meta.job, meta.snapshot, meta.time_ms) },
    "-",
    !many && dir && { label: t("files.common.add_favorites"), icon: "star", action: () => app.toggleFavorite(entry.path) },
    { label: t("files.common.copy_path"), icon: "link", key: "Ctrl+Shift+C", action: () => app.copyPaths(list, "nas") },
    { label: t("files.menus.properties"), icon: "info", key: "Ctrl+I", action: () => app.toggleInfo() },
  ]);
}
