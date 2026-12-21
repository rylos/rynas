// Video and audio in Quick Look: the browser's own player, with the keys of a
// desktop player (Space/K, M, J/L, Shift+arrows, F, V, #, I), a real full screen of the
// video and the subtitle files beside it (SRT turned into WebVTT here).

import { api } from "./api.js";
import { t, LANG } from "./i18n.js";
import { esc, int, num, shortDuration, codecName, containerName } from "./format.js";
import { svg } from "./icons.js";
import { h } from "./ui.js";

const SUB_EXT = /\.(srt|vtt)$/i;
// the languages tried first, in this order; then a file of the video's very name
const PREFERRED = [["it", "ita"], ["en", "eng"]];
const ISO3 = { ita: "it", eng: "en", fre: "fr", fra: "fr", ger: "de", deu: "de", spa: "es", por: "pt", rus: "ru", chi: "zh", zho: "zh", jpn: "ja", dut: "nl", nld: "nl", pol: "pl" };
// a subtitle file bigger than this is not a subtitle file
const MAX_SUB_BYTES = 8 * 1024 * 1024;

const stem = (name) => name.replace(/\.[^.]*$/, "");

/** The subtitle files beside `video` among `entries` (same folder): `Film.srt`, `Film.it.srt`, `Film.eng.forced.vtt`. */
export function sidecars(video, entries) {
  const dir = video.path.slice(0, video.path.lastIndexOf("/") + 1);
  const base = stem(video.name).toLowerCase();
  const names = typeof Intl.DisplayNames === "function" ? new Intl.DisplayNames([LANG], { type: "language" }) : null;
  const out = [];
  for (const e of entries) {
    if (e.kind === "d" || !SUB_EXT.test(e.name) || e.size > MAX_SUB_BYTES) continue;
    if (e.path && e.path.slice(0, e.path.lastIndexOf("/") + 1) !== dir) continue;
    const s = stem(e.name);
    if (s.toLowerCase() !== base && !s.toLowerCase().startsWith(base + ".")) continue;
    const tags = s.slice(base.length + 1).split(".").filter(Boolean);
    const code = tags.find((x) => /^[a-z]{2,3}(-[a-z]{2,4})?$/i.test(x));
    const lang = code ? ISO3[code.toLowerCase()] || code.toLowerCase() : "";
    let label = "";
    if (lang) {
      try {
        label = names?.of(lang) || "";
      } catch {
        label = "";
      }
      if (!label || label.toLowerCase() === lang) label = code;
    }
    const rest = tags.filter((x) => x !== code).join(" · ");
    label = [label, rest].filter(Boolean).join(" · ") || e.name;
    out.push({ entry: e, lang, label, plain: !tags.length });
  }
  out.sort((a, b) => a.label.localeCompare(b.label));
  return out;
}

/** The subtitle shown at first: Italian, then English, then the one of the video's very name. */
export function preferredSub(subs) {
  for (const codes of PREFERRED) {
    const i = subs.findIndex((s) => codes.includes(s.lang));
    if (i >= 0) return i;
  }
  return subs.findIndex((s) => s.plain);
}

/** SubRip text as WebVTT: comma decimals become dots, `{\an8}` style tags go. */
export function srtToVtt(text) {
  const body = text
    .replace(/^\uFEFF/, "")
    .replace(/\r\n?/g, "\n")
    .replace(/(\d+:\d{2}:\d{2}),(\d{1,3})/g, "$1.$2")
    .replace(/\{\\[^}]*\}/g, "");
  return /^WEBVTT/.test(body) ? body : "WEBVTT\n\n" + body;
}

// UTF-8 when it is, else the single-byte code page most subtitle files of the West use
function decode(buf) {
  try {
    return new TextDecoder("utf-8", { fatal: true }).decode(buf);
  } catch {
    return new TextDecoder("windows-1252").decode(buf);
  }
}

/**
 * The player of `e` in `body`. Returns `{ key(ev) → handled, escape() → handled, destroy() }`.
 * `subs`: the subtitle files beside it (`sidecars`); `fail(why)`: the browser cannot play it.
 */
export function mediaPlayer(body, e, kind, subs, fail, icon) {
  const src = api.view(e.path);
  const video = kind === "video";
  const wrap = h(`<div class="ql-media ${kind}">
    ${video ? `<video src="${src}" controls autoplay playsinline></video>` : `<div class="ql-audio">${icon}<audio src="${src}" controls autoplay></audio></div>`}
    <div class="ql-mtools">
      <button class="icon-btn m-stats" title="${t("files.preview.technical_details")} (I)" aria-pressed="false">${svg("info")}</button>
      <button class="icon-btn m-audio" hidden title="${t("files.preview.audio_track")} (#)">${svg("audioTrack")}</button>
      <button class="icon-btn m-subs" hidden title="${t("files.pane.subtitles")} (V)">${svg("subtitles")}</button>
      ${video ? `<button class="icon-btn m-full" title="${t("files.preview.full_screen")} (F)">${svg("fullscreen")}</button>` : ""}
      <div class="ql-mmenu" role="menu" hidden></div>
    </div>
  </div>`);
  body.append(wrap);
  const el = wrap.querySelector(video ? "video" : "audio");
  el.onerror = () => fail(t("files.preview.browser_cannot_play_format"));
  const menu = wrap.querySelector(".ql-mmenu");
  const subsBtn = wrap.querySelector(".m-subs");
  const audioBtn = wrap.querySelector(".m-audio");
  const blobs = [];
  let current = -1; // the subtitle shown, -1 none
  let alive = true;

  // a subtitle file becomes a <track> the first time it is chosen
  const loaded = new Map();
  const load = async (i) => {
    if (loaded.has(i)) return loaded.get(i);
    const s = subs[i];
    const r = await fetch(api.view(s.entry.path), { credentials: "same-origin" });
    if (!r.ok) throw new Error(r.statusText);
    const text = decode(await r.arrayBuffer());
    const vtt = /\.srt$/i.test(s.entry.name) ? srtToVtt(text) : text;
    const url = URL.createObjectURL(new Blob([vtt], { type: "text/vtt" }));
    blobs.push(url);
    const tr = document.createElement("track");
    tr.kind = "subtitles";
    tr.label = s.label;
    if (s.lang) tr.srclang = s.lang;
    tr.src = url;
    el.append(tr);
    loaded.set(i, tr);
    return tr;
  };
  const setSub = async (i) => {
    current = i;
    for (const tr of el.textTracks) tr.mode = "disabled";
    subsBtn.classList.toggle("on", i >= 0);
    if (i < 0) return;
    try {
      const tr = await load(i);
      if (alive && current === i) tr.track.mode = "showing";
    } catch {
      if (current === i) subsBtn.classList.remove("on");
    }
  };
  const cycleSub = () => subs.length && setSub(current + 1 < subs.length ? current + 1 : -1);

  const tracks = () => (video && el.audioTracks && el.audioTracks.length > 1 ? el.audioTracks : null);
  const audioLabel = (tr, n) => [tr.language && (() => { try { return new Intl.DisplayNames([LANG], { type: "language" }).of(ISO3[tr.language] || tr.language); } catch { return tr.language; } })(), tr.label].filter(Boolean).join(" · ") || t("files.preview.track_n", { n });
  const setAudio = (i) => {
    const list = tracks();
    if (!list) return;
    for (let k = 0; k < list.length; k++) list[k].enabled = k === i;
  };
  const cycleAudio = () => {
    const list = tracks();
    if (!list) return;
    const on = [...list].findIndex((x) => x.enabled);
    setAudio((on + 1) % list.length);
  };

  const openMenu = (which) => {
    if (!menu.hidden && menu.dataset.which === which) return closeMenu();
    menu.dataset.which = which;
    let items;
    if (which === "subs") {
      items = [{ label: t("files.preview.no_subtitles"), on: current < 0, act: () => setSub(-1) }, ...subs.map((s, i) => ({ label: s.label, title: s.entry.name, on: current === i, act: () => setSub(i) }))];
    } else {
      const list = tracks();
      items = list ? [...list].map((x, i) => ({ label: audioLabel(x, i + 1), on: x.enabled, act: () => setAudio(i) })) : [];
    }
    menu.innerHTML = items.map((x, i) => `<button role="menuitemradio" aria-checked="${x.on}" data-i="${i}"${x.title ? ` title="${esc(x.title)}"` : ""}><span class="ck">${x.on ? svg("check") : ""}</span><span class="l">${esc(x.label)}</span></button>`).join("");
    menu.querySelectorAll("button").forEach((b) => (b.onclick = (ev) => {
      ev.stopPropagation();
      items[+b.dataset.i].act();
      closeMenu();
    }));
    menu.hidden = false;
    menu.querySelector('[aria-checked="true"]')?.focus();
  };
  const closeMenu = () => {
    if (menu.hidden) return false;
    menu.hidden = true;
    el.focus();
    return true;
  };
  menu.addEventListener("keydown", (ev) => {
    const items = [...menu.querySelectorAll("button")];
    const at = items.indexOf(ev.target);
    if (ev.key === "ArrowDown" || ev.key === "ArrowUp") {
      items[(at + (ev.key === "ArrowDown" ? 1 : items.length - 1)) % items.length]?.focus();
      ev.preventDefault();
    }
  });
  subsBtn.onclick = (ev) => (ev.stopPropagation(), openMenu("subs"));
  audioBtn.onclick = (ev) => (ev.stopPropagation(), openMenu("audio"));
  wrap.addEventListener("click", (ev) => {
    if (!ev.target.closest(".ql-mmenu")) closeMenu();
  });

  const root = wrap.getRootNode();
  const isFull = () => !!document.fullscreenElement && (root.fullscreenElement === wrap || document.fullscreenElement === wrap);
  const fullscreen = () => {
    if (!video) return;
    if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
    else wrap.requestFullscreen?.().catch(() => {});
  };
  const fullBtn = wrap.querySelector(".m-full");
  if (fullBtn) fullBtn.onclick = (ev) => (ev.stopPropagation(), fullscreen());
  // left full screen a moment ago (by Esc): the same Esc must not close Quick Look too
  let leftFull = 0;
  const onFull = () => {
    wrap.classList.toggle("full", isFull());
    if (!document.fullscreenElement) leftFull = Date.now();
  };
  document.addEventListener("fullscreenchange", onFull);

  if (subs.length) {
    subsBtn.hidden = false;
    const first = preferredSub(subs);
    if (first >= 0) setSub(first);
  }
  el.addEventListener("loadedmetadata", () => {
    if (tracks()) audioBtn.hidden = false;
  });

  // the technical details (ⓘ or I): what the NAS reads of the file, once, and what the
  // player does now, every half second. Whether the browser decodes with the graphics
  // hardware is not something a page can know: not shown.
  const statsBtn = wrap.querySelector(".m-stats");
  let statsTimer = 0;
  let described = null;
  const stopStats = () => {
    clearInterval(statsTimer);
    statsTimer = 0;
    wrap.querySelector(".ql-stats")?.remove();
  };
  const drawStats = (box, info) => {
    const rows = [];
    const add = (label, value) => value && rows.push(`<dt>${esc(label)}</dt><dd>${esc(value)}</dd>`);
    const ext = e.name.includes(".") ? e.name.split(".").pop().toUpperCase() : "";
    add(t("files.preview.container"), [ext, containerName(info.container, ext)].filter(Boolean).join(" · "));
    if (video) {
      const v = info.video || {};
      add(t("files.common.video"), [codecName(v.codec), v.hdr].filter(Boolean).join(" · "));
      const w = el.videoWidth || info.width;
      const hgt = el.videoHeight || info.height;
      add(t("files.pane.resolution"), w && hgt ? `${int(w)} × ${int(hgt)}` : "");
      add(t("files.preview.frame_rate"), v.fps ? t("files.pane.fps", { n: num(v.fps, 2) }) : "");
      const q = el.getVideoPlaybackQuality?.();
      if (q) add(t("files.preview.dropped_frames"), t("files.preview.n_of_total", { n: int(q.droppedVideoFrames), total: int(q.totalVideoFrames) }));
    }
    const a = info.audio;
    if (a) add(t("files.common.audio"), [codecName(a.codec), a.rate && t("files.pane.khz", { n: num(a.rate / 1000, 1) }), a.channels].filter(Boolean).join(" · "));
    if (info.audioTracks > 1) add(t("files.preview.audio_tracks"), int(info.audioTracks));
    if (info.subtitles) add(t("files.pane.subtitles"), int(info.subtitles));
    if (info.bitrate) add(t("files.pane.bitrate"), t("files.pane.kbps", { n: int(info.bitrate) }));
    // how far ahead of the playing point the browser has read
    let ahead = 0;
    for (let i = 0; i < el.buffered.length; i++) {
      if (el.buffered.start(i) <= el.currentTime && el.currentTime <= el.buffered.end(i)) ahead = el.buffered.end(i) - el.currentTime;
    }
    add(t("files.preview.buffered_ahead"), t("files.dur.s", { s: num(ahead, 1) }));
    add(t("files.preview.position"), `${shortDuration(el.currentTime * 1000)} / ${Number.isFinite(el.duration) ? shortDuration(el.duration * 1000) : "—"}`);
    box.innerHTML = `<dl>${rows.join("")}</dl>`;
    // beside the player's tools when there is room, else below them
    const tools = wrap.querySelector(".ql-mtools");
    box.classList.toggle("below", box.offsetWidth + tools.offsetWidth + 24 > wrap.clientWidth);
  };
  const startStats = async () => {
    stopStats();
    const box = h(`<div class="ql-stats" role="status"></div>`);
    wrap.append(box);
    described ??= api.media(e.path).catch(() => ({}));
    const info = (await described) || {};
    if (!alive || !box.isConnected) return;
    drawStats(box, info);
    statsTimer = setInterval(() => (box.isConnected && alive ? drawStats(box, info) : stopStats()), 500);
  };
  const toggleStats = () => {
    const on = !statsBtn.classList.contains("on");
    statsBtn.classList.toggle("on", on);
    statsBtn.setAttribute("aria-pressed", String(on));
    on ? startStats() : stopStats();
  };
  statsBtn.onclick = (ev) => (ev.stopPropagation(), toggleStats());

  const seek = (d) => {
    if (!Number.isFinite(el.duration)) return;
    el.currentTime = Math.max(0, Math.min(el.duration, el.currentTime + d));
  };
  return {
    key(ev) {
      if (ev.ctrlKey || ev.metaKey || ev.altKey) return false;
      const k = ev.key.length === 1 ? ev.key.toLowerCase() : ev.key;
      // the player itself plays and pauses on Space when it has the focus (even if told not to)
      if (k === " " && ev.target === el) return false;
      if (k === " " || k === "k") el.paused ? el.play().catch(() => {}) : el.pause();
      else if (k === "m") el.muted = !el.muted;
      else if (k === "j") seek(-10);
      else if (k === "l") seek(10);
      else if (ev.shiftKey && k === "ArrowLeft") seek(-5);
      else if (ev.shiftKey && k === "ArrowRight") seek(5);
      else if (k === "f" && video) fullscreen();
      else if (k === "v" && subs.length) cycleSub();
      else if (k === "#" && tracks()) cycleAudio();
      else if (k === "i") toggleStats();
      else return false;
      return true;
    },
    // Esc: the menu first, then full screen, only then Quick Look
    escape() {
      if (closeMenu()) return true;
      if (document.fullscreenElement) {
        document.exitFullscreen().catch(() => {});
        return true;
      }
      return Date.now() - leftFull < 400;
    },
    destroy() {
      alive = false;
      stopStats();
      document.removeEventListener("fullscreenchange", onFull);
      if (isFull()) document.exitFullscreen().catch(() => {});
      el.onerror = null;
      el.pause();
      el.removeAttribute("src");
      el.load();
      for (const u of blobs) URL.revokeObjectURL(u);
    },
  };
}
