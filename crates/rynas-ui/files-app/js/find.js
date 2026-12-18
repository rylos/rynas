// The advanced search (Ctrl+Alt+F): below the pane's folder, by name (words, wildcards or a
// regular expression), text inside files, size, date, type, with folders skipped; searches
// can be saved with the preferences. The NAS walks (the `find` route, bounded in time and
// hits); the results show in the pane like a search's.

import { t } from "./i18n.js";
import { esc, baseName } from "./format.js";
import { svg } from "./icons.js";
import { dialog, promptBox } from "./ui.js";
import { prefs, save } from "./prefs.js";

// the form as it was last searched, offered again
let last = null;
const BLANK = { name: "", mode: "words", text: "", maxMb: 10, min: "", max: "", unit: 2, from: "", to: "", type: "any", skip: "" };
const TYPES = [
  ["any", "files.find.type_any"], ["file", "files.find.type_files"], ["dir", "files.find.type_folders"], ["image", "files.find.type_images"],
  ["video", "files.find.type_videos"], ["audio", "files.find.type_audio"], ["doc", "files.find.type_documents"], ["archive", "files.find.type_archives"],
];

/** The `find` route's parameters of the form's values `f`, or null when nothing is asked. */
export function specOf(f) {
  const k = prefs.binarySizes ? 1024 : 1000;
  const bytes = (v) => (String(v).trim() === "" || !(+v >= 0) ? undefined : Math.round(+v * k ** f.unit));
  // a day as the browser's local midnight; "to" is the whole of its day
  const day = (v, end) => {
    if (!v) return undefined;
    const [y, m, d] = v.split("-").map(Number);
    return Math.floor(new Date(y, m - 1, d + (end ? 1 : 0)).getTime() / 1000) - (end ? 1 : 0);
  };
  const s = {
    name: f.name.trim() || undefined,
    mode: f.name.trim() ? f.mode : undefined,
    text: f.text || undefined,
    max_mb: f.text ? Math.max(1, Math.min(1024, Math.floor(+f.maxMb) || 10)) : undefined,
    min: bytes(f.min),
    max: bytes(f.max),
    after: day(f.from, false),
    before: day(f.to, true),
    type: f.type !== "any" ? f.type : undefined,
    skip: f.skip.split(/[,\n]/).map((x) => x.trim()).filter(Boolean).join("\n") || undefined,
  };
  for (const key of Object.keys(s)) if (s[key] === undefined) delete s[key];
  return Object.keys(s).some((key) => key !== "mode" && key !== "max_mb" && key !== "skip") ? s : null;
}

/** The advanced search dialog for `pane`'s folder. */
export function openFind(pane) {
  const units = prefs.binarySizes ? ["files.fmt.unit.kib", "files.fmt.unit.mib", "files.fmt.unit.gib"] : ["files.fmt.unit.kb", "files.fmt.unit.mb", "files.fmt.unit.gb"];
  const dlg = dialog(
    `
    <form method="dialog">
      <div class="dlg-head"><div class="dlg-icon">${svg("search")}</div><h2>${esc(t("files.find.advanced_search"))}</h2></div>
      <div class="dlg-body find">
        <p class="hint find-where">${esc(t("files.find.below_p", { p: baseName(pane.path) || pane.path }))}</p>
        <div class="find-saved">
          <label class="field inline"><span>${esc(t("files.find.saved_searches"))}</span><select class="input f-saved"></select></label>
          <button type="button" class="btn small f-save">${esc(t("files.find.save_search"))}</button>
          <button type="button" class="btn small f-del" hidden>${esc(t("files.find.delete_search"))}</button>
        </div>
        <div class="find-row">
          <label class="field grow"><span>${esc(t("files.common.name"))}</span><input type="text" class="f-name" spellcheck="false" autocomplete="off"></label>
          <label class="field"><span>${esc(t("files.find.match_by"))}</span><select class="input f-mode">
            <option value="words">${esc(t("files.find.mode_words"))}</option><option value="glob">${esc(t("files.find.mode_glob"))}</option><option value="regex">${esc(t("files.select.regex"))}</option></select></label>
        </div>
        <div class="hint err f-err" role="status"></div>
        <div class="find-row">
          <label class="field grow"><span>${esc(t("files.find.text_inside"))}</span><input type="text" class="f-text" spellcheck="false" autocomplete="off"></label>
          <label class="field"><span>${esc(t("files.find.max_file_mb"))}</span><input type="number" class="input f-maxmb" min="1" max="1024"></label>
        </div>
        <div class="find-row">
          <label class="field"><span>${esc(t("files.find.size_from"))}</span><input type="number" class="input f-min" min="0" step="any"></label>
          <label class="field"><span>${esc(t("files.find.size_to"))}</span><input type="number" class="input f-max" min="0" step="any"></label>
          <label class="field"><span>${esc(t("files.find.unit"))}</span><select class="input f-unit">${units.map((u, i) => `<option value="${i + 1}">${esc(t(u))}</option>`).join("")}</select></label>
        </div>
        <div class="find-row">
          <label class="field"><span>${esc(t("files.find.modified_from"))}</span><input type="date" class="input f-from"></label>
          <label class="field"><span>${esc(t("files.find.modified_to"))}</span><input type="date" class="input f-to"></label>
          <label class="field"><span>${esc(t("files.common.type"))}</span><select class="input f-type">${TYPES.map(([v, k]) => `<option value="${v}">${esc(t(k))}</option>`).join("")}</select></label>
        </div>
        <label class="field"><span>${esc(t("files.find.skip_folders"))}</span><input type="text" class="f-skip" spellcheck="false" autocomplete="off" placeholder="${esc(t("files.find.skip_example"))}"></label>
        <p class="hint">${esc(t("files.find.text_hint"))}</p>
      </div>
      <div class="dlg-foot"><button type="button" class="btn f-clear">${esc(t("files.rename.reset"))}</button><span style="flex:1"></span><button type="button" class="btn cancel">${esc(t("files.common.cancel"))}</button><button class="btn primary">${esc(t("files.find.search"))}</button></div>
    </form>`,
    { wide: true, cls: "find-dlg" },
  );
  const q = (s) => dlg.querySelector(s);
  const fields = {
    name: q(".f-name"), mode: q(".f-mode"), text: q(".f-text"), maxMb: q(".f-maxmb"), min: q(".f-min"), max: q(".f-max"), unit: q(".f-unit"),
    from: q(".f-from"), to: q(".f-to"), type: q(".f-type"), skip: q(".f-skip"),
  };
  const put = (f) => {
    for (const [k, el] of Object.entries(fields)) el.value = f[k] ?? BLANK[k];
  };
  const read = () => {
    const f = {};
    for (const [k, el] of Object.entries(fields)) f[k] = el.value;
    f.unit = +f.unit || 2;
    return f;
  };
  const err = q(".f-err");
  const ok = q(".btn.primary");
  const check = () => {
    err.textContent = "";
    const f = read();
    if (f.mode === "regex" && f.name.trim()) {
      try {
        new RegExp(f.name.trim());
      } catch {
        err.textContent = t("files.select.invalid_regex");
      }
    }
    ok.disabled = !!err.textContent || !specOf(f);
  };
  // saved searches, kept with the preferences
  const savedSel = q(".f-saved");
  const saved = () => (Array.isArray(prefs.savedSearches) ? prefs.savedSearches : []);
  const fillSaved = (chosen = "") => {
    savedSel.innerHTML = `<option value="">—</option>` + saved().map((s, i) => `<option value="${i}">${esc(s.name)}</option>`).join("");
    savedSel.value = chosen;
    q(".f-del").hidden = chosen === "";
    savedSel.disabled = !saved().length;
  };
  fillSaved();
  savedSel.onchange = () => {
    q(".f-del").hidden = savedSel.value === "";
    const s = saved()[+savedSel.value];
    if (savedSel.value !== "" && s) put({ ...BLANK, ...s.f });
    check();
  };
  q(".f-save").onclick = async () => {
    const name = (await promptBox({ title: t("files.find.save_search"), label: t("files.find.search_name"), ok: t("files.common.save"), icon: "search", validate: (v) => (v.trim() ? "" : t("files.rename.preset_name_needed")) }))?.trim();
    if (!name) return;
    const list = saved().filter((s) => s.name !== name);
    list.push({ name, f: read() });
    list.sort((a, b) => a.name.localeCompare(b.name));
    save({ savedSearches: list });
    fillSaved(String(list.findIndex((s) => s.name === name)));
  };
  q(".f-del").onclick = () => {
    const i = +savedSel.value;
    save({ savedSearches: saved().filter((_, k) => k !== i) });
    fillSaved();
    check();
  };
  put(last || BLANK);
  dlg.querySelectorAll("input, select:not(.f-saved)").forEach((el) => el.addEventListener("input", check));
  q(".f-clear").onclick = () => {
    put(BLANK);
    fillSaved();
    check();
  };
  q(".cancel").onclick = () => dlg.close();
  check();
  fields.name.focus();
  fields.name.select();
  q("form").onsubmit = (ev) => {
    ev.preventDefault();
    const f = read();
    const spec = specOf(f);
    if (ok.disabled || !spec) return;
    last = f;
    dlg.close();
    pane.runAdvanced(spec);
  };
}
