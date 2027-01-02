// The settings of a shared folder (description, permissions) live on the
// rynas Shares page, with the permission matrix and the explained effective
// permission: the context menus open it at the right share and tab.
//
// The permissions of files and folders: anyone looks, administrators change them in the
// apps' folders (rynas-files/src/perms.rs; the rule is ryfile's).

import { navigate } from "./host.js";
import { api } from "./api.js";
import { t, count } from "./i18n.js";
import { int, esc, baseName } from "./format.js";
import { svg } from "./icons.js";
import { dialog, errorToast } from "./ui.js";
import * as transfers from "./transfers.js";
import { recordPerms } from "./undo.js";

// tabs of the share editor (crates/rynas-ui/src/pages/shares.rs)
const TAB = { general: 0, permissions: 3 };

const editor = (share, tab) => navigate(`/shares?edit=${encodeURIComponent(share.name)}&tab=${TAB[tab]}`);

/** The permissions of a shared folder: the Permissions tab of its editor. */
export function sharePermissions(share) {
  editor(share, "permissions");
}

/** The description of a shared folder: the General tab of its editor. */
export function shareDescription(share) {
  editor(share, "general");
}

const ROWS = [["owner", 6], ["group", 3], ["others", 0]];
const COLS = [["read", 4], ["write", 2], ["execute", 1]];
const STICKY = 0o1000;
// why they are not changed here, as the NAS says it
const WHY = {
  share: "files.perms.why.share", read_only: "files.perms.why.read_only", app_root: "files.perms.why.app_root",
  no_modes: "files.perms.why.no_modes", kernel: "files.perms.why.kernel",
};

/** The permissions window of `list` (entries of a pane). */
export async function permsDialog(app, list) {
  const paths = list.map((e) => e.path);
  let info;
  try {
    info = await api.perms(paths);
  } catch (e) {
    return errorToast(e);
  }
  const fixed = !!info.why;
  const links = info.links === info.count;
  const dirs = info.dirs > 0;
  const change = { mask: 0, bits: 0 };
  // on, off, or null when the items differ
  const state = (bit) => (change.mask & bit ? !!(change.bits & bit) : info.all & bit ? true : info.any & bit ? null : false);
  const who = { owner: t("files.pane.owner"), group: t(info.acl ? "files.perms.group_mask" : "files.perms.group"), others: t("files.perms.others") };
  const what = { read: t("files.perms.read"), write: t("files.perms.write"), execute: t(dirs ? "files.perms.execute_enter" : "files.perms.execute") };
  const box = (bit, label) => `<input type="checkbox" data-bit="${bit}" aria-label="${esc(label)}"${fixed || links ? " disabled" : ""}>`;
  const account = (cls, label, id, name, all) => `
    <label class="field"><span>${esc(label)}</span>
      <input type="text" class="${cls}" list="perms-${cls}" value="${esc(name ?? "")}" placeholder="${id == null ? esc(t("files.perms.mixed")) : ""}" spellcheck="false" autocomplete="off"${fixed ? " disabled" : ""}>
      ${fixed ? "" : `<datalist id="perms-${cls}">${all.map(([n, x]) => `<option value="${esc(x)}">${int(n)}</option>`).join("")}</datalist>`}</label>`;
  const share = info.why === "share" ? app.shares.find((s) => "/" + s.name === "/" + paths[0].split("/")[1]) : null;
  const toShare = share && !share.home && share.volume && !app.removableShare("/" + share.name);
  const dlg = dialog(
    `<form method="dialog">
      <div class="dlg-head"><div class="dlg-icon">${svg("shield")}</div><h2>${esc(t("files.common.permissions"))}</h2></div>
      <div class="dlg-body">
        <div class="perms-what" title="${esc(paths.join("\n"))}">${esc(list.length === 1 ? baseName(paths[0]) : count(list.length, "files.common.count.items", int))}</div>
        ${fixed ? `<p class="perms-why">${esc(t(WHY[info.why] || WHY.read_only))}</p>` : links ? `<p>${esc(t("files.perms.links"))}</p>` : ""}
        <table class="perms-grid"><thead><tr><td></td>${COLS.map(([c]) => `<th scope="col">${esc(what[c])}</th>`).join("")}</tr></thead>
        <tbody>${ROWS.map(([r, shift]) => `<tr><th scope="row">${esc(who[r])}</th>${COLS.map(([c, b]) => `<td><label>${box(b << shift, `${who[r]}: ${what[c]}`)}</label></td>`).join("")}</tr>`).join("")}</tbody></table>
        ${info.acl ? `<p class="hint">${esc(t("files.perms.acl"))}</p>` : ""}
        <label class="perms-octal"><span>${esc(t("files.perms.octal"))}</span><input type="text" class="input octal" inputmode="numeric" maxlength="3" placeholder="—" autocomplete="off"${fixed || links ? " disabled" : ""}></label>
        ${dirs ? `<label class="check">${box(STICKY, t("files.perms.sticky"))} <span>${esc(t("files.perms.sticky"))}</span></label>` : ""}
        <div class="perms-who">${account("uid", who.owner, info.uid, info.owner, info.users || [])}${account("gid", t("files.perms.group"), info.gid, info.group, info.groups || [])}</div>
        ${fixed ? "" : `<div class="hint">${esc(t("files.perms.account_hint"))}</div>`}
        ${dirs && !fixed ? `<label class="check"><input type="checkbox" class="deep"> <span>${esc(t("files.perms.deep"))}</span></label><div class="hint deep-hint" hidden>${esc(t("files.perms.deep_hint", { n: int(info.undo_max) }))}</div>` : ""}
        <div class="hint err" role="alert"></div>
      </div>
      <div class="dlg-foot">${toShare ? `<div class="left"><button type="button" class="btn to-share">${svg("shield")} ${esc(t("files.perms.share_settings"))}</button></div>` : ""}<button type="button" class="btn cancel">${esc(t(fixed ? "files.common.close" : "files.common.cancel"))}</button>${fixed ? "" : `<button class="btn primary apply">${esc(t("files.perms.apply"))}</button>`}</div>
    </form>`,
    { cls: "perms-dlg" },
  );
  const q = (s) => dlg.querySelector(s);
  const octal = q(".octal");
  const boxes = [...dlg.querySelectorAll("[data-bit]")];
  const bits = Array.from({ length: 9 }, (_, i) => 1 << i);

  /** The id in an account's field: undefined as it was, null for a name nobody has. */
  const idIn = (cls, was, name, all) => {
    const v = q("." + cls).value.trim();
    if (!v || v === name) return undefined;
    const found = all.find(([, x]) => x === v)?.[0] ?? (/^\d{1,10}$/.test(v) && Number(v) < 0xffffffff ? Number(v) : null);
    return found === was ? undefined : found;
  };
  const wanted = () => {
    const uid = idIn("uid", info.uid, info.owner, info.users || []);
    const gid = idIn("gid", info.gid, info.group, info.groups || []);
    return { ...change, ...(uid !== undefined && { uid }), ...(gid !== undefined && { gid }), deep: !!q(".deep")?.checked };
  };
  const draw = (typing) => {
    for (const b of boxes) {
      const s = state(+b.dataset.bit);
      b.checked = s === true;
      b.indeterminate = s === null;
      b.title = s === null ? t("files.perms.mixed") : b.ariaLabel;
      b.classList.toggle("touched", !!(change.mask & +b.dataset.bit));
    }
    if (!typing) octal.value = links || bits.some((b) => state(b) === null) ? "" : bits.reduce((n, b) => n | (state(b) ? b : 0), 0).toString(8).padStart(3, "0");
    if (fixed) return;
    const c = wanted();
    const bad = c.uid === null ? q(".uid") : c.gid === null ? q(".gid") : null;
    q(".err").textContent = bad ? t("files.perms.no_account", { n: bad.value.trim() }) : "";
    q(".apply").disabled = !!bad || !(c.mask || c.uid !== undefined || c.gid !== undefined);
    if (q(".deep-hint")) q(".deep-hint").hidden = !c.deep;
  };
  for (const b of boxes)
    b.onchange = () => {
      const bit = +b.dataset.bit;
      const on = state(bit) !== true;
      change.mask |= bit;
      change.bits = (change.bits & ~bit) | (on ? bit : 0);
      draw();
    };
  octal.oninput = () => {
    octal.value = octal.value.replace(/[^0-7]/g, "");
    if (octal.value.length === 3) {
      change.mask |= 0o777;
      change.bits = (change.bits & ~0o777) | parseInt(octal.value, 8);
    }
    draw(true);
  };
  octal.onblur = () => draw();
  for (const c of ["uid", "gid"]) q("." + c).oninput = () => draw();
  if (q(".deep")) q(".deep").onchange = () => draw();
  q(".cancel").onclick = () => dlg.close();
  if (toShare)
    q(".to-share").onclick = () => {
      dlg.close();
      sharePermissions(share);
    };
  q("form").onsubmit = async (e) => {
    e.preventDefault();
    if (fixed || q(".apply").disabled) return;
    const c = wanted();
    dlg.close();
    recordPerms(await transfers.start({ op: "perms", sources: paths, perms: c }), paths, c);
  };
  draw();
}
