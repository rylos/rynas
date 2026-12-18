// What is done to files: opening, previews, editing, downloads, archives,
// clipboard, transfers, delete, rename, new folders, sizes and uploads.
// Methods of App (main.js).

import { api } from "./api.js";
import { prefs } from "./prefs.js";
import { t, count } from "./i18n.js";
import { esc, int, size, baseName, parentOf, joinPath, isDirLike } from "./format.js";
import { svg, glyph, previewKind, archiveStem, isProtectedFolder } from "./icons.js";
import { isBrowsable, archiveOf, readOnlyToast } from "./archive.js";
import { $, toast, errorToast, confirmBox, promptBox, pickFolder, copyText, dialog } from "./ui.js";
import * as transfers from "./transfers.js";
import { upload, fromInput } from "./uploads.js";
import { quickLook } from "./preview.js";
import { spaceAnalysis } from "./space.js";
import { moveFolderIcons } from "./iconpick.js";
import { mount, host } from "./host.js";
import { serverAddress } from "./conns.js";
import { changed as appChanged } from "./appdata.js";
import { isReadOnly, readOnlyHere, atBackups, backupsToast, isBackupTop, isWholeBackup } from "./backups.js";
import { atVersions, insideVersion, versionsToast, restoreTo } from "./nasbackups.js";
import { recordRename, recordNewFolder, recordTransfer } from "./undo.js";
import { batchRename } from "./rename.js";

/** Items from different folders (opened in place) with one name would land on each other. */
function sameNames(paths) {
  const n = nameTwice(paths);
  if (n !== null) toast(t("files.actions.two_items_named_n", { n }), { kind: "error" });
  return n !== null;
}

/** The first name two of `paths` share, or null. */
function nameTwice(paths) {
  const seen = new Set();
  for (const p of paths) {
    const n = baseName(p);
    if (seen.has(n)) return n;
    seen.add(n);
  }
  return null;
}

/** The archive an item is inside, or null: the archive file itself (once opened, its path is a root) is an ordinary file. */
const insideArchive = (path) => {
  const a = archiveOf(path);
  return a && a.inner ? a : null;
};

/**
 * What copying or moving `paths` into `dest` comes to: `op` is "copy", "move" or "extract"
 * (out of an archive), null when nothing starts; `why` then tells the reason, if there is one to
 * tell. The same answer for the transfer and for what a drag says before the drop.
 */
export function transferPlan(op, paths, dest) {
  const no = (why) => ({ op: null, why });
  if (!paths.length || !dest || dest === "/") return no();
  if (archiveOf(dest)) return no(readOnlyToast);
  // a backup takes nothing in and gives nothing away: its files are copied out
  if (atBackups(dest) || (op === "move" && paths.some(atBackups))) return no(backupsToast);
  // a NAS backup's version takes nothing in; its items come back with a restore (a copy)
  if (atVersions(dest) || (op === "move" && paths.some(atVersions))) return no(versionsToast);
  if (paths.some(atVersions)) return paths.every(insideVersion) && !dest.startsWith("/:") && !dest.startsWith("/@") ? { op: "restore" } : no(versionsToast);
  const from = insideArchive(paths[0]);
  // out of an archive: those items are extracted, never moved
  if (from) return paths.some((p) => insideArchive(p)?.root !== from.root) ? no() : { op: "extract" };
  if (paths.some((p) => dest === p || dest.startsWith(p + "/"))) return no(() => toast(t("files.actions.folder_cannot_go_inside_itself"), { kind: "error" }));
  if (op === "move" && paths.every((p) => parentOf(p) === dest)) return no();
  if (nameTwice(paths) !== null) return no(() => sameNames(paths));
  return { op };
}

// what cutPaths answers with nothing cut: only ever read
const NOTHING_CUT = new Set();

export const actionMethods = {
  /** A text file the editor opens: not in an archive nor a read-only folder, 8 MB at most. */
  editable(pane, entry) {
    return !isReadOnly(pane) && entry.kind === "f" && entry.size <= 8 * 1024 * 1024 && previewKind(entry) === "text";
  },

  async edit(pane, entry) {
    let editFile;
    try {
      ({ editFile } = await import("./editor.js"));
    } catch {
      // the module is not there any more: an upgrade happened while this tab was open
      toast(t("files.actions.editor_cannot_opened_reload_page"), { kind: "error" });
      return;
    }
    const saved = await editFile(entry.path, { label: this.displayPath(entry.path) });
    pane.focus();
    if (saved) {
      this.refreshFolders([parentOf(entry.path)]);
      appChanged(entry.path);
    }
  },

  analyseSpace(path) {
    // a PC's whole backup is never analysed (the server refuses it too)
    if (isBackupTop(path)) return;
    spaceAnalysis(path, (p) => this.pane.go(p));
  },

  open(pane, entry) {
    if (!entry) return;
    if (isDirLike(entry) || (isBrowsable(entry) && !pane.archive)) return pane.go(entry.path);
    if (previewKind(entry) !== "other") return this.quickLook(pane);
    this.download([entry]);
  },

  quickLook(pane = this.pane) {
    const e = pane.visible[pane.cursor];
    if (!e) return;
    if (isDirLike(e)) return pane.go(e.path);
    quickLook(pane, (list) => this.download(list));
  },

  download(entries) {
    if (!entries.length) return;
    // a PC's whole backup or whole snapshot is not zipped from here
    if (entries.some((e) => isDirLike(e) && isWholeBackup(e.path) && !insideVersion(e.path))) return;
    // out of an archive only single files: the rest is extracted
    if (insideArchive(entries[0].path) && (entries.length > 1 || isDirLike(entries[0]))) return toast(t("files.actions.inside_archive_only_single_files"), { kind: "error" });
    const a = document.createElement("a");
    a.href = api.download(entries.map((e) => e.path));
    a.download = "";
    mount(a);
    a.click();
    a.remove();
    if (entries.length > 1 || isDirLike(entries[0])) toast(t("files.actions.download_started_zip_archive"), { timeout: 2500 });
  },

  compress(pane) {
    if (isReadOnly(pane)) return readOnlyHere(pane);
    const list = pane.targets().filter((e) => !e.share);
    if (!list.length || pane.path === "/" || sameNames(list.map((e) => e.path))) return;
    const base = list.length === 1 ? (isDirLike(list[0]) ? list[0].name : archiveStem(list[0].name)) : baseName(pane.path) || t("files.common.archive");
    // zip opens anywhere; tar.zst (zstd levels 1, 3, 9 on the NAS) is faster and smaller
    // and keeps permissions and links
    const formats = {
      zip: {
        ext: ".zip",
        levels: [["normal", t("files.common.normal")], ["fast", t("files.actions.fast")], ["store", t("files.actions.none_store_only_fastest")]],
        hint: t("files.actions.photos_videos_music_archives_stored"),
      },
      "tar.zst": {
        ext: ".tar.zst",
        levels: [["normal", t("files.common.normal")], ["fast", t("files.actions.fast")], ["best", t("files.actions.best_slow")]],
        hint: t("files.actions.photos_videos_music_archives_not"),
      },
    };
    const dlg = dialog(`<form method="dialog">
      <div class="dlg-head"><div class="dlg-icon">${svg("archive")}</div><h2>${t("files.actions.create_archive")}</h2></div>
      <div class="dlg-body">
        <p>${t("files.actions.n_archive_in_same_folder", { n: count(list.length, "files.common.count.items", int) })}</p>
        <label class="field"><span>${t("files.actions.format")}</span><select class="fm">
          <option value="zip">${t("files.actions.zip_opens_anywhere")}</option><option value="tar.zst">${t("files.actions.tar_zst_faster_smaller_keeps")}</option></select></label>
        <label class="field"><span>${t("files.actions.archive_name")}</span><input type="text" class="nm" value="${esc(base)}.zip" spellcheck="false"></label><div class="hint err"></div>
        <label class="field"><span>${t("files.common.compression")}</span><select class="lv"></select></label>
        <p class="hint lvhint"></p>
      </div>
      <div class="dlg-foot"><button type="button" class="btn cancel">${t("files.common.cancel")}</button><button class="btn primary">${t("files.actions.compress")}</button></div></form>`);
    const input = dlg.querySelector(".nm");
    const fmt = dlg.querySelector(".fm");
    const lv = dlg.querySelector(".lv");
    const stemOf = (name) => name.replace(/\.(zip|tar\.zstd?|tzstd?)$/i, "");
    const pickStem = () => {
      input.focus();
      input.setSelectionRange(0, stemOf(input.value).length);
    };
    const showFormat = () => {
      const f = formats[fmt.value];
      lv.innerHTML = f.levels.map(([value, label]) => `<option value="${value}">${esc(label)}</option>`).join("");
      dlg.querySelector(".lvhint").textContent = f.hint;
    };
    // the extension follows the format, the name stays
    fmt.onchange = () => {
      input.value = stemOf(input.value) + formats[fmt.value].ext;
      showFormat();
      pickStem();
    };
    showFormat();
    pickStem();
    dlg.querySelector(".cancel").onclick = () => dlg.close();
    const err = dlg.querySelector(".err");
    input.oninput = () => (err.textContent = "");
    dlg.querySelector("form").onsubmit = (e) => {
      const name = input.value.trim();
      if (!name || name.includes("/") || name === "." || name === "..") {
        e.preventDefault();
        err.textContent = t("files.common.invalid_name");
        err.style.color = "var(--crit)";
        input.focus();
        return;
      }
      transfers.start({ op: "compress", sources: list.map((e) => e.path), dest: pane.path, name, format: fmt.value, level: lv.value });
    };
  },

  async extract(pane, entry, mode) {
    let dest = parentOf(entry.path);
    if (mode === "pick") {
      dest = await pickFolder({ title: t("files.actions.extract_x", { x: entry.name }), start: this.other()?.path || dest, ok: t("files.common.extract_here"), label: (p) => this.displayPath(p), purpose: "extract" });
      if (!dest) return;
    }
    transfers.start({ op: "extract", sources: [entry.path], dest, into_folder: mode !== "here", conflict: mode === "here" ? (prefs.conflict === "ask" ? "rename" : prefs.conflict) : "rename" });
  },


  copyPaths(entries, style) {
    const host = location.hostname;
    const fmt = (p) => {
      const c = this.connOf(p);
      if (c) return serverAddress(c, p, style);
      return style === "smb" ? `\\\\${host}${p.replace(/\//g, "\\")}` : style === "url" ? `smb://${host}/${p.split("/").filter(Boolean).map(encodeURIComponent).join("/")}` : p;
    };
    copyText(entries.map((e) => fmt(e.path || e)).join("\n"));
  },

  cutPaths() {
    const cb = this.clipboard;
    if (cb?.op !== "cut") return NOTHING_CUT;
    // made once for a clipboard: every paint of every pane asks (each scroll, each arrow key)
    return (cb.set ??= new Set(cb.paths));
  },

  setClipboard(op, pane) {
    if (op === "cut" && isReadOnly(pane)) return readOnlyHere(pane);
    // snapshots stay where they are: cutting one copies nothing away
    const list = pane.targets().filter((e) => !e.share && !(op === "cut" && (e.readonly || isProtectedFolder(e) || pane.writable === false)));
    if (!list.length) return;
    const cb = { op, paths: list.map((e) => e.path), from: pane.path };
    this.clipboard = cb;
    // the paths go to the system clipboard too (as a desktop file manager does): an image
    // copied before is gone from it, so Ctrl+V can tell which copy is the newer one
    navigator.clipboard?.writeText(cb.paths.join("\n")).then(() => (cb.synced = true), () => {});
    toast(t(op === "cut" ? "files.actions.n_ready_move_paste_ctrl" : "files.actions.n_ready_copy_paste_ctrl", { n: count(list.length, "files.common.count.items", int) }), { timeout: 2200 });
    this.allPanes().forEach((p) => p.paint());
    pane.renderStatus();
  },

  /**
   * Ctrl+V left to the browser: its paste event brings what the system clipboard holds. A
   * browser that sends none (or nothing usable) gets this app's own paste a moment later.
   */
  awaitSystemPaste(pane) {
    clearTimeout(this.systemPasteTimer);
    const fallback = () => this.clipboard && this.paste(pane);
    this.systemPasteTimer = setTimeout(fallback, 200);
    const onPaste = (e) => {
      clearTimeout(this.systemPasteTimer);
      const target = e.composedPath()[0];
      const typing = target?.isContentEditable || ["INPUT", "TEXTAREA", "SELECT"].includes(target?.tagName);
      if (typing || !this.pasteFromSystem(pane, e.clipboardData)) return fallback();
      e.preventDefault();
    };
    host.root.addEventListener("paste", onPaste, { once: true, capture: true });
    setTimeout(() => host.root.removeEventListener("paste", onPaste, { capture: true }), 250);
  },

  /**
   * What a paste event carries: an image (a screenshot, an image copied in a browser) is
   * saved as a file after asking its name; files (copied in a desktop file manager) are
   * uploaded. True when it held either.
   */
  pasteFromSystem(pane, data) {
    const files = [...(data?.items || [])].filter((i) => i.kind === "file").map((i) => i.getAsFile()).filter(Boolean);
    if (!files.length) return false;
    const dest = pane.path;
    if (dest === "/") {
      toast(t("files.actions.open_shared_folder_first"));
      return true;
    }
    if (isReadOnly(pane)) {
      readOnlyHere(pane);
      return true;
    }
    const done = () => {
      this.refreshFolders([dest]);
      appChanged(dest);
    };
    const image = pastedImage(files);
    if (image) this.saveImage(dest, image, done);
    else upload(dest, files.map((file) => ({ file, rel: file.name })), done);
    return true;
  },

  /** Asks the name of a pasted image ("Pasted image.png", or (2)… when taken), then uploads it. */
  async saveImage(dest, { blob, ext, kind }, done) {
    const base = t("files.actions.pasted_image");
    const names = Array.from({ length: 50 }, (_, i) => `${base}${i ? ` (${i + 1})` : ""}.${ext}`);
    let taken = new Set();
    try {
      taken = new Set((await api.exists(dest, names)).taken.map((x) => x.name));
    } catch (e) {
      return errorToast(e);
    }
    const name = await promptBox({
      title: t("files.actions.paste_image"),
      label: t("files.common.name"),
      value: names.find((n) => !taken.has(n)) || names[0],
      note: t("files.actions.image_kind_size", { kind, size: size(blob.size) }),
      icon: "paste",
      ok: t("files.common.save"),
      select: (v) => [0, v.lastIndexOf(".") > 0 ? v.lastIndexOf(".") : v.length],
      validate: (v) => (!v.trim() || v.includes("/") ? t("files.common.invalid_name") : null),
    });
    if (!name) return;
    upload(dest, [{ file: new File([blob], name.trim(), { type: blob.type }), rel: name.trim() }], done);
  },

  async paste(pane = this.pane, dest = pane.path, verify = false) {
    const cb = this.clipboard;
    if (!cb || dest === "/" || cb.pasting) return;
    if (cb.op === "cut" && cb.paths.every((p) => parentOf(p) === dest)) return toast(t("files.actions.items_already_in_folder"));
    if (cb.op !== "cut") {
      this.transfer("copy", cb.paths, dest, verify);
      return;
    }
    // a second Ctrl+V while this one starts would move the same items again
    cb.pasting = true;
    let started = false;
    try {
      started = await this.transfer("move", cb.paths, dest, verify);
    } finally {
      cb.pasting = false;
    }
    // a paste refused (into itself, a read-only destination) or that did not start keeps the
    // cut, for another try elsewhere
    if (!started || this.clipboard !== cb) return;
    this.clipboard = null;
    this.allPanes().forEach((p) => p.paint());
  },

  /**
   * `verify`: each file is read back and compared (xxHash3); a move deletes the originals only
   * after that. True when the job started; a refusal says why (a toast) and is false.
   */
  async transfer(op, paths, dest, verify = false) {
    const plan = transferPlan(op, paths, dest);
    if (!plan.op) {
      plan.why?.();
      return false;
    }
    if (plan.op === "restore") return restoreTo(this, paths, dest);
    if (plan.op === "extract") {
      return !!(await transfers.start({ op: "extract", sources: [insideArchive(paths[0]).root], members: paths.map((p) => insideArchive(p).inner), dest, conflict: prefs.conflict === "ask" ? "rename" : prefs.conflict }));
    }
    // for Ctrl+Z: only the names the destination did not hold yet are undone
    let fresh = null;
    try {
      const taken = new Set((await api.exists(dest, paths.map(baseName))).taken.map((x) => x.name));
      fresh = new Set(paths.map(baseName).filter((n) => !taken.has(n)));
    } catch {
      // not known: the transfer runs, without an undo
    }
    const id = await transfers.start({ op, sources: paths, dest, verify });
    recordTransfer(id, op, paths, dest, fresh);
    return id != null;
  },

  async copyTo(pane, op, verify = false) {
    // nothing moves out of an archive or a backup (F6, Shift+F6): said at once, as for Cut
    if (op === "move" && isReadOnly(pane)) return readOnlyHere(pane);
    const list = pane.targets().filter((e) => !e.share);
    if (!list.length) return;
    const other = this.other();
    const dest = await pickFolder({
      title: t(op === "move" ? (verify ? "files.actions.move_n_verification" : "files.actions.move_n") : verify ? "files.actions.copy_n_verification" : "files.actions.copy_n", { n: count(list.length, "files.common.count.items", int) }),
      start: other ? other.path : pane.path,
      ok: t(op === "move" ? "files.common.move_here" : "files.common.copy_here"),
      label: (p) => this.displayPath(p),
      purpose: "transfer",
    });
    if (dest) this.transfer(op, list.map((e) => e.path), dest, verify);
  },

  toOtherPane(op, verify = false) {
    const other = this.other();
    if (!other) return toast(t("files.actions.open_dual_pane_f3"));
    if (op === "move" && isReadOnly(this.pane)) return readOnlyHere(this.pane);
    const list = this.pane.targets().filter((e) => !e.share);
    if (list.length) this.transfer(op, list.map((e) => e.path), other.path, verify);
  },

  async remove(pane, permanent = false) {
    if (isReadOnly(pane)) return readOnlyHere(pane);
    // a recycle bin is emptied, not thrown away (Canc on it does nothing)
    const list = pane.targets().filter((e) => !e.share && e.full === undefined && !e.readonly && !isProtectedFolder(e));
    if (!list.length || pane.writable === false) return;
    const inBin = pane.path.split("/").includes("#recycle");
    const recycle = pane.recycle && !permanent && !inBin;
    if (prefs.confirmDelete || !recycle) {
      const names = list.map((e) => `<i class="gi">${glyph(e)}</i>${esc(e.name)}`);
      const ok = await confirmBox({
        title: recycle ? t("files.actions.move_recycle_bin") : t("files.actions.delete_permanently"),
        message: recycle
          ? count(list.length, "files.actions.count.go_recycle", int)
          : `<b style="color:var(--crit)">${count(list.length, "files.actions.count.deleted_permanently", int)}</b>${!pane.recycle && !inBin ? "<br>" + t("files.actions.recycle_bin_shared_folder_off") : ""}`,
        items: names,
        ok: recycle ? t("files.common.move_recycle_bin") : t("files.common.delete"),
        danger: !recycle,
        icon: "trash",
      });
      if (!ok) return;
    }
    transfers.start({ op: "delete", sources: list.map((e) => e.path), permanent: !recycle });
  },

  /** Empties a shared folder's recycle bin for good, after asking. */
  async emptyBin(bin) {
    let entries;
    try {
      entries = (await api.list(bin)).entries;
    } catch (err) {
      return errorToast(err);
    }
    if (!entries.length) return toast(t("files.actions.recycle_bin_already_empty"));
    const ok = await confirmBox({
      title: t("files.actions.empty_recycle_bin"),
      message: `<b style="color:var(--crit)">${count(entries.length, "files.actions.count.deleted_permanently", int)}</b>`,
      ok: t("files.common.empty_recycle_bin"),
      danger: true,
      icon: "trash",
    });
    if (ok) transfers.start({ op: "delete", sources: entries.map((e) => joinPath(bin, e.name)), permanent: true });
  },

  /** Renamed items keep their place in every pane: opened folders, selection. */
  renamedPaths(done) {
    for (const p of this.allPanes()) p.renamedPaths(done);
  },

  /** Several items: the batch rename dialog. */
  renameMany(pane, list) {
    if (isReadOnly(pane)) return readOnlyHere(pane);
    list = list.filter((e) => !e.share && !e.readonly && !isProtectedFolder(e));
    if (!list.length || pane.writable === false) return;
    batchRename(this, pane, list);
  },

  async renamePrompt(pane, e) {
    if (isReadOnly(pane)) return readOnlyHere(pane);
    if (e.readonly || isProtectedFolder(e) || pane.writable === false) return;
    const name = await promptBox({
      title: t("files.common.rename"),
      label: t("files.actions.new_name"),
      value: e.name,
      ok: t("files.common.rename"),
      select: (v) => {
        const i = v.lastIndexOf(".");
        return [0, isDirLike(e) || i <= 0 ? v.length : i];
      },
      validate: (v) => (!v.trim() || v.includes("/") ? t("files.common.invalid_name") : null),
    });
    if (!name || name === e.name) return;
    try {
      await api.rename(e.path, name);
      recordRename([[e.path, name]]);
      this.renamedPaths([[e.path, name]]);
      if (isDirLike(e)) moveFolderIcons(e.path, joinPath(parentOf(e.path), name));
      await pane.reload();
      pane.selectPath(joinPath(parentOf(e.path), name));
      this.refreshFolders([parentOf(e.path)]);
      appChanged(e.path);
    } catch (err) {
      errorToast(err);
    }
  },

  async newFolder(pane = this.pane) {
    if (pane.path === "/") return;
    if (isReadOnly(pane)) return readOnlyHere(pane);
    const name = await promptBox({ title: t("files.common.new_folder"), label: t("files.common.name"), value: t("files.common.new_folder"), icon: "folderPlus", ok: t("files.actions.create"), validate: (v) => (!v.trim() || v.includes("/") ? t("files.common.invalid_name") : null) });
    if (!name) return;
    try {
      await api.mkdir(pane.path, name);
      recordNewFolder(joinPath(pane.path, name));
      await pane.reload();
      pane.selectPath(joinPath(pane.path, name));
      appChanged(pane.path);
    } catch (err) {
      errorToast(err);
    }
  },

  async computeSizes(pane, entries) {
    // a PC's whole backup or whole snapshot is not summed up from here
    const dirs = entries.filter((e) => isDirLike(e) && !isWholeBackup(e.path));
    if (!dirs.length) return;
    toast(t("files.actions.computing_sizes"), { timeout: 1500 });
    const queue = [...dirs];
    const worker = async () => {
      while (queue.length) {
        const e = queue.shift();
        try {
          const u = await api.usage([e.path]);
          pane.dirSizes.set(e.path, u);
          pane.paint(true);
          pane.renderInfo();
          pane.renderStatus();
        } catch (err) {
          errorToast(err);
        }
      }
    };
    await Promise.all([worker(), worker(), worker()]);
  },

  bindUploadInputs() {
    const files = $("#upload-files");
    const folder = $("#upload-folder");
    const go = (input) => {
      const items = fromInput(input.files);
      const dest = this.uploadDest || this.pane.path;
      input.value = "";
      upload(dest, items, () => {
        this.refreshFolders([dest]);
        appChanged(dest);
      });
    };
    files.onchange = () => go(files);
    folder.onchange = () => go(folder);
  },

  pickUpload(kind, pane = this.pane) {
    if (pane.path === "/") return toast(t("files.actions.open_shared_folder_first"));
    if (isReadOnly(pane)) return readOnlyHere(pane);
    this.uploadDest = pane.path;
    $(kind === "folder" ? "#upload-folder" : "#upload-files").click();
  },
};

/** Image types by preference, with their extension and the name shown. */
const IMAGE_TYPES = [
  ["image/png", "png", "PNG"],
  ["image/jpeg", "jpg", "JPEG"],
  ["image/webp", "webp", "WebP"],
  ["image/avif", "avif", "AVIF"],
  ["image/gif", "gif", "GIF"],
  ["image/bmp", "bmp", "BMP"],
  ["image/tiff", "tif", "TIFF"],
  ["image/svg+xml", "svg", "SVG"],
];

/**
 * The image of a paste, when the clipboard holds an image rather than files: browsers hand a
 * screenshot or a copied image as one file with a made-up name ("image.png"). The best type
 * offered wins.
 */
function pastedImage(files) {
  const generic = (f) => !f.name || /^image\.\w+$/i.test(f.name);
  if (!files.every((f) => f.type.startsWith("image/") && generic(f))) return null;
  for (const [type, ext, kind] of IMAGE_TYPES) {
    const blob = files.find((f) => f.type === type);
    if (blob) return { blob, ext, kind };
  }
  return null;
}
