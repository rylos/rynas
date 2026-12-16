// Drag and drop: items of the page moved or copied onto folders, files
// from the computer uploaded. Methods of App (main.js).

import { t } from "./i18n.js";
import { archiveOf, readOnlyToast } from "./archive.js";
import { $, h, openMenu, errorToast } from "./ui.js";
import { transferPlan } from "./actions.js";
import { upload, fromDataTransfer } from "./uploads.js";
import { connected } from "./host.js";
import { changed as appChanged } from "./appdata.js";
import { atBackups, backupsToast } from "./backups.js";
import { atVersions, versionsToast } from "./nasbackups.js";

/** How long a drag rests on a folder before it opens, and each step of its blink. */
const SPRING_MS = 700;
const SPRING_BLINK_MS = 75;
// the spring armed now (one at a time): a drag that ends anywhere stops it
let disarmSpring = null;

// what letting go would do, at the bottom of the pane under the pointer (one at a time)
let hint = null;
const HINTS = { copy: "files.dnd.copy_to_x", move: "files.dnd.move_to_x", extract: "files.menus.extract_x", ask: "files.dnd.choose_for_x", restore: "files.nasbackups.restore_to_x" };

const shareOf = (path) => path.split("/").filter(Boolean)[0] || "";

export const dndMethods = {
  /**
   * Makes `el` take drops: items of this page (move or copy) and files
   * from the computer (upload). `dest(ev)` gives the folder, `hot(ev)` the
   * element to light up.
   */
  makeDropTarget(el, dest, hot, spring) {
    let lit = null;
    const light = (on, ev) => {
      lit?.classList.remove("drop");
      lit = on ? (hot ? hot(ev) : el) : null;
      lit?.classList.add("drop");
    };
    // spring-loaded folders: held over a folder for a moment while dragging, the folder
    // blinks and opens, so the drop can go deeper
    let springFor = null;
    let springTimer = 0;
    let blinking = false;
    const unspring = () => {
      clearTimeout(springTimer);
      springFor = null;
      blinking = false;
    };
    const springs = (d) => {
      if (!spring || d === spring.here()) return false;
      if (d.split("/").includes("#recycle") || archiveOf(d)) return false;
      const dragged = this.dragPaths || [];
      // not onto the items dragged, nor back into the folder they come from
      return !dragged.some((p) => p === d || d.startsWith(p + "/") || p.slice(0, p.lastIndexOf("/")) === d);
    };
    const armSpring = (d) => {
      if (d === springFor) return;
      unspring();
      if (disarmSpring !== unspring) disarmSpring?.();
      disarmSpring = unspring;
      springFor = d;
      if (!springs(d)) return;
      springTimer = setTimeout(() => {
        const node = lit;
        blinking = true;
        let n = 0;
        const blink = () => {
          node?.classList.toggle("drop", n % 2 === 1);
          if (++n <= 4) springTimer = setTimeout(blink, SPRING_BLINK_MS);
          else {
            blinking = false;
            light(false);
            springFor = null;
            spring.open(d);
          }
        };
        blink();
      }, SPRING_MS);
    };
    el.addEventListener("dragover", (ev) => {
      const types = ev.dataTransfer.types;
      if (types.includes("application/x-rynas-files-tab")) return;
      const internal = types.includes("application/x-rynas-files");
      const files = types.includes("Files");
      if (!internal && !files) return;
      const d = dest(ev);
      if (!d) {
        light(false);
        unspring();
        return this.dropSays(null);
      }
      ev.preventDefault();
      ev.stopPropagation();
      if (internal) {
        const { op, effect } = this.dropPlan(ev, d);
        ev.dataTransfer.dropEffect = effect;
        this.dropSays(op, d, el);
      } else {
        ev.dataTransfer.dropEffect = "copy";
        this.dropSays(archiveOf(d) || atBackups(d) || atVersions(d) ? null : "upload", d);
      }
      if (!blinking) light(true, ev);
      armSpring(d);
    });
    el.addEventListener("dragleave", (ev) => {
      if (!el.contains(ev.relatedTarget)) {
        light(false);
        unspring();
        this.dropSays(null);
      }
    });
    el.addEventListener("drop", async (ev) => {
      unspring();
      light(false);
      this.dropSays(null);
      this.dragPaths = null;
      const d = dest(ev);
      if (!d) return;
      ev.preventDefault();
      ev.stopPropagation();
      const raw = ev.dataTransfer.getData("application/x-rynas-files");
      if (raw) {
        const { paths } = JSON.parse(raw);
        const op = this.dropOp(ev, d, paths);
        if (op === "ask") return this.dropMenu(ev, paths, d);
        this.transfer(op, paths, d);
      } else if (ev.dataTransfer.types.includes("Files")) {
        if (archiveOf(d)) return readOnlyToast();
        if (atBackups(d)) return backupsToast();
        if (atVersions(d)) return versionsToast();
        let items;
        try {
          items = await fromDataTransfer(ev.dataTransfer);
        } catch (e) {
          // a file or a folder the browser could not read
          return errorToast(e);
        }
        upload(d, items, () => {
          this.refreshFolders([d]);
          appChanged(d);
        });
      }
    });
  },

  /** Like Windows: within one shared folder a drop moves, across shares it copies; Ctrl copies, Shift moves, Alt asks. Out of a snapshot it always copies. */
  dropOp(ev, dest, paths) {
    if (ev.dataTransfer?.types.includes("application/x-rynas-files-fixed")) return "copy";
    if (ev.altKey) return "ask";
    if (ev.ctrlKey) return "copy";
    if (ev.shiftKey) return "move";
    const from = paths ? shareOf(paths[0]) : null;
    return from && from !== shareOf(dest) ? "copy" : "move";
  },

  /**
   * What letting go over `dest` would do now: `op` for the words ("ask" opens the menu, null
   * says nothing), `effect` for the pointer. A drop that is refused keeps its pointer, or the
   * browser would not deliver it and nobody would tell why.
   */
  dropPlan(ev, dest) {
    const paths = this.dragPaths;
    const op = this.dropOp(ev, dest, paths);
    // dragged from another window: what it holds is hidden until the drop
    if (!paths) return { op: null, effect: op === "copy" ? "copy" : "move" };
    const plan = transferPlan(op === "ask" ? "copy" : op, paths, dest);
    if (!plan.op) return { op: null, effect: !plan.why ? "none" : op === "copy" ? "copy" : "move" };
    if (op === "ask") return { op, effect: "move" };
    return { op: plan.op, effect: plan.op === "move" ? "move" : "copy" };
  },

  /** Says what a drop on `dest` would do (dropPlan's `op`, or "upload"), in the pane of `el`, else in the active one; null takes it away. */
  dropSays(op, dest, el) {
    const overlay = $("#drop-overlay");
    overlay.hidden = op !== "upload";
    // as people read it: a phone or a server by its name, never "/:<id>"
    if (op === "upload") $("#drop-target").textContent = this.displayPath(dest);
    if (!HINTS[op]) return hint?.remove();
    hint ||= h(`<div class="drop-hint"></div>`);
    const text = t(HINTS[op], { x: this.pathName(dest) });
    if (hint.textContent !== text) hint.textContent = text;
    const pane = el.closest(".pane") || this.pane.el;
    if (hint.parentNode !== pane) pane.append(hint);
  },

  dropMenu(ev, paths, dest) {
    // out of a backup (or into one, refused anyway by transfer) nothing moves: it is copied
    const fixed = atBackups(dest) || paths.some(atBackups) || paths.some(atVersions);
    openMenu(ev.clientX, ev.clientY, [
      { title: this.pathName(dest) },
      { label: t("files.common.copy_here"), icon: "copy", action: () => this.transfer("copy", paths, dest) },
      !fixed && { label: t("files.common.move_here"), icon: "move", action: () => this.transfer("move", paths, dest) },
      { label: t("files.dnd.copy_here_verification"), icon: "shield", action: () => this.transfer("copy", paths, dest, true) },
      !fixed && { label: t("files.dnd.move_here_verification"), icon: "shield", action: () => this.transfer("move", paths, dest, true) },
      "-",
      { label: t("files.common.cancel"), icon: "close" },
    ]);
  },

  bindGlobalDrop() {
    // only while the Files page shows the app: elsewhere in the shell a drop does nothing
    addEventListener("dragover", (e) => connected() && e.dataTransfer.types.includes("Files") && e.preventDefault());
    // a drag ended (dropped or given up with Escape): no folder opens after it
    addEventListener("dragend", () => {
      this.dragPaths = null;
      disarmSpring?.();
      this.dropSays(null);
    });
    addEventListener("drop", (e) => {
      disarmSpring?.();
      this.dropSays(null);
      // files that missed every target are not opened by the browser; anything else (text
      // dragged into a field, a drop on another page of the shell) is left to its target
      if (connected() && e.dataTransfer?.types.includes("Files")) e.preventDefault();
    });
  },
};
