// The context menu of the panes and the menus of their toolbar.
// Methods of App (main.js).

import { sharePermissions, permsDialog } from "./perms.js";
import { prefs, save } from "./prefs.js";
import { t, count } from "./i18n.js";
import { int, parentOf, baseName, isDirLike } from "./format.js";
import { isArchive, archiveStem, isProtectedFolder } from "./icons.js";
import { isBrowsable } from "./archive.js";
import { openMenu, copyText, toast } from "./ui.js";
import { openSettings } from "./settings.js";
import { isRemote } from "./conns.js";
import { isReadOnly, isBackupTop, hasNoSmbPath } from "./backups.js";
import { selectByPattern, selectDifferences } from "./select.js";
import { isAppsRoot } from "./appdata.js";
import { undo, undoLabel, redo, redoLabel } from "./undo.js";
import { findDuplicates } from "./dupes.js";
import { openFind } from "./find.js";
import { openVersions, hasVersions } from "./versions.js";
import { syncFolders } from "./sync.js";
import { atVersions, versionsMenu } from "./nasbackups.js";

export const menuMethods = {
  /** Whether these items have permissions to look at: on the NAS, not in an archive, no shared folder itself. */
  hasPerms(pane, list) {
    return list.length > 0 && pane.path !== "/" && !pane.archive && !atVersions(pane.path) && !isAppsRoot(pane.path) && !isBackupTop(pane.path) && !list.some((e) => e.share || isRemote(e.path));
  },

  contextMenu(pane, entry, x, y) {
    const list = pane.targets();
    const many = list.length > 1;
    const atRoot = pane.path === "/";
    const canPaste = this.clipboard && !atRoot;
    const remote = isRemote(pane.path);
    if (!entry) {
      // an archive, or a read-only folder (a PC's backup): nothing is made or pasted
      const ro = isReadOnly(pane);
      const atRootOrRo = atRoot || ro;
      return openMenu(x, y, [
        !atRootOrRo && { label: t("files.common.new_folder"), icon: "folderPlus", key: "Ctrl+Shift+N", action: () => this.newFolder(pane) },
        !atRootOrRo && { label: t("files.menus.upload_files"), icon: "upload", key: "Ctrl+U", action: () => this.pickUpload("files", pane) },
        !atRootOrRo && { label: t("files.menus.upload_folder"), icon: "upload", action: () => this.pickUpload("folder", pane) },
        canPaste && !ro && "-",
        canPaste && !ro && { label: t(this.clipboard.op === "cut" ? "files.menus.paste_move_n" : "files.menus.paste_n", { n: this.clipboard.paths.length }), icon: "paste", key: "Ctrl+V", action: () => this.paste(pane) },
        canPaste && !ro && { label: t(this.clipboard.op === "cut" ? "files.menus.paste_verification_move_n" : "files.menus.paste_verification_n", { n: this.clipboard.paths.length }), icon: "shield", key: "Ctrl+Shift+V", action: () => this.paste(pane, pane.path, true) },
        "-",
        { label: t("files.common.select_all"), key: "Ctrl+A", action: () => pane.selectAll() },
        { label: prefs.showHidden ? t("files.menus.hide_hidden_files") : t("files.common.show_hidden_files"), icon: prefs.showHidden ? "eyeOff" : "eye", key: "Ctrl+H", action: () => this.toggleHidden() },
        !isBackupTop(pane.path) && { label: t("files.menus.compute_folder_sizes"), icon: "drive", action: () => this.computeSizes(pane, pane.visible) },
      pane.flatAllowed() && { label: t("files.dupes.find_duplicates"), icon: "copy", action: () => findDuplicates(this, pane.path) },
      { label: t("files.sync.sync_folders_menu"), icon: "refresh", action: () => this.startSync() },
      pane.path !== "/" && !pane.archive && !remote && !isBackupTop(pane.path) && { label: t("files.common.space_analysis"), icon: "pie", action: () => this.analyseSpace(pane.path) },
        "-",
        !atRoot && { label: t("files.menus.copy_folder_path"), icon: "link", action: () => copyText(this.copyPath(pane.path)) },
        !atRoot && { label: t("files.common.add_favorites"), icon: "star", key: "Ctrl+D", action: () => this.toggleFavorite(pane.path) },
        { label: t("files.common.refresh"), icon: "refresh", key: "F5", action: () => pane.reload() },
        baseName(pane.path) === "#recycle" && !remote && !isReadOnly(pane) && "-",
        baseName(pane.path) === "#recycle" && !remote && !isReadOnly(pane) && { label: t("files.common.empty_recycle_bin"), icon: "trash", danger: true, action: () => this.emptyBin(pane.path) },
      ]);
    }
    // the NAS backups' versions: read-only, their own actions
    if (atVersions(pane.path)) return versionsMenu(this, pane, entry, x, y);
    const dir = isDirLike(entry);
    const share = !!entry.share;
    // a recycle bin is emptied, not thrown away
    const bin = list.some((e) => e.full !== undefined);
    // a snapshot, or a folder inside one: what is there stays
    // (and the NAS's own folders: #snapshot, #recycle…)
    const fixed = pane.writable === false || list.some((e) => e.readonly || isProtectedFolder(e));
    const shareObj = share ? this.shares.find((s) => "/" + s.name === entry.path) : null;
    const other = this.other();
    // inside an archive: read-only, and folders come out by copying
    const arch = !!pane.archive;
    // …and in a read-only folder (a PC's backup) items are copied out, never changed
    const ro = isReadOnly(pane);
    // a PC's whole backup or a whole snapshot: never measured, analysed or zipped from here
    const whole = isBackupTop(pane.path);
    // the apps' data and the PCs' backups are no SMB shares
    const noSmb = hasNoSmbPath(pane.path);
    const enter = !many && !arch && isBrowsable(entry);
    openMenu(x, y, [
      many ? { title: count(list.length, "files.common.count.items_selected", int) } : null,
      !many && { label: dir || enter ? t("files.common.open") : t("files.common.preview"), icon: dir || enter ? "forward" : "eye", key: dir || enter ? "Enter" : "Space", action: () => this.open(pane, entry) },
      enter && { label: t("files.common.open_in_new_tab"), icon: "plus", action: () => this.newTab(entry.path) },
      !many && dir && { label: t("files.common.open_in_new_tab"), icon: "plus", key: "Ctrl+Enter", action: () => this.newTab(entry.path) },
      !many && dir && other && { label: t("files.common.open_in_other_pane"), icon: "split", action: () => other.go(entry.path) },
      !many && this.editable(pane, entry) && { label: t("files.common.edit"), icon: "rename", key: "F4", action: () => this.edit(pane, entry) },
      (!arch || (!many && !dir)) && !(whole && (many || dir)) && { label: many || dir ? t("files.menus.download_zip") : t("files.common.download"), icon: "download", action: () => this.download(list) },
      "-",
      !share && !ro && !fixed && { label: t("files.common.cut"), icon: "cut", key: "Ctrl+X", action: () => this.setClipboard("cut", pane) },
      !share && { label: t("files.common.copy"), icon: "copy", key: "Ctrl+C", action: () => this.setClipboard("copy", pane) },
      dir && canPaste && !many && !ro && { label: t("files.menus.paste"), icon: "paste", action: () => this.paste(pane, entry.path) },
      "-",
      !share && { label: t("files.menus.copy"), icon: "copy", key: other ? "F5" : "", action: () => (other ? this.toOtherPane("copy") : this.copyTo(pane, "copy")) },
      !share && !ro && !fixed && { label: t("files.menus.move"), icon: "move", key: other ? "F6" : "", action: () => (other ? this.toOtherPane("move") : this.copyTo(pane, "move")) },
      !share && { label: t("files.menus.copy_verification"), icon: "shield", key: "Shift+F5", action: () => (other ? this.toOtherPane("copy", true) : this.copyTo(pane, "copy", true)) },
      !share && !ro && !fixed && { label: t("files.menus.move_verification"), icon: "shield", key: "Shift+F6", action: () => (other ? this.toOtherPane("move", true) : this.copyTo(pane, "move", true)) },
      !share && other && { label: t("files.menus.choose_folder"), icon: "move", action: () => this.copyTo(pane, "copy") },
      "-",
      !many && !share && !ro && !fixed && { label: t("files.common.rename"), icon: "rename", key: "F2", action: () => this.renamePrompt(pane, entry) },
      many && !share && !ro && !fixed && !bin && { label: t("files.rename.rename_n_menu", { n: count(list.length, "files.common.count.items", int) }), icon: "rename", key: "F2", action: () => this.renameMany(pane, list) },
      !share && !ro && !remote && { label: t("files.menus.compress"), icon: "archive", action: () => this.compress(pane) },
      !many && !ro && !remote && isArchive(entry) && { label: t("files.menus.extract_x", { x: archiveStem(entry.name) }), icon: "archive", action: () => this.extract(pane, entry, "folder") },
      !many && !ro && !remote && isArchive(entry) && { label: t("files.common.extract_here"), icon: "archive", action: () => this.extract(pane, entry, "here") },
      !many && !arch && !remote && isArchive(entry) && { label: t("files.menus.extract"), icon: "archive", action: () => this.extract(pane, entry, "pick") },
      !many && dir && { label: t("files.common.add_favorites"), icon: "star", action: () => this.toggleFavorite(entry.path) },
      !ro && !fixed && this.markable(pane, list) && { label: t("files.marks.menu"), icon: "tag", key: "Ctrl+Alt+1…7", action: () => this.marksDialog(pane, list) },
      "-",
      dir && !whole && { label: t("files.menus.compute_size"), icon: "drive", action: () => this.computeSizes(pane, list) },
      !many && dir && !arch && !remote && !whole && { label: t("files.common.space_analysis"), icon: "pie", action: () => this.analyseSpace(entry.path) },
      !many && dir && !arch && !remote && !whole && !isBackupTop(entry.path) && { label: t("files.dupes.find_duplicates"), icon: "copy", action: () => findDuplicates(this, entry.path) },
      !many && !bin && hasVersions(entry, pane) && { label: t("files.versions.versions_menu"), icon: "clock", action: () => openVersions(this, entry) },
      !many && pane.summable(entry) && { label: t("files.menus.checksum"), icon: "hash", action: () => pane.checksumDialog(entry) },
      !remote && { label: t("files.common.copy_path"), icon: "link", key: "Ctrl+Shift+C", action: () => this.copyPaths(list, "nas") },
      !remote && !noSmb && { label: t("files.menus.copy_network_path_nas"), icon: "link", action: () => this.copyPaths(list, "smb") },
      remote && { label: t("files.common.copy_address"), icon: "link", key: "Ctrl+Shift+C", action: () => this.copyPaths(list, "smb") },
      (!remote || this.connOf(pane.path)?.kind === "smb") && !noSmb && { label: t("files.menus.copy_smb_address"), icon: "link", action: () => this.copyPaths(list, "url") },
      "-",
      !share && !bin && !ro && !fixed && { label: pane.recycle && !pane.path.includes("#recycle") ? t("files.common.move_recycle_bin") : t("files.common.delete"), icon: "trash", key: "Del", danger: true, action: () => this.remove(pane) },
      !share && !bin && !ro && !fixed && pane.recycle && { label: t("files.common.delete_permanently"), icon: "trash", key: "Shift+Del", danger: true, action: () => this.remove(pane, true) },
      !many && entry.full !== undefined && !ro && !remote && { label: t("files.common.empty_recycle_bin"), icon: "trash", danger: true, action: () => this.emptyBin(entry.path) },
      "-",
      this.hasPerms(pane, list) && { label: t("files.common.permissions_menu"), icon: "shield", action: () => permsDialog(this, list) },
      { label: t("files.menus.properties"), icon: "info", key: "Ctrl+I", action: () => (prefs.info ? this.infoRoom() : this.toggleInfo()) },
      !many && shareObj && !shareObj.home && shareObj.volume && !this.removableShare(entry.path) && "-",
      !many && shareObj && !shareObj.home && shareObj.volume && !this.removableShare(entry.path) && { label: t("files.common.permissions_menu"), icon: "shield", action: () => sharePermissions(shareObj) },
      !many && share && this.removableShare(entry.path) && "-",
      !many && share && this.removableShare(entry.path) && { label: t("files.common.eject"), icon: "eject", action: () => this.eject(entry.name) },
    ]);
  },

  newMenu(pane, anchor) {
    const r = anchor.getBoundingClientRect();
    const disabled = pane.path === "/" || isReadOnly(pane);
    openMenu(r.left, r.bottom + 4, [
      { label: t("files.common.new_folder"), icon: "folderPlus", key: "Ctrl+Shift+N", disabled, action: () => this.newFolder(pane) },
      { label: t("files.menus.upload_files"), icon: "upload", key: "Ctrl+U", disabled, action: () => this.pickUpload("files", pane) },
      { label: t("files.menus.upload_folder"), icon: "upload", disabled, action: () => this.pickUpload("folder", pane) },
      "-",
      { label: t("files.common.new_tab"), icon: "plus", key: "Ctrl+T", action: () => this.newTab(this.newTabPath()) },
    ]);
  },

  /**
   * Why the two panes cannot be synchronized (the text to show), or "" when they can: both
   * on folders of the NAS one may write in, neither inside the other.
   */
  syncProblem() {
    const other = this.other();
    if (!this.isSplit() || !other) return t("files.sync.open_dual_pane");
    const ok = (p) => p.path !== "/" && !p.archive && !isRemote(p.path) && !isReadOnly(p) && !isBackupTop(p.path);
    if (!ok(this.pane) || !ok(other)) return t("files.sync.only_nas_folders");
    const [a, b] = [this.pane.path, other.path];
    if (a === b) return t("files.sync.same_folder");
    if (a.startsWith(b + "/") || b.startsWith(a + "/")) return t("files.sync.nested");
    return "";
  },

  /** The synchronization dialog, or why it cannot open (never an entry that just vanishes). */
  startSync() {
    const why = this.syncProblem();
    if (why) return toast(why);
    syncFolders(this, ...this.current.panes);
  },

  /** The duplicate finder for `path`, or why it does not look there. */
  startDuplicates(pane, path = pane.path) {
    if (!pane.flatAllowed() || isBackupTop(path)) return toast(t("files.dupes.nas_folder_only"));
    findDuplicates(this, path);
  },

  /** The advanced search below the pane's folder, or why it does not look there. */
  advancedSearch(pane) {
    if (!pane.flatAllowed()) return toast(t("files.find.nas_folder_only"));
    openFind(pane);
  },

  /** The differences between the two panes, or how to get a second pane. */
  startDifferences() {
    if (!this.isSplit()) return toast(t("files.select.open_dual_pane"));
    selectDifferences(...this.current.panes);
  },

  moreMenu(pane, anchor) {
    const r = anchor.getBoundingClientRect();
    const fav = (prefs.favorites || []).some((f) => f.path === pane.path);
    const undoing = undoLabel();
    const redoing = redoLabel();
    // the toolbar's buttons a narrow pane has no room for come first, so none is lost
    const tb = anchor.closest(".toolbar");
    const gone = (sel) => {
      const b = tb.querySelector(sel);
      return b && !b.offsetWidth ? b : null;
    };
    const tool = (sel, key, shortcut, icon, on) => {
      const b = gone(sel);
      return b && { label: (on ? "✓ " : "") + t(key), icon, key: shortcut, disabled: b.disabled, action: () => b.click() };
    };
    const tools = [
      tool(".b-fwd", "files.pane.forward", "Alt+→", "forward"),
      tool(".b-refresh", "files.common.refresh", "F5", "refresh"),
      tool(".views [data-v=list]", "files.common.list", "Ctrl+1", "list", pane.view === "list"),
      tool(".views [data-v=grid]", "files.pane.grid", "Ctrl+2", "grid", pane.view === "grid"),
      tool(".views [data-v=columns]", "files.common.columns", "Ctrl+3", "columns", pane.view === "columns"),
      tool(".b-flat", "files.menus.flat_view", null, "layers", pane.flat),
      tool(".b-hidden", "files.pane.hidden_files", "Ctrl+H", "eye", prefs.showHidden),
      tool(".b-split", "files.common.dual_pane", "F3", "split", this.isSplit()),
      tool(".b-info", "files.common.info_panel", "Ctrl+I", "info", prefs.info),
    ];
    openMenu(r.right - 240, r.bottom + 4, [
      ...tools,
      "-",
      { label: undoing ? t("files.undo.undo_s", { s: undoing }) : t("files.undo.nothing_to_undo"), icon: "undo", key: "Ctrl+Z", disabled: !undoing, action: () => undo() },
      { label: redoing ? t("files.undo.redo_s", { s: redoing }) : t("files.undo.nothing_to_redo"), icon: "redo", key: "Ctrl+Y", disabled: !redoing, action: () => redo() },
      "-",
      { label: t("files.common.select_all"), key: "Ctrl+A", action: () => pane.selectAll() },
      { label: t("files.common.invert_selection"), key: "Ctrl+Shift+I", action: () => pane.invertSelection() },
      { label: t("files.select.select_pattern_menu"), icon: "filter", key: "+", action: () => selectByPattern(pane, "add") },
      { label: t("files.select.deselect_pattern_menu"), key: "−", action: () => selectByPattern(pane, "remove") },
      { label: t("files.select.select_differences"), icon: "split", key: "Ctrl+Shift+D", action: () => this.startDifferences() },
      this.isSplit() && { label: (this.current.lock ? "✓ " : "") + t("files.tabs.lock_navigation"), icon: "lock", key: "Ctrl+Shift+L", action: () => this.toggleLock() },
      { label: t("files.sync.sync_folders_menu"), icon: "refresh", action: () => this.startSync() },
      this.clipboard && !isReadOnly(pane) && { label: t("files.common.paste"), icon: "paste", key: "Ctrl+V", action: () => this.paste(pane) },
      this.clipboard && !isReadOnly(pane) && { label: t("files.common.paste_verification"), icon: "shield", key: "Ctrl+Shift+V", action: () => this.paste(pane, pane.path, true) },
      "-",
      { title: t("files.menus.sort") },
      ...[["name", "files.common.name"], ["size", "files.common.size"], ["mtime", "files.common.modified"], ["kind", "files.common.type"]].map(([k, l]) => ({
        label: t(l) + (pane.sort.key === k ? (pane.sort.dir > 0 ? "  ▲" : "  ▼") : ""),
        action: () => pane.setSort(k),
      })),
      { label: (prefs.foldersFirst ? "✓ " : "") + t("files.common.folders_first"), action: () => save({ foldersFirst: !prefs.foldersFirst }) },
      ...(pane.view === "list" ? ["-", ...this.groupItems(pane), "-"] : []),
      { label: t("files.dupes.find_duplicates"), icon: "copy", action: () => this.startDuplicates(pane) },
      { label: t("files.find.advanced_search_menu"), icon: "search", key: "Ctrl+Alt+F", action: () => this.advancedSearch(pane) },
      "-",
      { label: (prefs.sidebar ? "✓ " : "") + t("files.common.sidebar"), icon: "sidebar", key: "Ctrl+B", action: () => this.toggleSidebar() },
      !isBackupTop(pane.path) && { label: t("files.menus.compute_folder_sizes"), icon: "drive", action: () => this.computeSizes(pane, pane.visible) },
      pane.path !== "/" && !pane.archive && !isRemote(pane.path) && !isBackupTop(pane.path) && { label: t("files.common.space_analysis"), icon: "pie", action: () => this.analyseSpace(pane.path) },
      pane.path !== "/" && { label: fav ? t("files.common.remove_favorites") : t("files.common.add_favorites"), icon: "star", key: "Ctrl+D", action: () => this.toggleFavorite(pane.path) },
      "-",
      { label: t("files.menus.keyboard_shortcuts"), icon: "keyboard", key: "?", action: () => openSettings("keys") },
      { label: t("files.common.settings"), icon: "settings", key: "Ctrl+,", action: () => openSettings() },
    ]);
  },

  /** The list header's menu: the columns shown, their widths, and how this folder's items are grouped. */
  columnsMenu(x, y, pane) {
    const c = prefs.columns;
    const toggle = (k) => save({ columns: { ...c, [k]: !c[k] } });
    const col = (k, label) => ({ label: (c[k] ? "✓ " : "") + t(label), action: () => toggle(k) });
    openMenu(x, y, [
      { title: t("files.common.columns") },
      col("mode", "files.common.permissions"),
      col("owner", "files.pane.owner"),
      col("size", "files.common.size"),
      col("mtime", "files.common.modified"),
      col("btime", "files.pane.created"),
      col("atime", "files.pane.accessed"),
      col("res", "files.pane.resolution"),
      col("dur", "files.pane.duration"),
      col("git", "files.pane.git"),
      col("kind", "files.common.type"),
      "-",
      { label: t("files.common.reset_widths"), disabled: !Object.keys(prefs.colWidths || {}).length, action: () => save({ colWidths: {} }) },
      ...(pane ? ["-", ...this.groupItems(pane)] : []),
    ]);
  },

  /** "Group by" for the folder of `pane` (details view): none, type, date, size, initial. */
  groupItems(pane) {
    const now = pane.groupKey();
    return [
      { title: t("files.pane.group_by") },
      ...[
        ["", "files.pane.group_none"],
        ["type", "files.pane.group_type"],
        ["date", "files.pane.group_date"],
        ["size", "files.pane.group_size"],
        ["initial", "files.pane.group_initial"],
      ].map(([k, l]) => ({ label: (now === k ? "✓ " : "") + t(l), action: () => pane.setGroup(k) })),
    ];
  },
};
