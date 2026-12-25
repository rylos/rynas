// Color labels, tags, rating and comment of files and folders (point 4 of the ryfile port):
// kept on the NAS in user extended attributes as KDE keeps them (user.xdg.tags,
// user.baloo.rating, user.xdg.comment; a color label is a tag named after its color), read
// by the listing, written by the `marks` route. Methods of App (main.js) in markMethods.

import { api } from "./api.js";
import { t, count, errText } from "./i18n.js";
import { esc, int, parentOf, baseName } from "./format.js";
import { svg } from "./icons.js";
import { dialog, toast, errorToast } from "./ui.js";
import { isRemote } from "./conns.js";
import { isReadOnly } from "./backups.js";
import { atVersions } from "./nasbackups.js";

/** The color labels by their tag, in the order of Ctrl+Alt+1…7. */
export const LABELS = "Red Orange Yellow Green Blue Purple Grey".split(" ");

/** The label a tag stands for (its index in LABELS), or -1. */
export function labelOf(tag) {
  const l = tag.toLowerCase();
  return LABELS.findIndex((x) => x.toLowerCase() === l);
}

// the labels' names in the interface's language, in the order of LABELS
const LABEL_TEXT = {
  0: "files.iconpick.red",
  1: "files.marks.label_orange",
  2: "files.iconpick.yellow",
  3: "files.iconpick.green",
  4: "files.marks.label_blue",
  5: "files.marks.label_purple",
  6: "files.iconpick.gray",
};

/** A label's name in the interface's language. */
export function labelName(i) {
  return t(LABEL_TEXT[i]);
}

/** The dots of the color labels and the chips of the other tags, after a name. */
export function marksHTML(e, chips = true) {
  const tags = e.marks?.tags;
  if (!tags?.length) return "";
  const labels = tags.map(labelOf).filter((i) => i >= 0);
  const others = tags.filter((x) => labelOf(x) < 0);
  const dots = labels.map((i) => `<i class="lbl-dot lbl-${i}"></i>`).join("");
  const title = esc(tags.map((x) => (labelOf(x) >= 0 ? labelName(labelOf(x)) : x)).join(", "));
  const shown = chips ? others.slice(0, 2).map((x) => `<span class="tag-chip">${esc(x)}</span>`).join("") + (others.length > 2 ? `<span class="tag-chip more">+${others.length - 2}</span>` : "") : "";
  return `<span class="marks" title="${title}">${dots}${shown}</span>`;
}

/** The rating as five stars (two points each). */
export function starsHTML(rating, cls = "") {
  let out = "";
  for (let i = 1; i <= 5; i++) out += `<span class="star${rating >= i * 2 ? " on" : rating >= i * 2 - 1 ? " half" : ""}" data-v="${i * 2}">${svg("star")}</span>`;
  return `<span class="stars ${cls}">${out}</span>`;
}

export const markMethods = {
  /** Whether these items of the pane can have marks: files and folders of the NAS one may change. */
  markable(pane, list) {
    return (
      !!list.length &&
      pane.path !== "/" &&
      !isRemote(pane.path) &&
      !pane.archive &&
      !isReadOnly(pane) &&
      !atVersions(pane.path) &&
      list.every((e) => !e.share && (e.kind === "f" || e.kind === "d"))
    );
  },

  /**
   * Writes a change ({tags, add, remove, labels_off, rating, comment}) on the items, one
   * request for each folder they are in; the items shown take the new marks at once.
   */
  async setMarks(pane, list, change) {
    if (!this.markable(pane, list)) return false;
    const byDir = new Map();
    for (const e of list) {
      const dir = parentOf(e.path);
      if (!byDir.has(dir)) byDir.set(dir, []);
      byDir.get(dir).push(e);
    }
    let unsupported = false;
    let stopped = false;
    let failed = null;
    let nFailed = 0;
    for (const [dir, items] of byDir) {
      let r;
      try {
        r = await api.marks(dir, { names: items.map((e) => baseName(e.path)), ...change });
      } catch (err) {
        // the folders before it have their marks already: they show below
        errorToast(err);
        stopped = true;
        break;
      }
      for (const res of r.results || []) {
        const path = dir.replace(/\/$/, "") + "/" + res.name;
        if (res.error) {
          nFailed++;
          unsupported ||= !!res.unsupported;
          failed ||= errText(res.code) || res.error;
          continue;
        }
        this.updateMarks(path, res.marks);
      }
    }
    for (const p of this.allPanes()) {
      p.refilter();
      p.render();
    }
    if (unsupported) toast(t("files.marks.not_supported"), { kind: "error", timeout: 6500 });
    else if (failed) toast(nFailed > 1 ? `${failed} (${count(nFailed, "files.common.count.items", int)})` : failed, { kind: "error", timeout: 6500 });
    return !failed && !stopped;
  },

  /** The marks of an item, wherever a pane shows it. */
  updateMarks(path, marks) {
    const empty = !marks || (!marks.tags?.length && !marks.rating && !marks.comment);
    for (const p of this.allPanes()) {
      for (const src of [p.entries, p.search?.results, ...(p.tree ? [...p.tree.values()] : [])]) {
        if (!Array.isArray(src)) continue;
        for (const e of src) {
          if (e.path !== path) continue;
          if (empty) delete e.marks;
          else e.marks = marks;
        }
      }
    }
  },

  /** Ctrl+Alt+1…7: the label on the items (in place of another one), or off when all have it. */
  toggleLabel(pane, i) {
    const list = pane.targets();
    if (!this.markable(pane, list)) return;
    const tag = LABELS[i];
    const all = list.every((e) => (e.marks?.tags || []).some((x) => labelOf(x) === i));
    this.setMarks(pane, list, all ? { remove: [tag] } : { labels_off: true, add: [tag] });
  },

  /** Ctrl+Alt+0: no color label. */
  clearLabels(pane) {
    const list = pane.targets();
    if (this.markable(pane, list)) this.setMarks(pane, list, { labels_off: true });
  },

  /**
   * The dialog of the marks of the items: label, tags, rating, comment. With several items,
   * what they share is shown and only what is changed is written.
   */
  marksDialog(pane, list = pane.targets()) {
    if (!this.markable(pane, list)) return;
    const tagsOf = (e) => e.marks?.tags || [];
    const label0 = (e) => tagsOf(e).map(labelOf).find((i) => i >= 0) ?? -1;
    const same = (f) => list.every((e) => f(e) === f(list[0]));
    const startLabel = same(label0) ? label0(list[0]) : null;
    let label = startLabel;
    const plain = (e) => tagsOf(e).filter((x) => labelOf(x) < 0);
    // the tags every item has; with several items, tags only some have stay as they are
    let tags = plain(list[0]).filter((x) => list.every((e) => plain(e).some((y) => y.toLowerCase() === x.toLowerCase())));
    const startTags = [...tags];
    let rating = same((e) => e.marks?.rating || 0) ? list[0].marks?.rating || 0 : null;
    const comment = same((e) => e.marks?.comment || "") ? list[0].marks?.comment || "" : null;
    const title = list.length > 1 ? count(list.length, "files.common.count.items_selected", int) : list[0].name;
    const dlg = dialog(`
      <form method="dialog" class="marks-form">
        <div class="dlg-head"><div class="dlg-icon">${svg("tag")}</div><h2>${t("files.marks.title")}</h2></div>
        <div class="dlg-body">
          <p class="hint marks-for">${esc(title)}</p>
          <div class="field"><span>${t("files.marks.color_label")}</span><div class="lbl-pick" role="radiogroup">
            <button type="button" class="lbl-sw none" data-i="-1" title="${t("files.marks.no_label")} (Ctrl+Alt+0)" aria-label="${t("files.marks.no_label")}">${svg("x")}</button>
            ${LABELS.map((_, i) => `<button type="button" class="lbl-sw lbl-${i}" data-i="${i}" title="${esc(labelName(i))} (Ctrl+Alt+${i + 1})" aria-label="${esc(labelName(i))}"></button>`).join("")}
          </div></div>
          <div class="field"><span>${t("files.marks.tags")}</span><div class="tag-edit"><span class="tag-list"></span><input type="text" class="tag-new" spellcheck="false" autocomplete="off" placeholder="${t("files.marks.add_tag")}"></div></div>
          <div class="field"><span>${t("files.marks.rating")}</span><div class="rating-pick">${starsHTML(rating || 0, "edit")}<button type="button" class="btn small rating-clear">${t("files.marks.no_rating")}</button></div></div>
          <label class="field"><span>${t("files.marks.comment")}</span><textarea class="input marks-comment" rows="3" spellcheck="false" placeholder="${comment === null ? esc(t("files.marks.different_values")) : ""}">${esc(comment || "")}</textarea></label>
        </div>
        <div class="dlg-foot"><button type="button" class="btn cancel">${t("files.common.cancel")}</button><button class="btn primary">${t("files.common.save")}</button></div>
      </form>`);
    const q = (s) => dlg.querySelector(s);
    const paintLabel = () => dlg.querySelectorAll(".lbl-sw").forEach((b) => b.setAttribute("aria-pressed", String(label !== null && +b.dataset.i === label)));
    const paintTags = () => {
      q(".tag-list").innerHTML = tags.map((x, k) => `<span class="tag-chip">${esc(x)}<button type="button" data-k="${k}" aria-label="${t("files.marks.remove_tag")}">${svg("x")}</button></span>`).join("");
      q(".tag-list").querySelectorAll("button").forEach((b) => (b.onclick = () => {
        tags.splice(+b.dataset.k, 1);
        paintTags();
      }));
    };
    const paintStars = () => q(".rating-pick .stars").querySelectorAll(".star").forEach((s) => {
      const v = +s.dataset.v;
      s.classList.toggle("on", rating !== null && rating >= v);
      s.classList.toggle("half", rating !== null && rating === v - 1);
    });
    dlg.querySelectorAll(".lbl-sw").forEach((b) => (b.onclick = () => {
      label = +b.dataset.i;
      paintLabel();
    }));
    q(".rating-pick .stars").querySelectorAll(".star").forEach((s) => (s.onclick = () => {
      const v = +s.dataset.v;
      rating = rating === v ? v - 2 : v;
      paintStars();
    }));
    q(".rating-clear").onclick = () => {
      rating = 0;
      paintStars();
    };
    const input = q(".tag-new");
    const addTyped = () => {
      for (const x of input.value.split(",").map((v) => v.trim()).filter(Boolean)) if (!tags.some((y) => y.toLowerCase() === x.toLowerCase()) && labelOf(x) < 0) tags.push(x);
      input.value = "";
      paintTags();
    };
    input.onkeydown = (e) => {
      if (e.key === "Enter" || e.key === ",") {
        if (!input.value.trim()) return;
        e.preventDefault();
        addTyped();
      } else if (e.key === "Backspace" && !input.value && tags.length) {
        tags.pop();
        paintTags();
      }
    };
    paintLabel();
    paintTags();
    paintStars();
    q(".cancel").onclick = () => dlg.close();
    q("form").onsubmit = () => {
      addTyped();
      const change = {};
      const lower = (v) => v.map((x) => x.toLowerCase());
      const add = tags.filter((x) => !lower(startTags).includes(x.toLowerCase()));
      const remove = startTags.filter((x) => !lower(tags).includes(x.toLowerCase()));
      // untouched, it is not written: an item can have more labels than the one shown
      if (label !== startLabel) {
        change.labels_off = true;
        if (label >= 0) add.push(LABELS[label]);
      }
      if (add.length) change.add = add;
      if (remove.length) change.remove = remove;
      if (rating !== null) change.rating = rating;
      const c = q(".marks-comment").value;
      if (comment !== null ? c.trim() !== comment : c.trim()) change.comment = c;
      if (Object.keys(change).length) this.setMarks(pane, list, change);
    };
    input.focus();
  },
};
