/**
 * `texspace/maplibre` — Zero-dependency MapLibre GL JS geocoder control (`IControl`)
 * powered by serverless TXG HTTP `206 Partial Content` Range requests.
 *
 * 3-line usage:
 *   import { TexspaceControl } from "texspace/maplibre";
 *   map.addControl(new TexspaceControl("https://shards.texspace.dev/txg/v4"), "top-left");
 */

import { Texspace } from "./index.js?v=33";

const STYLE_ID = "texspace-maplibre-control-styles";

const CONTROL_CSS = `
.tx-ctrl {
  position: relative;
  width: 320px;
  max-width: calc(100vw - 24px);
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
  font-size: 13px;
  line-height: 1.35;
  color: var(--tx-fg, #111827);
  box-sizing: border-box;
}
.tx-ctrl * { box-sizing: border-box; }
.tx-ctrl[data-theme="dark"] {
  --tx-bg: #11161f;
  --tx-bg-hover: #1b2433;
  --tx-border: #2a3446;
  --tx-fg: #f3f4f6;
  --tx-muted: #9ca3af;
  --tx-accent: #38bdf8;
  --tx-shadow: 0 8px 24px rgba(0, 0, 0, 0.45);
}
.tx-ctrl[data-theme="light"] {
  --tx-bg: #ffffff;
  --tx-bg-hover: #f3f4f6;
  --tx-border: #d1d5db;
  --tx-fg: #111827;
  --tx-muted: #6b7280;
  --tx-accent: #0284c7;
  --tx-shadow: 0 6px 20px rgba(15, 23, 42, 0.14);
}
.tx-input-wrap {
  display: flex;
  align-items: center;
  background: var(--tx-bg);
  border: 1px solid var(--tx-border);
  border-radius: 8px;
  box-shadow: var(--tx-shadow);
  padding: 0 8px 0 10px;
  height: 38px;
}
.tx-input-wrap:focus-within {
  border-color: var(--tx-accent);
}
.tx-icon {
  flex: 0 0 auto;
  width: 15px;
  height: 15px;
  color: var(--tx-muted);
  margin-right: 7px;
}
.tx-input {
  flex: 1 1 auto;
  width: 100%;
  border: 0;
  outline: 0;
  background: transparent;
  color: var(--tx-fg);
  font: inherit;
  padding: 0;
}
.tx-input::placeholder { color: var(--tx-muted); }
.tx-clear {
  flex: 0 0 auto;
  border: 0;
  background: transparent;
  color: var(--tx-muted);
  cursor: pointer;
  font-size: 16px;
  line-height: 1;
  padding: 2px 4px;
  display: none;
}
.tx-clear.visible { display: inline-flex; align-items: center; }
.tx-clear:hover { color: var(--tx-fg); }
.tx-dropdown {
  margin-top: 6px;
  background: var(--tx-bg);
  border: 1px solid var(--tx-border);
  border-radius: 8px;
  box-shadow: var(--tx-shadow);
  overflow: hidden;
  display: none;
}
.tx-dropdown.open { display: block; }
.tx-list {
  list-style: none;
  margin: 0;
  padding: 4px 0;
  max-height: 280px;
  overflow-y: auto;
}
.tx-item {
  padding: 8px 12px;
  cursor: pointer;
  display: flex;
  flex-direction: column;
  gap: 2px;
}
.tx-item:hover, .tx-item.active {
  background: var(--tx-bg-hover);
}
.tx-item-label {
  color: var(--tx-fg);
  font-weight: 500;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.tx-item-label mark {
  background: transparent;
  color: var(--tx-accent);
  font-weight: 700;
}
.tx-item-meta {
  font-size: 11px;
  color: var(--tx-muted);
  display: flex;
  justify-content: space-between;
  gap: 8px;
}
.tx-footer {
  padding: 5px 12px;
  font-size: 10.5px;
  font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
  color: var(--tx-muted);
  border-top: 1px solid var(--tx-border);
  display: flex;
  justify-content: space-between;
  align-items: center;
}
`;

function injectStyles() {
  if (typeof document === "undefined" || document.getElementById(STYLE_ID)) {
    return;
  }
  const el = document.createElement("style");
  el.id = STYLE_ID;
  el.textContent = CONTROL_CSS;
  document.head.appendChild(el);
}

function escapeHtml(s) {
  return String(s || "")
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;");
}

function renderHighlighted(label, highlights) {
  if (!Array.isArray(highlights) || highlights.length === 0) {
    return escapeHtml(label);
  }
  const chars = Array.from(String(label || ""));
  let out = "";
  let pos = 0;
  for (const [start, end] of highlights) {
    const s = Math.max(pos, Math.min(chars.length, start));
    const e = Math.max(s, Math.min(chars.length, end));
    if (s > pos) out += escapeHtml(chars.slice(pos, s).join(""));
    if (e > s) out += `<mark>${escapeHtml(chars.slice(s, e).join(""))}</mark>`;
    pos = e;
  }
  if (pos < chars.length) out += escapeHtml(chars.slice(pos).join(""));
  return out;
}

const OVERLAY_SRC_ID = "texspace-overlay-src";
const OVERLAY_FILL_ID = "texspace-overlay-fill";
const OVERLAY_LINE_ID = "texspace-overlay-line";

function zoomForHit(hit, defaultZoom) {
  if (typeof hit?.zoom === "number" && Number.isFinite(hit.zoom)) {
    return hit.zoom;
  }
  const layer = hit?.layer || hit?.match_level;
  switch (layer) {
    case "country":
      return Math.min(defaultZoom, 4.5);
    case "region":
    case "state":
    case "fallback_region":
      return Math.min(defaultZoom, 6.5);
    case "county":
    case "macrocounty":
      return Math.min(defaultZoom, 9.0);
    case "locality":
    case "city":
    case "fallback_locality":
      return Math.min(defaultZoom, 11.0);
    case "borough":
    case "macrohood":
    case "localadmin":
      return Math.min(defaultZoom, 12.0);
    case "neighbourhood":
    case "microhood":
    case "postalcode":
    case "fallback_postalcode":
    case "po_box":
      return Math.min(defaultZoom, 13.5);
    case "venue":
    case "landmark":
    case "campus":
    case "poi":
      return Math.min(defaultZoom, 14.5);
    case "street":
    case "intersection":
      return Math.min(defaultZoom, 15.2);
    case "parcel":
    case "parcel_apn":
    case "address":
    case "rooftop":
    case "interpolated":
    case "interpolated_building":
      return defaultZoom;
    default:
      return defaultZoom;
  }
}

function isValidBbox(bbox) {
  return (
    Array.isArray(bbox) &&
    bbox.length === 4 &&
    bbox.every((n) => typeof n === "number" && Number.isFinite(n)) &&
    bbox[2] > bbox[0] &&
    bbox[3] > bbox[1] &&
    bbox[3] - bbox[1] < 170
  );
}

export class TexspaceControl {
  #source;
  #opts;
  #clientPromise = null;
  #map = null;
  #container = null;
  #input = null;
  #clearBtn = null;
  #dropdown = null;
  #list = null;
  #footer = null;
  #marker = null;
  #results = [];
  #activeIdx = -1;
  #debounceTimer = null;
  #reqSeq = 0;
  #onMapClickBound = null;

  /**
   * @param {string | Texspace | Promise<Texspace>} source TXG archive base URL (e.g. `"https://shards.texspace.dev/txg/v4"`) or `Texspace` instance.
   * @param {import("./maplibre.d.ts").TexspaceControlOptions} [options]
   */
  constructor(source, options = {}) {
    this.#source = source || "https://shards.texspace.dev/txg/v4";
    this.#opts = {
      placeholder: options.placeholder ?? "Search any address or place...",
      limit: options.limit ?? 5,
      debounceMs: options.debounceMs ?? 120,
      minLength: options.minLength ?? 2,
      proximity: options.proximity ?? true,
      flyTo: options.flyTo ?? true,
      zoom: options.zoom ?? 16,
      marker: options.marker ?? true,
      maplibre: options.maplibre ?? null,
      prefetch: options.prefetch ?? true,
      reverseOnClick: options.reverseOnClick ?? false,
      showStats: options.showStats ?? true,
      theme: options.theme ?? "auto",
      openOptions: options.openOptions ?? {},
      onSelect: options.onSelect ?? null,
      onResults: options.onResults ?? null,
      onReverse: options.onReverse ?? null,
      onError: options.onError ?? null,
    };
  }

  #getClient() {
    if (!this.#clientPromise) {
      if (typeof this.#source === "string") {
        this.#clientPromise = this.#source.endsWith(".txg")
          ? Texspace.openShard(this.#source, this.#opts.openOptions)
          : Texspace.open(this.#source, this.#opts.openOptions);
      } else {
        this.#clientPromise = Promise.resolve(this.#source);
      }
    }
    return this.#clientPromise;
  }

  #resolveTheme() {
    if (this.#opts.theme === "dark" || this.#opts.theme === "light") {
      return this.#opts.theme;
    }
    if (
      typeof window !== "undefined" &&
      typeof window.matchMedia === "function" &&
      window.matchMedia("(prefers-color-scheme: dark)").matches
    ) {
      return "dark";
    }
    return "light";
  }

  onAdd(map) {
    injectStyles();
    this.#map = map;

    const root = document.createElement("div");
    root.className = "maplibregl-ctrl tx-ctrl";
    root.setAttribute("data-theme", this.#resolveTheme());

    root.innerHTML = `
      <div class="tx-input-wrap">
        <svg class="tx-icon" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true">
          <circle cx="9" cy="9" r="6"></circle>
          <path d="M13.5 13.5L18 18" stroke-linecap="round"></path>
        </svg>
        <input class="tx-input" type="search" autocomplete="off" spellcheck="false" aria-label="Search location" />
        <button class="tx-clear" type="button" aria-label="Clear search">&times;</button>
      </div>
      <div class="tx-dropdown" role="listbox">
        <ul class="tx-list"></ul>
        <div class="tx-footer"><span></span><span>texspace · 0 servers</span></div>
      </div>
    `;

    this.#container = root;
    this.#input = root.querySelector(".tx-input");
    this.#clearBtn = root.querySelector(".tx-clear");
    this.#dropdown = root.querySelector(".tx-dropdown");
    this.#list = root.querySelector(".tx-list");
    this.#footer = root.querySelector(".tx-footer");
    this.#input.placeholder = this.#opts.placeholder;
    if (!this.#opts.showStats) {
      this.#footer.style.display = "none";
    }

    this.#input.addEventListener("input", () => this.#onInput());
    this.#input.addEventListener("keydown", (e) => this.#onKeyDown(e));
    this.#input.addEventListener("focus", () => {
      if (this.#results.length > 0) this.#dropdown.classList.add("open");
    });
    this.#clearBtn.addEventListener("click", () => this.clear());
    document.addEventListener("click", this.#onDocClick);

    if (this.#opts.reverseOnClick && map && typeof map.on === "function") {
      this.#onMapClickBound = (ev) => this.#handleMapClick(ev);
      map.on("click", this.#onMapClickBound);
    }

    if (this.#opts.prefetch) {
      const center = map && typeof map.getCenter === "function" ? map.getCenter() : null;
      this.#getClient()
        .then((geo) =>
          center ? geo.prefetch(center.lat, center.lng) : geo.prefetch()
        )
        .catch(() => {});
    }

    return root;
  }

  onRemove() {
    if (this.#debounceTimer) clearTimeout(this.#debounceTimer);
    document.removeEventListener("click", this.#onDocClick);
    if (this.#map && this.#onMapClickBound && typeof this.#map.off === "function") {
      this.#map.off("click", this.#onMapClickBound);
    }
    this.#removeMarker();
    this.#clearPolygon();
    if (this.#container && this.#container.parentNode) {
      this.#container.parentNode.removeChild(this.#container);
    }
    this.#map = null;
    this.#container = null;
  }

  clear() {
    if (this.#input) {
      this.#input.value = "";
      this.#input.focus();
    }
    if (this.#clearBtn) this.#clearBtn.classList.remove("visible");
    this.#results = [];
    this.#activeIdx = -1;
    this.#closeDropdown();
    this.#removeMarker();
    this.#clearPolygon();
  }

  async query(text) {
    if (this.#input) {
      this.#input.value = String(text || "");
      this.#clearBtn?.classList.toggle("visible", this.#input.value.length > 0);
    }
    return this.#runQuery(String(text || ""), "search");
  }

  async reverse(lat, lon, options = {}) {
    try {
      const geo = await this.#getClient();
      return await geo.reverse(lat, lon, { limit: options.limit ?? 1 });
    } catch (err) {
      if (typeof this.#opts.onError === "function") {
        this.#opts.onError(err);
      }
      return null;
    }
  }

  /** Access the underlying `Texspace` WASM client (for batch, timezone, structured, or spatial encoding). */
  async getClient() {
    return this.#getClient();
  }

  /** Render a GeoJSON `Polygon` / `MultiPolygon` or single closed ring `[[lon, lat], ...]` on the map. */
  setOverlay(geometryOrRing) {
    this.#setOverlayGeometry(geometryOrRing);
  }

  /** Clear any rendered boundary/cell polygon overlay from the map. */
  clearOverlay() {
    this.#clearPolygon();
  }

  #onDocClick = (ev) => {
    if (this.#container && !this.#container.contains(ev.target)) {
      this.#closeDropdown();
    }
  };

  #onInput() {
    const val = this.#input.value;
    this.#clearBtn.classList.toggle("visible", val.length > 0);
    if (this.#debounceTimer) clearTimeout(this.#debounceTimer);
    if (val.trim().length < this.#opts.minLength) {
      this.#results = [];
      this.#closeDropdown();
      return;
    }
    const trimmed = val.trim();
    const isIataCode = /^[a-zA-Z]{3}$/.test(trimmed);
    this.#debounceTimer = setTimeout(() => {
      this.#runQuery(val, isIataCode ? "search" : "autocomplete");
    }, this.#opts.debounceMs);
  }

  #onKeyDown(e) {
    if (e.key === "ArrowDown") {
      if (this.#results.length === 0) return;
      e.preventDefault();
      this.#activeIdx = (this.#activeIdx + 1) % this.#results.length;
      this.#syncActiveClass();
    } else if (e.key === "ArrowUp") {
      if (this.#results.length === 0) return;
      e.preventDefault();
      this.#activeIdx = (this.#activeIdx - 1 + this.#results.length) % this.#results.length;
      this.#syncActiveClass();
    } else if (e.key === "Enter") {
      e.preventDefault();
      if (this.#activeIdx >= 0 && this.#results[this.#activeIdx]) {
        this.#selectHit(this.#results[this.#activeIdx]);
      } else {
        const val = this.#input.value.trim();
        if (val.length > 0) {
          this.#runQuery(val, "search").then((resp) => {
            if (resp && resp.results && resp.results[0]) {
              this.#selectHit(resp.results[0]);
            }
          });
        }
      }
    } else if (e.key === "Escape") {
      this.#closeDropdown();
    }
  }

  #focusOption() {
    if (!this.#opts.proximity || !this.#map || typeof this.#map.getCenter !== "function") {
      return undefined;
    }
    const c = this.#map.getCenter();
    if (c && Number.isFinite(c.lat) && Number.isFinite(c.lng)) {
      return [c.lat, c.lng];
    }
    return undefined;
  }

  async #runQuery(text, mode) {
    const seq = ++this.#reqSeq;
    try {
      const geo = await this.#getClient();
      const qOpts = { limit: this.#opts.limit, focus: this.#focusOption() };
      let resp =
        mode === "autocomplete"
          ? await geo.autocomplete(text, qOpts)
          : await geo.search(text, qOpts);
      if (seq !== this.#reqSeq) return null;
      // Fallback to global routed search if viewport-local autocomplete returned 0 hits.
      if (mode === "autocomplete" && (!resp.results || resp.results.length === 0) && text.trim().length >= 3) {
        resp = await geo.search(text, qOpts);
        if (seq !== this.#reqSeq) return null;
      }
      this.#results = resp.results || [];
      // Keep activeIdx = -1 until the user presses ArrowDown/ArrowUp so pressing Enter always runs
      // full global search instead of accepting an unrelated viewport-local prefix match.
      this.#activeIdx = -1;
      this.#renderResults(resp);
      if (typeof this.#opts.onResults === "function") {
        this.#opts.onResults(resp);
      }
      return resp;
    } catch (err) {
      if (typeof this.#opts.onError === "function") {
        this.#opts.onError(err);
      }
      return null;
    }
  }

  async #handleMapClick(ev) {
    const lngLat = ev?.lngLat;
    if (!lngLat) return;
    // Place the pin immediately at the exact clicked location (do not jump to a distant entity centroid).
    this.#clearPolygon();
    this.#placeMarker(lngLat.lng, lngLat.lat);
    try {
      const geo = await this.#getClient();
      const resp = await geo.reverse(lngLat.lat, lngLat.lng, { limit: 1 });
      const hit = resp.results?.[0];
      if (hit && this.#input) {
        this.#input.value = hit.label;
        this.#clearBtn?.classList.add("visible");
      }
      if (typeof this.#opts.onReverse === "function") {
        this.#opts.onReverse(resp);
      }
      this.#container?.dispatchEvent(
        new CustomEvent("texspace:reverse", { bubbles: true, detail: resp })
      );
    } catch (err) {
      if (typeof this.#opts.onError === "function") {
        this.#opts.onError(err);
      }
    }
  }

  #renderResults(resp) {
    if (!this.#list || !this.#dropdown) return;
    this.#list.innerHTML = "";
    if (this.#results.length === 0) {
      this.#closeDropdown();
      return;
    }
    this.#results.forEach((hit, idx) => {
      const li = document.createElement("li");
      li.className = "tx-item" + (idx === this.#activeIdx ? " active" : "");
      li.setAttribute("role", "option");
      const badge = hit.match_level || hit.layer || "";
      const coords = `${hit.lat.toFixed(4)}, ${hit.lon.toFixed(4)}`;
      li.innerHTML = `
        <span class="tx-item-label">${renderHighlighted(hit.label, hit.highlights)}</span>
        <span class="tx-item-meta"><span>${escapeHtml(badge)}</span><span>${coords}</span></span>
      `;
      li.addEventListener("mousedown", (e) => {
        e.preventDefault();
        this.#selectHit(hit);
      });
      this.#list.appendChild(li);
    });
    if (this.#opts.showStats && this.#footer && resp?.range_stats) {
      const s = resp.range_stats;
      const kb = (s.bytes_fetched / 1024).toFixed(0);
      const ms = resp.elapsed_ms != null ? `${Math.round(resp.elapsed_ms)} ms` : "";
      this.#footer.firstElementChild.textContent = `HTTP 206 · ${s.rtt_rounds} RTTs · ${kb} KB · ${ms}`;
    }
    this.#dropdown.classList.add("open");
  }

  #syncActiveClass() {
    if (!this.#list) return;
    const items = this.#list.querySelectorAll(".tx-item");
    items.forEach((el, idx) => {
      el.classList.toggle("active", idx === this.#activeIdx);
    });
  }

  #selectHit(hit) {
    if (this.#input) {
      this.#input.value = hit.label;
      this.#clearBtn?.classList.add("visible");
    }
    this.#closeDropdown();
    const overlayGeom =
      hit.geometry ||
      hit.parcel_geometry ||
      (Array.isArray(hit.polygon) && hit.polygon.length >= 4
        ? { type: "Polygon", coordinates: [hit.polygon] }
        : null);
    if (overlayGeom) {
      this.#setOverlayGeometry(overlayGeom);
    } else {
      this.#clearPolygon();
    }
    if (this.#opts.flyTo && this.#map) {
      const cur = typeof this.#map.getCenter === "function" ? this.#map.getCenter() : null;
      const nearby = cur && Math.abs(cur.lat - hit.lat) < 0.5 && Math.abs(cur.lng - hit.lon) < 0.5;
      if (isValidBbox(hit.bbox) && typeof this.#map.fitBounds === "function") {
        const [minLat, minLon, maxLat, maxLon] = hit.bbox;
        this.#map.fitBounds(
          [
            [minLon, minLat],
            [maxLon, maxLat],
          ],
          { padding: 64, maxZoom: 17, duration: nearby ? 450 : 0 }
        );
      } else {
        const targetZoom = zoomForHit(hit, this.#opts.zoom);
        if (nearby && typeof this.#map.easeTo === "function") {
          this.#map.easeTo({ center: [hit.lon, hit.lat], zoom: targetZoom, duration: 450, essential: true });
        } else if (typeof this.#map.jumpTo === "function") {
          this.#map.jumpTo({ center: [hit.lon, hit.lat], zoom: targetZoom });
        } else if (typeof this.#map.flyTo === "function") {
          this.#map.flyTo({ center: [hit.lon, hit.lat], zoom: targetZoom, essential: true });
        }
      }
    }
    this.#placeMarker(hit.lon, hit.lat);
    if (typeof this.#opts.onSelect === "function") {
      this.#opts.onSelect(hit);
    }
    this.#container?.dispatchEvent(
      new CustomEvent("texspace:select", { bubbles: true, detail: hit })
    );
  }

  #setOverlayGeometry(geomOrRing) {
    const map = this.#map;
    if (!map || typeof map.getSource !== "function") return;
    const geometry = Array.isArray(geomOrRing)
      ? { type: "Polygon", coordinates: [geomOrRing] }
      : geomOrRing && typeof geomOrRing === "object" && geomOrRing.type
        ? geomOrRing
        : null;
    if (!geometry) {
      this.#clearPolygon();
      return;
    }
    const fc = {
      type: "FeatureCollection",
      features: [
        {
          type: "Feature",
          geometry,
          properties: {},
        },
      ],
    };
    const apply = () => {
      try {
        const src = map.getSource(OVERLAY_SRC_ID);
        if (src && typeof src.setData === "function") {
          src.setData(fc);
          return;
        }
        map.addSource(OVERLAY_SRC_ID, { type: "geojson", data: fc });
        map.addLayer({
          id: OVERLAY_FILL_ID,
          type: "fill",
          source: OVERLAY_SRC_ID,
          paint: { "fill-color": "#38bdf8", "fill-opacity": 0.16 },
        });
        map.addLayer({
          id: OVERLAY_LINE_ID,
          type: "line",
          source: OVERLAY_SRC_ID,
          paint: { "line-color": "#38bdf8", "line-width": 2 },
        });
      } catch (_) {}
    };
    if (typeof map.isStyleLoaded === "function" && !map.isStyleLoaded()) {
      map.once?.("load", apply);
    } else {
      apply();
    }
  }

  #clearPolygon() {
    const map = this.#map;
    if (!map || typeof map.getSource !== "function") return;
    try {
      const src = map.getSource(OVERLAY_SRC_ID);
      if (src && typeof src.setData === "function") {
        src.setData({ type: "FeatureCollection", features: [] });
      }
    } catch (_) {}
  }

  #placeMarker(lon, lat) {
    if (!this.#opts.marker || !this.#map) return;
    const ml = this.#opts.maplibre || (typeof globalThis !== "undefined" ? globalThis.maplibregl : null);
    if (!ml || typeof ml.Marker !== "function") return;
    if (!this.#marker) {
      this.#marker = new ml.Marker().setLngLat([lon, lat]).addTo(this.#map);
    } else {
      this.#marker.setLngLat([lon, lat]);
    }
  }

  #removeMarker() {
    if (this.#marker && typeof this.#marker.remove === "function") {
      this.#marker.remove();
    }
    this.#marker = null;
  }

  #closeDropdown() {
    if (this.#dropdown) this.#dropdown.classList.remove("open");
  }
}

export default TexspaceControl;
