// The <rynas-photos> element: the rynas shell adds this module (its hashed name is in the
// plugin manifest) and puts the element on its /photos page. The interface itself is the wasm
// module; it renders into the element (light DOM: the shell's theme variables apply).
// __LOADER__, __WASM__ and __CSS__ are the hashed names trunk gave, set by entry.sh (the
// loader alone would look for the wasm under its unhashed name).
import init, { mount } from "./__LOADER__";

// the map's modules (map/, served next to this file) are loaded only when the map opens
globalThis.rynasPhotosImport ??= (path) => import(new URL(path, import.meta.url).href);

const ready = init({ module_or_path: new URL("./__WASM__", import.meta.url) });
const css = new URL("./__CSS__", import.meta.url).href;
if (!document.querySelector(`link[href="${css}"]`)) {
  const l = document.createElement("link");
  l.rel = "stylesheet";
  l.href = css;
  document.head.appendChild(l);
}

class RynasPhotos extends HTMLElement {
  connectedCallback() {
    ready.then(
      () => {
        if (this.isConnected && !this._app) this._app = mount(this);
      },
      (e) => {
        // never a blank page: say it, and tell the shell
        console.error("rynas Photos could not start", e);
        this.textContent = "Photos could not start. Reload the page; if it stays, reinstall the Photos plugin.";
        this.dispatchEvent(new CustomEvent("rynas-photos:failed", { bubbles: true }));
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
if (!customElements.get("rynas-photos")) customElements.define("rynas-photos", RynasPhotos);
