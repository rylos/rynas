// The <rynas-surveillance> element: the rynas shell adds this module (its hashed name is in
// the plugin manifest) and puts the element on its /surveillance page. The interface itself is
// the wasm module; it renders into the element (light DOM: the shell's theme variables apply).
// __LOADER__, __WASM__ and __CSS__ are the hashed names trunk gave, set by entry.sh (the
// loader alone would look for the wasm under its unhashed name).
import init, { mount } from "./__LOADER__";

const ready = init({ module_or_path: new URL("./__WASM__", import.meta.url) });
const css = new URL("./__CSS__", import.meta.url).href;
if (!document.querySelector(`link[href="${css}"]`)) {
  const l = document.createElement("link");
  l.rel = "stylesheet";
  l.href = css;
  document.head.appendChild(l);
}

class RynasSurveillance extends HTMLElement {
  connectedCallback() {
    ready.then(
      () => {
        if (this.isConnected && !this._app) this._app = mount(this);
      },
      (e) => {
        // never a blank page: say it, and tell the shell
        console.error("rynas Surveillance could not start", e);
        this.textContent = "Surveillance could not start. Reload the page; if it stays, reinstall the Surveillance plugin.";
        this.dispatchEvent(new CustomEvent("rynas-surveillance:failed", { bubbles: true }));
      },
    );
  }
  disconnectedCallback() {
    if (this._app) {
      this._app.free();
      this._app = null;
    }
  }
}
if (!customElements.get("rynas-surveillance")) customElements.define("rynas-surveillance", RynasSurveillance);
