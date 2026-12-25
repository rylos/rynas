// Renaming many items at once (F2 on a selection): a name made of pieces
// ([N] the old name, [C] a counter, [D] the date…), a find and replace, a
// case, with every new name shown before anything changes.

import { api } from "./api.js";
import { t, count, errText } from "./i18n.js";
import { esc, int, baseName, parentOf, joinPath, isDirLike, noDate } from "./format.js";
import { svg } from "./icons.js";
import { dialog, toast, errorToast, promptBox } from "./ui.js";
import { prefs, save } from "./prefs.js";
import { isRemote } from "./conns.js";
import { renameFolderIcons } from "./iconpick.js";
import { changed as appChanged } from "./appdata.js";
import { recordRename } from "./undo.js";

const DEFAULTS = { name: "[N]", ext: "[E]", find: "", repl: "", regex: false, matchCase: false, kase: "keep", start: 1, step: 1, digits: 2 };
// the options last used, offered again
let last = { ...DEFAULTS };
// rows of the preview drawn at most
const PREVIEW = 500;
// items one folder renames at once at most (the NAS's own limit, fsops::MAX_RENAMES)
const MAX_BATCH = 10000;
// files whose tags one dialog asks for at most (the NAS's own limit, api::MAX_MEDIA_TAGS)
const MAX_MEDIA = 2000;

// the presets that come with the app: [key of their name, what they change]
export const BUILTIN_PRESETS = [
  ["files.rename.pre_photo_date", { name: "[exif_date] [exif_time]" }],
  ["files.rename.pre_photo_folder", { name: "[P] [C]", digits: 3 }],
  ["files.rename.pre_music", { name: "[track] - [title]" }],
  ["files.rename.pre_date_front", { name: "[D] [N]" }],
  ["files.rename.pre_number_front", { name: "[C] [N]" }],
  ["files.rename.pre_spaces_underscores", { find: " ", repl: "_" }],
  ["files.rename.pre_underscores_spaces", { find: "_", repl: " " }],
  ["files.rename.pre_no_parentheses", { find: "\\s*\\([^)]*\\)", repl: "", regex: true }],
  ["files.rename.pre_lowercase", { kase: "lower" }],
  ["files.rename.pre_initial_caps", { kase: "title" }],
];
// the tokens read from inside the files (photos' EXIF, songs' tags), asked of the NAS
const MEDIA_TOKENS = /\[(exif_date|exif_time|camera|width|height|artist|album|title|track)\]/gi;
// names a token or a file's tag may not bring in
const unsafe = (v) => String(v ?? "").replace(/[/\0]/g, "-").replace(/[\r\n\t]/g, " ").trim();

const pad = (n, d) => String(n).padStart(d, "0");
const bytes = (s) => new TextEncoder().encode(s).length;

/**
 * `name` as HTML with what differs from `other` marked: the common start and end plain, the
 * part in between in `<del>` (the old name) or `<ins>` (the new one), or a small `.gap` mark
 * where the other name has text this one has not. Everything escaped: names are user data.
 */
export function marked(name, other, tag) {
  if (name === other) return esc(name);
  const [a, b] = [[...name], [...other]];
  let pre = 0;
  while (pre < a.length && pre < b.length && a[pre] === b[pre]) pre++;
  let suf = 0;
  while (suf < a.length - pre && suf < b.length - pre && a[a.length - 1 - suf] === b[b.length - 1 - suf]) suf++;
  const mid = a.slice(pre, a.length - suf).join("");
  const part = mid ? `<${tag}>${esc(mid)}</${tag}>` : `<span class="gap" aria-hidden="true"></span>`;
  return esc(a.slice(0, pre).join("")) + part + esc(a.slice(a.length - suf).join(""));
}

/** [stem, extension] of an item's name; a folder or a dot file has no extension. */
function splitName(e) {
  const i = e.name.lastIndexOf(".");
  if (isDirLike(e) || i <= 0) return [e.name, ""];
  return [e.name.slice(0, i), e.name.slice(i + 1)];
}

/** Fills a mask: [N] name, [E] extension, [C] counter, [D] date, [T] time, [P] folder; [N2-5] characters 2 to 5. */
function fill(mask, e, i, o) {
  const [stem, ext] = splitName(e);
  const d = new Date((e.mtime || 0) * 1000);
  // a date past what a Date holds (damaged on the disk) is left empty, as a missing token
  const lost = !!e.mtime && noDate(e.mtime);
  const date = lost ? "" : `${d.getFullYear()}-${pad(d.getMonth() + 1, 2)}-${pad(d.getDate(), 2)}`;
  const hour = lost ? "" : `${pad(d.getHours(), 2)}.${pad(d.getMinutes(), 2)}.${pad(d.getSeconds(), 2)}`;
  const m = o.media?.get(e.path) || {};
  // "2026-05-03 14:22:10": the date taken, else the file's own date as [D] and [T] write it; any
  // other token the file does not have is left empty
  const [day, time] = (m.taken || "").split(" ");
  mask = mask.replace(MEDIA_TOKENS, (all, k) => {
    k = k.toLowerCase();
    if (k === "exif_date") return day || date;
    if (k === "exif_time") return time ? time.replaceAll(":", ".") : hour;
    if (k === "track") return m.track ? pad(m.track, 2) : "";
    return unsafe(m[k]);
  });
  return mask.replace(/\[(N|E|C|D|T|P)(\d+)?(?:-(\d+))?\]/gi, (all, k, a, b) => {
    k = k.toUpperCase();
    let v;
    if (k === "N") v = stem;
    else if (k === "E") v = ext;
    else if (k === "C") v = pad(o.start + i * o.step, o.digits);
    else if (k === "D") v = date;
    else if (k === "T") v = hour;
    else v = baseName(parentOf(e.path));
    if (a && (k === "N" || k === "E" || k === "P")) v = [...v].slice(Math.max(0, +a - 1), b ? +b : +a).join("");
    return v;
  });
}

function changeCase(s, kase) {
  if (kase === "lower") return s.toLowerCase();
  if (kase === "upper") return s.toUpperCase();
  if (kase === "title") return s.toLowerCase().replace(/(^|[\s._\-([])(\p{L})/gu, (m, sep, c) => sep + c.toUpperCase());
  return s;
}

/** Each item's new name with the options `o`; throws on a broken regular expression. */
export function newNames(list, o) {
  let re = null;
  if (o.find) re = new RegExp(o.regex ? o.find : o.find.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"), o.matchCase ? "g" : "gi");
  return list.map((e, i) => {
    const stem = fill(o.name, e, i, o);
    const ext = isDirLike(e) ? "" : fill(o.ext, e, i, o);
    let name = ext ? `${stem}.${ext}` : stem;
    // plain text is put in as it is: "$&" and "$1" mean something in a regular expression only
    if (re) name = o.regex ? name.replace(re, o.repl) : name.replace(re, () => o.repl);
    // Title Case is for the name, never the extension (".Txt"); lower and upper case both
    const dot = name.lastIndexOf(".");
    if (o.kase === "title" && !isDirLike(e) && dot > 0) return (changeCase(name.slice(0, dot), o.kase) + name.slice(dot)).trim();
    return changeCase(name, o.kase).trim();
  });
}

/**
 * Renames [old path, new name] pairs: on the NAS one request per folder,
 * swaps and shifts included; on a remote server one by one. Resolves the
 * pairs done and the errors ("name: reason").
 */
export async function renameMany(pairs, { shallowFirst = false } = {}) {
  const done = [];
  const errors = [];
  const recovered = [];
  const byDir = new Map();
  for (const [path, name] of pairs) {
    const dir = parentOf(path);
    if (!byDir.has(dir)) byDir.set(dir, []);
    byDir.get(dir).push([path, name]);
  }
  // the deepest folders first, so a folder renamed with things inside it does not move them
  // away first; an undo (shallowFirst) the other way round, a folder takes its name back first
  const depth = (p) => p.split("/").length;
  const dirs = [...byDir].sort(([a], [b]) => (shallowFirst ? depth(a) - depth(b) : depth(b) - depth(a)));
  for (const [dir, list] of dirs) {
    if (isRemote(dir)) {
      for (const [path, name] of list) {
        try {
          await api.rename(path, name);
          done.push([path, name]);
        } catch (err) {
          errors.push(`${baseName(path)}: ${err.message}`);
        }
      }
      continue;
    }
    try {
      let answer = null;
      await api.renames(dir, list.map(([p, n]) => [baseName(p), n]), (line) => {
        if (line.results) answer = line;
      });
      if (!answer) throw new Error(t("files.pane.incomplete_answer"));
      for (const r of answer.results) {
        // a failed item that could not go back under its own name says where it is
        const where = r.kept_as ? ` (${t("files.rename.kept_as_n", { n: r.kept_as })})` : "";
        if (r.error) errors.push(`${r.from}: ${errText(r.code) || r.error}${where}`);
        else done.push([joinPath(dir, r.from), r.to]);
      }
      // items an earlier interrupted batch had left hidden, put back
      for (const r of answer.recovered || []) if (r.name && r.name !== r.parked) recovered.push(r.name);
    } catch (err) {
      errors.push(err.message);
    }
  }
  renameFolderIcons(done);
  for (const [path] of done) appChanged(path);
  if (recovered.length) toast(t("files.rename.recovered_n", { n: recovered.slice(0, 3).join(", ") + (recovered.length > 3 ? "…" : "") }), { timeout: 8000 });
  return { done, errors };
}

/** The batch rename dialog for `list`, items of `pane`. */
export function batchRename(app, pane, list) {
  const tokens = [
    ["[N]", "files.rename.tok_name"], ["[N1-3]", "files.rename.tok_chars"], ["[E]", "files.rename.tok_ext"], ["[C]", "files.rename.tok_counter"],
    ["[D]", "files.rename.tok_date"], ["[T]", "files.rename.tok_time"], ["[P]", "files.rename.tok_folder"],
  ];
  const mediaTokens = [
    ["[exif_date]", "files.rename.tok_exif_date"], ["[exif_time]", "files.rename.tok_exif_time"], ["[camera]", "files.rename.tok_camera"],
    ["[width]", "files.rename.tok_width"], ["[height]", "files.rename.tok_height"], ["[artist]", "files.rename.tok_artist"],
    ["[album]", "files.rename.tok_album"], ["[title]", "files.rename.tok_title"], ["[track]", "files.rename.tok_track"],
  ];
  const chip = ([k, l]) => `<button type="button" class="chip-btn" data-k="${k}" title="${esc(t(l))}" aria-label="${esc(`${k} ${t(l)}`)}">${k}</button>`;
  const labelled = (key, cls) => `<label class="field"><span>${esc(t(key))}<em class="sp-hint" aria-live="polite"></em></span><input type="text" class="${cls}" spellcheck="false" autocomplete="off"></label>`;
  const dlg = dialog(
    `
    <form method="dialog">
      <div class="dlg-head"><div class="dlg-icon">${svg("rename")}</div><h2>${esc(t("files.rename.rename_n", { n: count(list.length, "files.common.count.items", int) }))}</h2></div>
      <div class="dlg-body ren">
        <div class="ren-presets">
          <label class="field inline"><span>${esc(t("files.rename.preset"))}</span><select class="input r-preset"></select></label>
          <button type="button" class="btn small r-save">${esc(t("files.rename.save_preset"))}</button>
          <button type="button" class="btn small r-del" hidden>${esc(t("files.rename.delete_preset"))}</button>
        </div>
        <div class="ren-grid">
          ${labelled("files.common.name", "r-name")}
          ${labelled("files.rename.extension", "r-ext")}
        </div>
        <div class="ren-tokens">${tokens.map(chip).join("")}</div>
        <div class="ren-tokens media">${mediaTokens.map(chip).join("")}</div>
        <div class="ren-grid">
          ${labelled("files.rename.find", "r-find")}
          ${labelled("files.rename.replace_with", "r-repl")}
        </div>
        <div class="hint r-groups" hidden>${esc(t("files.rename.regex_groups"))}</div>
        <div class="ren-row">
          <label class="check"><input type="checkbox" class="r-regex"> ${esc(t("files.select.regex"))}</label>
          <label class="check"><input type="checkbox" class="r-mcase"> ${esc(t("files.rename.match_case"))}</label>
        </div>
        <div class="ren-row">
          <label class="field inline"><span>${esc(t("files.rename.case"))}</span><select class="input r-case">
            <option value="keep">${esc(t("files.rename.case_keep"))}</option><option value="lower">${esc(t("files.rename.case_lower"))}</option><option value="upper">${esc(t("files.rename.case_upper"))}</option><option value="title">${esc(t("files.rename.case_title"))}</option></select></label>
          <label class="field inline"><span>${esc(t("files.rename.counter_from"))}</span><input type="number" class="input r-start" min="0"></label>
          <label class="field inline"><span>${esc(t("files.rename.step"))}</span><input type="number" class="input r-step" min="1"></label>
          <label class="field inline"><span>${esc(t("files.rename.digits"))}</span><input type="number" class="input r-digits" min="1" max="9"></label>
        </div>
        <div class="ren-head"><span>${esc(t("files.rename.before"))}</span><span></span><span>${esc(t("files.rename.after"))}</span></div>
        <div class="ren-list"></div>
        <div class="hint ren-sum" role="status"></div>
      </div>
      <div class="dlg-foot"><button type="button" class="btn r-reset">${esc(t("files.rename.reset"))}</button><span style="flex:1"></span><button type="button" class="btn cancel">${esc(t("files.common.cancel"))}</button><button class="btn primary">${esc(t("files.common.rename"))}</button></div>
    </form>`,
    { wide: true, cls: "rename-dlg" },
  );
  const q = (s) => dlg.querySelector(s);
  const fields = {
    name: q(".r-name"), ext: q(".r-ext"), find: q(".r-find"), repl: q(".r-repl"), regex: q(".r-regex"), matchCase: q(".r-mcase"),
    kase: q(".r-case"), start: q(".r-start"), step: q(".r-step"), digits: q(".r-digits"),
  };
  const put = (o) => {
    for (const [k, el] of Object.entries(fields)) {
      if (el.type === "checkbox") el.checked = !!o[k];
      else el.value = o[k];
    }
  };
  const read = () => {
    const o = {};
    for (const [k, el] of Object.entries(fields)) o[k] = el.type === "checkbox" ? el.checked : el.type === "number" ? Math.max(0, Math.floor(+el.value) || 0) : el.value;
    o.step = o.step || 1;
    o.digits = Math.min(9, Math.max(1, o.digits || 1));
    return o;
  };
  put(last);
  // a field holding only spaces looks empty: its label says how many
  const spaceHints = () => {
    for (const el of [fields.name, fields.ext, fields.find, fields.repl]) {
      const n = el.value.length;
      el.closest(".field").querySelector(".sp-hint").textContent = n && !el.value.trim() ? ` · ${count(n, "files.rename.count.spaces", int)}` : "";
    }
    q(".r-groups").hidden = !fields.regex.checked;
  };
  // presets: the app's own, then the user's (kept with the preferences)
  const presetSel = q(".r-preset");
  const userPresets = () => (Array.isArray(prefs.renamePresets) ? prefs.renamePresets : []);
  const fillPresets = (chosen = "") => {
    presetSel.innerHTML =
      `<option value="">—</option><optgroup label="${esc(t("files.rename.builtin_presets"))}">${BUILTIN_PRESETS.map(([k], i) => `<option value="b${i}">${esc(t(k))}</option>`).join("")}</optgroup>` +
      (userPresets().length ? `<optgroup label="${esc(t("files.rename.my_presets"))}">${userPresets().map((p, i) => `<option value="u${i}">${esc(p.name)}</option>`).join("")}</optgroup>` : "");
    presetSel.value = chosen;
    q(".r-del").hidden = !chosen.startsWith("u");
  };
  fillPresets();
  presetSel.onchange = () => {
    const v = presetSel.value;
    q(".r-del").hidden = !v.startsWith("u");
    if (!v) return;
    const o = v.startsWith("b") ? BUILTIN_PRESETS[+v.slice(1)][1] : userPresets()[+v.slice(1)]?.o;
    put({ ...DEFAULTS, ...o });
    update();
  };
  q(".r-save").onclick = async () => {
    const name = await promptBox({ title: t("files.rename.save_preset"), label: t("files.rename.preset_name"), ok: t("files.common.save"), validate: (v) => (v.trim() ? "" : t("files.rename.preset_name_needed")) });
    if (!name?.trim()) return;
    const o = read();
    delete o.media;
    const list = userPresets().filter((p) => p.name !== name.trim());
    list.push({ name: name.trim(), o });
    list.sort((a, b) => a.name.localeCompare(b.name));
    save({ renamePresets: list });
    fillPresets(`u${list.findIndex((p) => p.name === name.trim())}`);
  };
  q(".r-del").onclick = () => {
    const i = +presetSel.value.slice(1);
    save({ renamePresets: userPresets().filter((_, k) => k !== i) });
    fillPresets();
  };
  // what the photos and songs say about themselves, asked once when a token needs it
  const media = new Map();
  let mediaState = "";
  const wantMedia = () => {
    if (mediaState) return;
    const o = read();
    MEDIA_TOKENS.lastIndex = 0;
    const uses = MEDIA_TOKENS.test(o.name + o.ext);
    MEDIA_TOKENS.lastIndex = 0;
    if (!uses) return;
    const files = list.filter((e) => !isDirLike(e) && !isRemote(e.path)).slice(0, MAX_MEDIA);
    if (!files.length) return;
    mediaState = "loading";
    api
      .mediaTags(files.map((e) => e.path))
      .then((r) => {
        (r.tags || []).forEach((tg, i) => tg && media.set(files[i].path, tg));
        mediaState = r.partial || files.length < list.filter((e) => !isDirLike(e)).length ? "partial" : "done";
      })
      .catch((err) => {
        mediaState = "failed";
        errorToast(err);
      })
      .finally(() => dlg.open && update());
  };
  // the token chips write into the name or the extension field last focused
  let focused = fields.name;
  for (const el of [fields.name, fields.ext]) el.addEventListener("focus", () => (focused = el));
  const listEl = q(".ren-list");
  const sum = q(".ren-sum");
  const ok = q(".btn.primary");
  let plan = [];
  const update = () => {
    let names;
    sum.classList.remove("err");
    spaceHints();
    wantMedia();
    try {
      names = newNames(list, { ...read(), media });
    } catch {
      sum.textContent = t("files.select.invalid_regex");
      sum.classList.add("err");
      listEl.innerHTML = "";
      ok.disabled = true;
      return;
    }
    // what a new name may clash with: another new name, or a name that stays in its folder
    const olds = new Set(list.map((e) => e.path));
    const staying = new Set(pane.visible.filter((e) => !olds.has(e.path)).map((e) => e.path));
    const tally = new Map();
    names.forEach((n, i) => {
      const k = joinPath(parentOf(list[i].path), n);
      tally.set(k, (tally.get(k) || 0) + 1);
    });
    plan = list.map((e, i) => {
      const n = names[i];
      const k = joinPath(parentOf(e.path), n);
      let problem = "";
      if (!n || n === "." || n === ".." || n.includes("/") || n.includes("\0")) problem = t("files.rename.invalid_name");
      else if (bytes(n) > 255) problem = t("files.rename.too_long");
      else if (tally.get(k) > 1) problem = t("files.rename.duplicate");
      else if (n !== e.name && staying.has(k)) problem = t("files.rename.exists");
      // a remote server renames one by one: a name another item still has is taken
      else if (isRemote(e.path) && n !== e.name && olds.has(k)) problem = t("files.rename.remote_swap");
      return { e, name: n, problem, same: n === e.name };
    });
    const shown = plan.slice(0, PREVIEW);
    // items of several folders (opened in place): each says which folder it is in
    const spread = new Set(list.map((e) => parentOf(e.path))).size > 1;
    const relDir = (e) => (parentOf(e.path) === pane.path ? "." : parentOf(e.path).slice(pane.path === "/" ? 1 : pane.path.length + 1));
    const where = (e) => (spread ? `<span class="ren-dir">${esc(relDir(e))}/</span>` : "");
    listEl.innerHTML =
      shown
        .map(
          (p) =>
            `<div class="ren-item ${p.problem ? "bad" : p.same ? "same" : ""}"><span title="${esc(p.e.path)}">${where(p.e)}${marked(p.e.name, p.name, "del")}</span><span>→</span><span title="${esc(p.problem ? `${p.name} · ${p.problem}` : p.name)}">${marked(p.name, p.e.name, "ins")}${p.problem ? ` <em>${esc(p.problem)}</em>` : ""}</span></div>`,
        )
        .join("") +
      (plan.length > shown.length ? `<div class="ren-item same"><span>… ${esc(t("files.common.n_more", { n: int(plan.length - shown.length) }))}</span></div>` : "");
    // one folder renames up to MAX_BATCH items at once
    const perDir = new Map();
    for (const e of list) perDir.set(parentOf(e.path), (perDir.get(parentOf(e.path)) || 0) + 1);
    if ([...perDir.values()].some((n) => n > MAX_BATCH)) {
      sum.textContent = t("files.rename.too_many_n", { n: int(MAX_BATCH) });
      sum.classList.add("err");
      ok.disabled = true;
      return;
    }
    const bad = plan.filter((p) => p.problem).length;
    const changing = plan.filter((p) => !p.same && !p.problem).length;
    sum.textContent = bad ? t("files.rename.n_to_fix", { n: int(bad) }) : changing ? count(changing, "files.rename.count.changes", int) : t("files.rename.nothing_changes");
    if (mediaState === "loading") sum.textContent += ` · ${t("files.rename.reading_tags")}`;
    else if (mediaState === "partial") sum.textContent += ` · ${t("files.rename.tags_partial")}`;
    if (bad) sum.classList.add("err");
    ok.disabled = !!bad || !changing || mediaState === "loading";
  };
  dlg.querySelectorAll(".ren-tokens button").forEach(
    (b) =>
      (b.onclick = () => {
        const el = focused;
        const [a, z] = [el.selectionStart ?? el.value.length, el.selectionEnd ?? el.value.length];
        el.value = el.value.slice(0, a) + b.dataset.k + el.value.slice(z);
        el.focus();
        el.setSelectionRange(a + b.dataset.k.length, a + b.dataset.k.length);
        update();
      }),
  );
  dlg.querySelectorAll("input, select:not(.r-preset)").forEach((el) =>
    el.addEventListener("input", () => {
      // changed by hand: no longer the preset shown
      fillPresets();
      update();
    }),
  );
  q(".r-reset").onclick = () => {
    put(DEFAULTS);
    update();
  };
  q(".cancel").onclick = () => dlg.close();
  update();
  fields.name.focus();
  fields.name.select();
  q("form").onsubmit = async (ev) => {
    ev.preventDefault();
    if (ok.disabled) return;
    last = read();
    ok.disabled = true;
    const pairs = plan.filter((p) => !p.same).map((p) => [p.e.path, p.name]);
    const { done, errors } = await renameMany(pairs);
    dlg.close();
    if (done.length) recordRename(done, t("files.rename.rename_n", { n: count(done.length, "files.common.count.items", int) }));
    app.renamedPaths(done);
    app.refreshFolders([...new Set(pairs.map(([p]) => parentOf(p)))]);
    if (pane.search) pane.reload();
    if (errors.length) errorToast(new Error(t("files.rename.n_not_renamed", { n: int(errors.length), e: errors.slice(0, 3).join("; ") + (errors.length > 3 ? "…" : "") })));
    else toast(count(done.length, "files.rename.count.renamed", int));
  };
}
