// The <rynas-photos> element: the rynas shell adds this module (its hashed name is in the
// plugin manifest) and puts the element on its /photos page. The interface itself is the wasm
// module; it renders into the element (light DOM: the shell's theme variables apply).
// __LOADER__ and __CSS__ are the hashed names trunk gave, set by entry.sh.
import init, { mount } from "./__LOADER__";

const ready = init();
const css = new URL("./__CSS__", import.meta.url).href;
if (!document.querySelector(`link[href="${css}"]`)) {
  const l = document.createElement("link");
  l.rel = "stylesheet";
  l.href = css;
  document.head.appendChild(l);
}

class RynasPhotos extends HTMLElement {
  connectedCallback() {
    ready.then(() => {
      if (this.isConnected && !this._app) this._app = mount(this);
    });
  }
  disconnectedCallback() {
    if (this._app) {
      this._app.free();
      this._app = null;
    }
  }
}
if (!customElements.get("rynas-photos")) customElements.define("rynas-photos", RynasPhotos);
