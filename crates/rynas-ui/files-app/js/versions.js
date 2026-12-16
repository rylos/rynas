// File history: the versions of a file or folder kept by the NAS backup jobs and by the
// snapshots of its shared folder (rynasd decides what the user may see and restore, never
// this code; docs/backup/plan.md "B6 (part 3) API"). Each version can be downloaded,
// restored next to the item or over it, two of a text file compared, and an
// administrator opens a backup's folder on the Backup page.

import { api, url, call } from "./api.js";
import { t, count } from "./i18n.js";
import { esc, int, size, dateTime, baseName, parentOf } from "./format.js";
import { svg } from "./icons.js";
import { dialog, toast, errorToast, confirmBox } from "./ui.js";
import { mount, navigate } from "./host.js";
import { isRemote } from "./conns.js";
import { atBackups } from "./backups.js";

/** Whether the versions of `entry` can be asked for at all (files and folders of a shared folder). */
export function hasVersions(entry, pane) {
  const p = entry?.path || "";
  return !entry.share && !pane.archive && !isRemote(p) && !atBackups(p) && !p.startsWith("/@") && p.split("/").filter(Boolean).length >= 2;
}

const ref = (v) => (v === "current" ? "current" : v.source === "backup" ? `backup:${v.job}:${v.version}` : `snapshot:${v.version}`);
const sourceLabel = (v) => (v.source === "backup" ? t("files.versions.backup_x", { x: v.job }) : t("files.versions.snapshot_x", { x: v.job }));

/** Polls a restore's task until it ends: true when it succeeded. */
async function waitTask(id) {
  for (;;) {
    await new Promise((r) => setTimeout(r, 1000));
    const task = await call("versions/task", { params: { id } });
    if (task.status === "ok") return true;
    if (task.status === "error" || task.status === "cancelled") throw new Error(task.error || t("files.versions.restore_failed"));
  }
}

/** The versions panel of `entry` (a file or folder). */
export function openVersions(app, entry) {
  const dlg = dialog(
    `<div class="dlg-head"><div class="dlg-icon">${svg("clock")}</div><h2>${esc(t("files.versions.versions_of_x", { x: entry.name || baseName(entry.path) }))}</h2></div>
    <div class="dlg-body ver">
      <div class="ver-status hint" role="status">${esc(t("files.versions.looking"))}</div>
      <div class="ver-problems"></div>
      <div class="ver-list" role="list"></div>
    </div>
    <div class="dlg-foot"><span class="ver-sel hint"></span><span style="flex:1"></span>
      <button type="button" class="btn v-close">${esc(t("files.common.close"))}</button>
      <button type="button" class="btn primary v-diff" hidden disabled>${esc(t("files.versions.compare"))}</button></div>`,
    { wide: true, cls: "versions-dlg" },
  );
  const q = (s) => dlg.querySelector(s);
  q(".v-close").onclick = () => dlg.close();
  const picked = [];
  let data = null;

  const updateFoot = () => {
    if (!data || data.dir) return;
    q(".v-diff").hidden = false;
    q(".v-diff").disabled = picked.length === 0;
    q(".ver-sel").textContent = picked.length === 1 ? t("files.versions.compare_with_current") : picked.length === 2 ? t("files.versions.compare_two") : t("files.versions.pick_to_compare");
  };

  const render = () => {
    const list = q(".ver-list");
    const vs = data.versions;
    q(".ver-status").textContent = vs.length
      ? count(vs.length, "files.versions.count.versions", int)
      : data.jobs.length
        ? t("files.versions.none_found")
        : t("files.versions.not_covered");
    q(".ver-problems").innerHTML = data.problems.map((p) => `<div class="ver-problem">${svg("alert")}<span>${esc(p.job)}: ${esc(p.message)}</span></div>`).join("");
    list.innerHTML = vs
      .map((v, i) => {
        const mark = v.same_as_current ? t("files.versions.same_as_now") : v.changed ? t("files.versions.changed") : t("files.versions.unchanged");
        const markCls = v.same_as_current ? "same" : v.changed ? "changed" : "unchanged";
        return `<div class="ver-row" role="listitem" data-i="${i}">
          ${data.dir ? "" : `<input type="checkbox" class="ver-pick" aria-label="${esc(t("files.versions.select_to_compare"))}">`}
          <div class="ver-info">
            <div class="ver-when">${esc(dateTime(Math.floor(v.time_ms / 1000)))} <span class="ver-mark ${markCls}">${esc(mark)}</span></div>
            <div class="ver-meta hint">${esc(sourceLabel(v))}${v.dir ? "" : " · " + esc(size(v.size))}${v.mtime_ms ? " · " + esc(t("files.versions.modified_x", { x: dateTime(Math.floor(v.mtime_ms / 1000)) })) : ""}</div>
          </div>
          <div class="ver-actions">
            ${v.dir && (!data.backup_path || v.source !== "backup") ? "" : `<button type="button" class="btn small" data-act="download" title="${esc(v.dir ? t("files.menus.download_zip") : t("files.common.download"))}">${svg("download")}<span>${esc(t("files.common.download"))}</span></button>`}
            <button type="button" class="btn small" data-act="copy" title="${esc(t("files.versions.restore_next_to_hint"))}">${svg("copy")}<span>${esc(t("files.versions.restore_copy"))}</span></button>
            <button type="button" class="btn small danger" data-act="overwrite" title="${esc(t("files.versions.restore_over_hint"))}">${svg("undo")}<span>${esc(t("files.versions.restore_over"))}</span></button>
            ${data.backup_path && v.source === "backup" ? `<button type="button" class="btn small" data-act="open" title="${esc(t("files.versions.open_in_backup_hint"))}">${svg("external")}<span>${esc(t("files.versions.open_in_backup"))}</span></button>` : ""}
          </div>
        </div>`;
      })
      .join("");
    list.querySelectorAll(".ver-row").forEach((row) => {
      const v = vs[+row.dataset.i];
      row.querySelectorAll("[data-act]").forEach((b) => (b.onclick = () => act(b.dataset.act, v)));
      const box = row.querySelector(".ver-pick");
      if (box)
        box.onchange = () => {
          const at = picked.indexOf(v);
          if (box.checked && at < 0) {
            picked.push(v);
            // two at most: the oldest pick goes
            if (picked.length > 2) {
              const gone = picked.shift();
              const r = list.querySelector(`.ver-row[data-i="${vs.indexOf(gone)}"] .ver-pick`);
              if (r) r.checked = false;
            }
          } else if (!box.checked && at >= 0) picked.splice(at, 1);
          updateFoot();
        };
    });
    updateFoot();
  };

  const act = async (what, v) => {
    if (what === "download") {
      const a = document.createElement("a");
      a.href = url("versions/download", { path: entry.path, source: v.source, job: v.job, version: v.version });
      a.download = "";
      mount(a);
      a.click();
      a.remove();
      if (v.dir) toast(t("files.actions.download_started_zip_archive"), { timeout: 2500 });
      return;
    }
    if (what === "open") {
      dlg.close();
      // the folder that holds the item, in the version, on the Backup page
      const folder = data.dir ? data.backup_path : parentOf(data.backup_path);
      navigate(`/backup?job=${encodeURIComponent(v.job)}&snapshot=${encodeURIComponent(v.version)}&path=${encodeURIComponent(folder)}`);
      return;
    }
    const overwrite = what === "overwrite";
    if (overwrite) {
      const ok = await confirmBox({
        title: t("files.versions.restore_over_title"),
        message: esc(t("files.versions.restore_over_message", { x: entry.name || baseName(entry.path), d: dateTime(Math.floor(v.time_ms / 1000)) })),
        ok: t("files.versions.restore_over"),
        danger: true,
      });
      if (!ok) return;
    }
    try {
      const r = await call("versions/restore", { body: { path: entry.path, source: v.source, job: v.job, version: v.version, mode: overwrite ? "overwrite" : "next_to", confirm: overwrite } });
      toast(t("files.versions.restoring"), { timeout: 2000 });
      await waitTask(r.task_id);
      toast(overwrite ? t("files.versions.restored_over") : t("files.versions.restored_next_to"), { kind: "success" });
      app.refreshFolders([parentOf(entry.path)]);
    } catch (e) {
      errorToast(e);
    }
  };

  q(".v-diff").onclick = () => {
    if (!picked.length) return;
    // older first: the diff reads as "what changed since"
    const sides = picked.length === 1 ? [picked[0], "current"] : [...picked].sort((a, b) => a.time_ms - b.time_ms);
    showDiff(entry, sides[0], sides[1]);
  };

  api
    .versions(entry.path)
    .then((d) => {
      data = d;
      if (dlg.open) render();
    })
    .catch((e) => {
      q(".ver-status").textContent = e?.message || String(e);
      q(".ver-status").classList.add("err");
    });
}

const sideName = (v) => (v === "current" ? t("files.versions.now") : `${dateTime(Math.floor(v.time_ms / 1000))} (${sourceLabel(v)})`);

/**
 * "Compare" in Backups: a backup's file (`snapshot` of `job`, from `time_ms`) with the item
 * now (`live`: its path in the shared folders).
 */
export function compareBackup(live, name, job, snapshot, time_ms) {
  return showDiff({ path: live, name }, { source: "backup", job, version: snapshot, time_ms }, "current");
}

/** The comparison of two versions (or one and the item now) of a text file. */
async function showDiff(entry, a, b) {
  const dlg = dialog(
    `<div class="dlg-head"><div class="dlg-icon">${svg("split")}</div><h2>${esc(t("files.versions.compare_x", { x: entry.name || baseName(entry.path) }))}</h2></div>
    <div class="dlg-body ver-diff-body">
      <div class="ver-sides hint"><div><b>−</b> ${esc(sideName(a))}</div><div><b>+</b> ${esc(sideName(b))}</div></div>
      <div class="ver-diff-status hint" role="status">${esc(t("files.versions.comparing"))}</div>
      <pre class="ver-diff" hidden></pre>
    </div>
    <div class="dlg-foot"><button type="button" class="btn v-close">${esc(t("files.common.close"))}</button></div>`,
    { wide: true, cls: "versions-dlg" },
  );
  const q = (s) => dlg.querySelector(s);
  q(".v-close").onclick = () => dlg.close();
  try {
    const d = await api.versionsDiff(entry.path, ref(a), ref(b));
    const st = q(".ver-diff-status");
    const sides = `${size(d.a.size)} / ${size(d.b.size)}`;
    const hashes = d.a.sha256 && d.b.sha256 ? `<div class="ver-hash">SHA-256 −${esc(d.a.sha256)}</div><div class="ver-hash">SHA-256 +${esc(d.b.sha256)}</div>` : "";
    if (d.same) st.innerHTML = esc(t("files.versions.identical")) + hashes;
    else if (d.too_large) st.textContent = t("files.versions.too_large", { s: sides, max: size(1048576) });
    else if (d.binary) st.innerHTML = esc(t("files.versions.files_differ", { s: sides })) + hashes;
    else {
      st.textContent = d.approximate ? t("files.versions.approximate") : "";
      const pre = q(".ver-diff");
      pre.innerHTML = d.unified
        .split("\n")
        .map((l) => {
          const c = l.startsWith("@@") ? "h" : l.startsWith("+") && !l.startsWith("+++") ? "a" : l.startsWith("-") && !l.startsWith("---") ? "d" : "";
          return `<span class="${c}">${esc(l)}</span>`;
        })
        .join("\n");
      pre.hidden = false;
    }
  } catch (e) {
    q(".ver-diff-status").textContent = e?.message || String(e);
    q(".ver-diff-status").classList.add("err");
  }
}
