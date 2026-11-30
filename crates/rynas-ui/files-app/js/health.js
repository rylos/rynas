// The page and the server: banners (session, files service), the "own
// window" button, the strings of the chrome. Methods of App (main.js).

import { t, errText } from "./i18n.js";
import { esc } from "./format.js";
import { svg } from "./icons.js";
import { $, h, toast } from "./ui.js";
import { host } from "./host.js";
import { api } from "./api.js";
import { prefsUser, holdPushes, dropPushes } from "./prefs.js";

// how long the check of a new session's user waits before asking once more, when the NAS did not answer
const USER_RETRY_MS = 1500;

export const healthMethods = {
  /**
   * A button that opens the file manager in a browser window of its own
   * (the /files page without the shell's bars), at the current folder.
   */
  popOutButton() {
    if ($("#pop-out") || new URLSearchParams(location.search).has("window")) return;
    const b = h(`<button class="icon-btn" id="pop-out"></button>`);
    b.innerHTML = svg("popout");
    b.title = t("files.health.open_in_separate_window");
    b.setAttribute("aria-label", b.title);
    b.onclick = () => {
      const w = Math.min(screen.availWidth, 1400);
      const ht = Math.min(screen.availHeight, 900);
      const path = this.pane?.path && this.pane.path !== "/" ? this.pane.path.split("/").map(encodeURIComponent).join("/") : "";
      const win = window.open(`/files${path}?window`, "rynas-files", `popup,width=${w},height=${ht}`);
      if (!win) toast(t("files.health.browser_blocked_window_allow_pop"), { kind: "error" });
      else win.focus();
    };
    $("#open-settings")?.before(b);
  },

  checkHealth(me) {
    this.user = me.user || this.user;
    this.version = me.version;
    // `daemon` false: the transfer service is down (copies, moves, deletions wait)
    if (me.daemon === false) this.banner("daemon", t("files.health.transfer_service_not_running_copies"));
  },

  adminOnly() {
    this.banner("admin", t("files.health.no_access_files_ask_administrator"));
  },

  /** The files API does not answer (not installed yet, or down): a banner instead of empty panes. */
  unavailable(e) {
    // the code in the language now: the first request may have failed before the texts were in (main.js)
    const why = e?.status === 404 ? t("files.health.file_service_not_installed_on") : errText(e?.code) || e?.message || "";
    this.banner("unavailable", `<span>${esc(t("files.health.files_cannot_reach_nas"))} ${esc(why)}</span> <button class="btn small retry">${esc(t("files.common.retry"))}</button>`, true);
    const retry = $('#banners [data-key="unavailable"] .retry');
    if (retry) retry.onclick = () => this.boot();
  },

  /**
   * The rynas session ended: the shell shows its login screen over the
   * page. Here only a note, in case the login is dismissed or delayed.
   */
  needLogin() {
    this.banner("login", t("files.health.session_expired_sign_in_again"));
    // a modal <dialog> sits in the browser's top layer, above the shell's login screen:
    // close them (a copy goes on on the server, its dialog opens again from the transfers)
    for (const d of host.root?.querySelectorAll("dialog[open]") || []) d.close();
  },

  /** The session came back (signed in again): the same user's page is read again (another user's is made anew: sameUser). */
  async sessionBack() {
    this.clearBanner("login");
    if (!(await this.sameUser())) return;
    if (!this.started) return void this.boot();
    this.loadShares?.();
    // a phone plugged in while the session was gone is there now; its stream, ended by the
    // session's end, is followed again
    this.loadConns?.();
    this.followDevices?.();
    for (const p of this.allPanes?.() || []) if (this.current?.panes.includes(p)) p.reload();
  },

  /**
   * Whether the session is the one of the user this page was built for (its preferences'
   * user). A new sign-in may be someone else's on the same tab: the shell neither reloads
   * the page nor empties it when signing out. Then the page loads again, so that none of the
   * previous user's tabs, listings, favourites, connections, clipboard or Ctrl+Z steps show,
   * nor are saved as the new user's (the preferences are held meanwhile, then dropped);
   * resolves false. One check at a time: the token and the first request that works again
   * both ask.
   */
  sameUser() {
    this.userCheck ??= this.checkUser().finally(() => (this.userCheck = null));
    return this.userCheck;
  },

  async checkUser() {
    if (this.leaving) return false;
    holdPushes(true);
    const ask = () => api.whoami().then((me) => me?.user || "", () => "");
    let user = await ask();
    if (!user) user = await new Promise((r) => setTimeout(r, USER_RETRY_MS)).then(ask);
    const owner = prefsUser();
    if (user && owner && user !== owner) {
      this.leaving = true;
      dropPushes();
      location.reload();
      return false;
    }
    if (user) holdPushes(false);
    // still not known (the NAS does not answer): the preferences stay held until a check tells,
    // the next sign-in or the next time the window is back in use, whichever comes first
    else addEventListener("focus", () => this.sameUser(), { once: true });
    return true;
  },

  /** A message over the panes, one for each `key`: shown again, it replaces the one there. */
  banner(key, html, raw = false) {
    let box = $("#banners");
    if (!box) {
      box = h(`<div class="banners" id="banners" role="status"></div>`);
      $(".body").prepend(box);
    }
    const b = h(`<div class="banner" data-key="${esc(key)}">${svg("alert")}<div>${raw ? html : esc(html)}</div></div>`);
    const old = box.querySelector(`[data-key="${CSS.escape(key)}"]`);
    if (old) old.replaceWith(b);
    else box.append(b);
  },

  clearBanner(key) {
    $(`#banners [data-key="${CSS.escape(key)}"]`)?.remove();
  },

  /** The strings of the chrome (the markup of rynas-files.js), in the interface's language. */
  translateChrome() {
    const set = (sel, fn) => {
      const el = $(sel);
      if (el) fn(el);
    };
    const label = (el, text) => {
      el.title = text;
      el.setAttribute("aria-label", text);
    };
    set("#side-btn", (el) => label(el, `${t("files.common.sidebar")} (Ctrl+B)`));
    set("#tab-new", (el) => label(el, `${t("files.common.new_tab")} (Ctrl+T)`));
    set("#open-settings", (el) => label(el, `${t("files.common.settings")} (Ctrl+,)`));
    set("#pop-out", (el) => label(el, t("files.health.open_in_separate_window")));
    set("#xfer-btn", (el) => label(el, t("files.common.transfers")));
    set("#sidebar", (el) => el.setAttribute("aria-label", t("files.health.places")));
    set("#tabs", (el) => el.setAttribute("aria-label", t("files.health.tabs")));
    set(".drawer-head > span", (el) => (el.textContent = t("files.common.transfers")));
    set("#xfer-clear", (el) => (el.textContent = t("files.health.clear_finished")));
    set("#xfer-drawer-close", (el) => label(el, t("files.common.close")));
    set("#drop-overlay > div", (el) => {
      const target = $("#drop-target") || h(`<b id="drop-target"></b>`);
      el.textContent = t("files.health.drop_upload") + " ";
      el.append(target);
    });
  },
};
