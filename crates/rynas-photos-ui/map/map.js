// The Photos map: the glue between the interface (wasm, places.rs) and MapLibre. Everything it
// loads is served by the NAS (vendored by tools/map/vendor.sh): the renderer, the style, the
// glyphs and sprites here, the map itself from the Photos API (PMTiles, read in ranges).
// The photos are one clustered GeoJSON source; the interface gets the ids in view (newest
// first, as given) after each move and the id of a photo clicked.
import * as maplibregl from "./maplibre-gl.mjs";
import pmtiles from "./pmtiles.mjs";
import basemaps from "./basemaps.mjs";

const here = new URL(".", import.meta.url).href;
const FONTS = { "Noto Sans Regular": "NotoSans-Regular", "Noto Sans Medium": "NotoSans-Medium", "Noto Sans Italic": "NotoSans-Italic" };
const RANGES = new Set(["0-255", "256-511", "512-767", "768-1023", "1024-1279", "7680-7935", "8192-8447"]);
const LANGS = { it: "it", en: "en", ru: "ru", zh: "zh-Hans" };
// most ids handed back after a move: the strip shows the newest of them
const MAX_IN_VIEW = 500;

let protocols = false;
function setup() {
  if (protocols) return;
  protocols = true;
  const p = new pmtiles.Protocol({ metadata: true });
  maplibregl.addProtocol("pmtiles", p.tile);
  // glyphs: the vendored ranges; any other range is answered empty (its labels are left out,
  // the tile is drawn), CJK comes from the browser's fonts
  maplibregl.addProtocol("rynasglyph", async (params) => {
    const m = /^rynasglyph:\/\/([^/]+)\/(\d+-\d+)$/.exec(params.url);
    const empty = { data: new ArrayBuffer(0) };
    if (!m || !RANGES.has(m[2])) return empty;
    const stack = decodeURIComponent(m[1]).split(",")[0].trim();
    const r = await fetch(`${here}fonts/${FONTS[stack] || "NotoSans-Regular"}/${m[2]}.pbf`);
    return r.ok ? { data: await r.arrayBuffer() } : empty;
  });
  if (!document.querySelector('link[data-rynas-map]')) {
    const l = document.createElement("link");
    l.rel = "stylesheet";
    l.href = `${here}maplibre-gl.css`;
    l.dataset.rynasMap = "1";
    document.head.appendChild(l);
  }
}

// A theme color as rgb(): the shell's variables may be in any CSS syntax.
function color(el, v, fallback) {
  const probe = document.createElement("span");
  probe.style.color = `var(${v}, ${fallback})`;
  el.appendChild(probe);
  const c = getComputedStyle(probe).color;
  probe.remove();
  return c || fallback;
}

// opts: { url (the map file, absolute), lang, attribution }; the colors follow the shell's theme
export function create(el, opts, onMove, onPick) {
  setup();
  const rgb = (getComputedStyle(el).color.match(/[\d.]+/g) || [0, 0, 0]).map(Number);
  opts.dark = 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2] > 140;
  opts.accent = color(el, "--accent", "#3b82f6");
  opts.text = color(el, "--on-accent", "#ffffff");
  const flavor = basemaps.namedFlavor(opts.dark ? "dark" : "light");
  const style = {
    version: 8,
    glyphs: "rynasglyph://{fontstack}/{range}",
    sprite: `${here}sprites/${opts.dark ? "dark" : "light"}`,
    sources: {
      protomaps: { type: "vector", url: `pmtiles://${opts.url}`, attribution: opts.attribution },
    },
    layers: basemaps.layers("protomaps", flavor, { lang: LANGS[opts.lang] || "en" }),
  };
  const map = new maplibregl.Map({
    container: el,
    style,
    center: [12, 42],
    zoom: 1.5,
    maxZoom: 17,
    attributionControl: { compact: true },
    dragRotate: false,
    pitchWithRotate: false,
    localIdeographFontFamily: "sans-serif",
  });
  map.touchZoomRotate.disableRotation();
  map.addControl(new maplibregl.NavigationControl({ showCompass: false }), "top-right");
  let points = { ids: [], lat: [], lon: [] };
  let fitted = false;

  const inView = () => {
    const b = map.getBounds();
    const out = [];
    let total = 0;
    for (let i = 0; i < points.ids.length; i++) {
      if (!b.contains([points.lon[i], points.lat[i]])) continue;
      total++;
      if (out.length < MAX_IN_VIEW) out.push(points.ids[i]);
    }
    onMove(out, total);
  };

  const ready = new Promise((resolve) => map.on("load", resolve));
  ready.then(() => {
    map.addSource("photos", { type: "geojson", data: { type: "FeatureCollection", features: [] }, cluster: true, clusterRadius: 48, clusterMaxZoom: 16 });
    map.addLayer({
      id: "photo-clusters",
      type: "circle",
      source: "photos",
      filter: ["has", "point_count"],
      paint: {
        "circle-color": opts.accent,
        "circle-opacity": 0.88,
        "circle-stroke-color": "#fff",
        "circle-stroke-width": 2,
        "circle-radius": ["step", ["get", "point_count"], 14, 10, 18, 100, 23, 1000, 28],
      },
    });
    map.addLayer({
      id: "photo-count",
      type: "symbol",
      source: "photos",
      filter: ["has", "point_count"],
      layout: { "text-field": ["get", "point_count_abbreviated"], "text-font": ["Noto Sans Medium"], "text-size": 12, "text-allow-overlap": true },
      paint: { "text-color": opts.text },
    });
    map.addLayer({
      id: "photo-points",
      type: "circle",
      source: "photos",
      filter: ["!", ["has", "point_count"]],
      paint: { "circle-color": opts.accent, "circle-radius": 7, "circle-stroke-color": "#fff", "circle-stroke-width": 2 },
    });
    map.on("click", "photo-clusters", async (e) => {
      const f = e.features[0];
      const zoom = await map.getSource("photos").getClusterExpansionZoom(f.properties.cluster_id);
      map.easeTo({ center: f.geometry.coordinates, zoom: Math.min(zoom, 17) });
    });
    map.on("click", "photo-points", (e) => onPick(e.features[0].properties.id));
    for (const l of ["photo-clusters", "photo-points"]) {
      map.on("mouseenter", l, () => (map.getCanvas().style.cursor = "pointer"));
      map.on("mouseleave", l, () => (map.getCanvas().style.cursor = ""));
    }
    map.on("moveend", inView);
  });

  return {
    async setPoints(ids, lat, lon) {
      points = { ids, lat, lon };
      await ready;
      const features = new Array(ids.length);
      let w = 180, s = 90, e = -180, n = -90;
      for (let i = 0; i < ids.length; i++) {
        features[i] = { type: "Feature", properties: { id: ids[i] }, geometry: { type: "Point", coordinates: [lon[i], lat[i]] } };
        w = Math.min(w, lon[i]); e = Math.max(e, lon[i]); s = Math.min(s, lat[i]); n = Math.max(n, lat[i]);
      }
      map.getSource("photos").setData({ type: "FeatureCollection", features });
      if (!fitted && ids.length) {
        fitted = true;
        map.fitBounds([[w, s], [e, n]], { padding: 48, maxZoom: 12, duration: 0 });
      }
      inView();
    },
    resize() {
      map.resize();
    },
    destroy() {
      map.remove();
    },
  };
}
