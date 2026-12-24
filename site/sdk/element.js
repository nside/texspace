/**
 * `texspace/element` — Zero-dependency `<texspace-address-input>` Web Component (Custom Element).
 *
 * Drop-in serverless checkout & address autocomplete powered by static TXG HTTP `206 Partial Content`
 * Range requests in pure-Rust WebAssembly — $0/mo, 0 backend servers, 0 API keys, 0 customer PII uploaded.
 *
 * Works in plain HTML, React, Vue, Svelte, Astro, Shopify, Webflow, Rails, Django, etc.
 *
 * Usage:
 *   <script type="module" src="https://cdn.jsdelivr.net/npm/texspace/element.js"></script>
 *   <form>
 *     <texspace-address-input name="street" verify placeholder="Start typing your address..."></texspace-address-input>
 *     <input name="city" autocomplete="address-level2" />
 *     <input name="state" autocomplete="address-level1" />
 *     <input name="zip" autocomplete="postal-code" />
 *     <input name="country" autocomplete="country-name" />
 *   </form>
 */

import { Texspace } from "./index.js?v=36";

export const DEFAULT_TXG_URL = "https://shards.texspace.dev/txg/v4";
export const DEFAULT_GEOIP_URL = "https://api.texspace.dev/v1/geoip";

const clientPool = new Map();
const geoipPool = new Map();
const GEOIP_STORAGE_PREFIX = "texspace_geoip_v1:";
const GEOIP_TTL_MS = 30 * 60 * 1000;

/**
 * Resolve city-level `[lat, lon]` focus via GeoIP (cached in memory + `sessionStorage` for 30 min).
 * Never sends any address text; gracefully returns `null` if offline or blocked.
 */
export async function resolveGeoipFocus(url = DEFAULT_GEOIP_URL, fetchImpl = null) {
  const endpoint = String(url || "").trim();
  if (!endpoint) return null;

  if (!fetchImpl && geoipPool.has(endpoint)) {
    return geoipPool.get(endpoint);
  }

  const run = (async () => {
    const storageKey = `${GEOIP_STORAGE_PREFIX}${endpoint}`;
    if (!fetchImpl && typeof sessionStorage !== "undefined") {
      try {
        const raw = sessionStorage.getItem(storageKey);
        if (raw) {
          const cached = JSON.parse(raw);
          if (
            cached &&
            typeof cached.lat === "number" &&
            typeof cached.lon === "number" &&
            Date.now() - (cached.ts || 0) < GEOIP_TTL_MS
          ) {
            return cached;
          }
        }
      } catch {
        // Ignore restricted storage contexts
      }
    }

    const fn = fetchImpl || (typeof globalThis.fetch === "function" ? globalThis.fetch : null);
    if (!fn) return null;

    const ac = typeof AbortController !== "undefined" ? new AbortController() : null;
    const timer = ac ? setTimeout(() => ac.abort(), 2500) : null;
    try {
      const resp = await fn(endpoint, ac ? { signal: ac.signal } : undefined);
      if (!resp.ok) return null;
      const d = await resp.json();
      if (!d || d.found === false || typeof d.lat !== "number" || typeof d.lon !== "number") {
        return null;
      }
      const loc = {
        lat: d.lat,
        lon: d.lon,
        city: d.city || "",
        region: d.region || "",
        countryCode: d.country_code || "",
        countryName: d.country_name || "",
        timezone: d.timezone || "",
        label: d.label || [d.city, d.region, d.country_code].filter(Boolean).join(", "),
        ts: Date.now(),
      };
      if (!fetchImpl && typeof sessionStorage !== "undefined") {
        try {
          sessionStorage.setItem(storageKey, JSON.stringify(loc));
        } catch {
          // Ignore quota / private browsing errors
        }
      }
      return loc;
    } catch {
      return null;
    } finally {
      if (timer) clearTimeout(timer);
    }
  })();

  if (!fetchImpl) {
    geoipPool.set(endpoint, run);
  }
  return run;
}

function getSharedClient(src, openOptions) {
  const key = String(src || DEFAULT_TXG_URL).trim();
  const hasCustomOptions = openOptions && Object.keys(openOptions).length > 0;
  if (!hasCustomOptions && clientPool.has(key)) {
    return clientPool.get(key);
  }
  const promise = Texspace.open(key, openOptions || {});
  if (!hasCustomOptions) {
    clientPool.set(key, promise);
    promise.catch(() => {
      if (clientPool.get(key) === promise) clientPool.delete(key);
    });
  }
  return promise;
}

function escapeHtml(s) {
  return String(s ?? "")
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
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

function parseBoolAttr(el, name, defaultVal) {
  if (!el.hasAttribute(name)) return defaultVal;
  const raw = (el.getAttribute(name) || "").trim().toLowerCase();
  if (raw === "false" || raw === "0" || raw === "no" || raw === "off") return false;
  return true;
}

function parseFocusAttr(raw) {
  if (!raw) return undefined;
  const parts = String(raw)
    .split(",")
    .map((x) => parseFloat(x.trim()));
  if (parts.length === 2 && Number.isFinite(parts[0]) && Number.isFinite(parts[1])) {
    return [parts[0], parts[1]];
  }
  return undefined;
}

/**
 * Extract normalized checkout/shipping address fields from a `TxgHit` (and optional `TxgVerifyResponse`).
 */
export function extractAddressDetail(hit, verification = null, rangeStats = null) {
  const hc = hit?.components || {};
  const vc = verification?.components || {};

  const housenumber = vc.housenumber || hit?.housenumber || hc.housenumber || "";
  const street = vc.street || hc.street || "";
  const unit = vc.unit || hit?.unit || hc.unit || "";
  const city = vc.locality || hc.locality || vc.neighbourhood || hc.neighbourhood || "";
  const county = vc.county || hc.county || "";
  const region = vc.region || hc.region || "";
  const postcode = vc.postcode || hit?.postcode || hc.postcode || "";
  const country = vc.country || hc.country || "";
  const countryCode = vc.country_code || ((!vc.country || vc.country === hc.country) && hc.country_code) || "";

  let addressLine1 = "";
  if (housenumber && street) {
    addressLine1 = `${housenumber} ${street}`;
  } else if (street) {
    addressLine1 = street;
  } else if (hit?.name && !["country", "region", "county", "locality", "postalcode"].includes(hit.layer)) {
    addressLine1 = hit.name;
  }

  const addressLine2 = unit;
  const label = verification?.label || hit?.label || "";
  const matchLevel = verification?.precision || hit?.match_level || hit?.layer || "";
  const deliverable =
    typeof verification?.deliverable === "boolean"
      ? verification.deliverable
      : ["parcel", "parcel_apn", "rooftop", "interpolated", "interpolated_building", "address"].includes(
          matchLevel
        );
  const verified =
    typeof verification?.verified === "boolean" ? verification.verified : deliverable;
  const status =
    verification?.status ||
    (deliverable ? `verified_${matchLevel === "parcel" ? "parcel" : matchLevel === "rooftop" ? "rooftop" : "interpolated"}` : matchLevel || "unverified");

  const formattedLines = Array.isArray(verification?.formatted_lines) && verification.formatted_lines.length > 0
    ? verification.formatted_lines
    : [
        [addressLine1, addressLine2].filter(Boolean).join(" "),
        [city, region, postcode].filter(Boolean).join(", "),
        country,
      ].filter(Boolean);

  return {
    label,
    addressLine1,
    addressLine2,
    housenumber,
    street,
    unit,
    city,
    county,
    region,
    postcode,
    country,
    countryCode,
    lat: typeof verification?.lat === "number" ? verification.lat : hit?.lat ?? null,
    lon: typeof verification?.lon === "number" ? verification.lon : hit?.lon ?? null,
    apn: verification?.apn || hit?.apn || "",
    layer: hit?.layer || "",
    matchLevel,
    confidence: typeof verification?.confidence === "number" ? verification.confidence : hit?.confidence ?? 0,
    deliverable,
    verified,
    status,
    formattedLines,
    corrections: verification?.corrections || [],
    conflictingTokens:
      (Array.isArray(verification?.conflicting_tokens) && verification.conflicting_tokens.length > 0
        ? verification.conflicting_tokens
        : hit?.conflicting_tokens) || [],
    hit: hit || null,
    verification: verification || null,
    rangeStats: rangeStats || null,
  };
}

function setNativeControlValue(control, value, fallback) {
  const str = String(value ?? "");
  if (control.tagName === "SELECT") {
    for (const candidate of fallback ? [str, fallback] : [str]) {
      if (!candidate && fallback) continue;
      const lower = candidate.toLowerCase();
      const opt = Array.from(control.options).find(
        (o) => o.value.toLowerCase() === lower || o.text.toLowerCase() === lower
      );
      if (!opt) continue;
      control.value = opt.value;
      control.dispatchEvent(new Event("input", { bubbles: true }));
      control.dispatchEvent(new Event("change", { bubbles: true }));
      return true;
    }
    return false;
  }
  const proto =
    control.tagName === "TEXTAREA"
      ? typeof HTMLTextAreaElement !== "undefined"
        ? HTMLTextAreaElement.prototype
        : null
      : typeof HTMLInputElement !== "undefined"
        ? HTMLInputElement.prototype
        : null;
  const setter = proto ? Object.getOwnPropertyDescriptor(proto, "value")?.set : null;
  if (setter) {
    setter.call(control, str);
  } else {
    control.value = str;
  }
  control.dispatchEvent(new Event("input", { bubbles: true }));
  control.dispatchEvent(new Event("change", { bubbles: true }));
  return true;
}

const AUTOFILL_TOKEN_MAP = {
  "street-address": (d) => [d.addressLine1, d.addressLine2].filter(Boolean).join(" ") || d.label,
  "address-line1": (d) => d.addressLine1 || d.label,
  "address-line2": (d) => d.addressLine2,
  "unit": (d) => d.unit,
  "address-level2": (d) => d.city,
  "city": (d) => d.city,
  "locality": (d) => d.city,
  "address-level1": (d) => d.region,
  "state": (d) => d.region,
  "region": (d) => d.region,
  "county": (d) => d.county,
  "postal-code": (d) => d.postcode,
  "postcode": (d) => d.postcode,
  "zip": (d) => d.postcode,
  "country": (d) => d.countryCode || d.country,
  "country-name": (d) => d.country,
  "lat": (d) => (typeof d.lat === "number" ? d.lat.toFixed(6) : ""),
  "lon": (d) => (typeof d.lon === "number" ? d.lon.toFixed(6) : ""),
  "lng": (d) => (typeof d.lon === "number" ? d.lon.toFixed(6) : ""),
  "apn": (d) => d.apn,
  "label": (d) => d.label,
  "match-level": (d) => d.matchLevel,
  "deliverable": (d) => (d.deliverable ? "true" : "false"),
};

/**
 * Populate sibling inputs in `container` matching standard HTML `autocomplete` or `data-texspace` tokens.
 */
export function autofillFormFields(container, detail, excludeEl = null) {
  if (!container || typeof container.querySelectorAll !== "function" || !detail) return 0;
  let filled = 0;
  const fields = container.querySelectorAll("input, select, textarea");
  for (const field of fields) {
    if (field === excludeEl) continue;
    if (field.disabled || field.readOnly) continue;
    const explicit = (field.getAttribute("data-texspace") || "").trim().toLowerCase();
    const acTokens = (field.getAttribute("autocomplete") || "")
      .trim()
      .toLowerCase()
      .split(/\s+/)
      .filter(Boolean);
    const acLast = acTokens.length > 0 ? acTokens[acTokens.length - 1] : "";
    const token = explicit || acLast;
    const getter = AUTOFILL_TOKEN_MAP[token];
    if (!getter) continue;
    const fallback = token === "country" ? detail.country : token === "country-name" ? detail.countryCode : null;
    if (setNativeControlValue(field, getter(detail), fallback)) filled += 1;
  }
  return filled;
}

const SHADOW_CSS = `
:host {
  display: block;
  position: relative;
  box-sizing: border-box;
  font-family: var(--tx-font, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif);
  font-size: var(--tx-font-size, 14px);
  line-height: 1.4;
  --tx-bg: #ffffff;
  --tx-bg-hover: #f1f5f9;
  --tx-border: #cbd5e1;
  --tx-border-focus: #0284c7;
  --tx-fg: #0f172a;
  --tx-muted: #64748b;
  --tx-accent: #0284c7;
  --tx-radius: 8px;
  --tx-height: 42px;
  --tx-shadow: 0 10px 28px rgba(15, 23, 42, 0.14);
}
:host([data-theme="dark"]) {
  --tx-bg: #0f141d;
  --tx-bg-hover: #182234;
  --tx-border: #263244;
  --tx-border-focus: #38bdf8;
  --tx-fg: #f1f5f9;
  --tx-muted: #94a3b8;
  --tx-accent: #38bdf8;
  --tx-shadow: 0 12px 32px rgba(0, 0, 0, 0.5);
}
*, *::before, *::after { box-sizing: border-box; }
.wrap {
  position: relative;
  display: flex;
  align-items: center;
  background: var(--tx-bg);
  border: 1px solid var(--tx-border);
  border-radius: var(--tx-radius);
  min-height: var(--tx-height);
  padding: 0 10px;
  transition: border-color 0.15s ease, box-shadow 0.15s ease;
}
.wrap:focus-within {
  border-color: var(--tx-border-focus);
  box-shadow: 0 0 0 3px color-mix(in srgb, var(--tx-border-focus) 20%, transparent);
}
.icon {
  flex: 0 0 auto;
  width: 16px;
  height: 16px;
  color: var(--tx-muted);
  margin-right: 8px;
}
.input {
  flex: 1 1 auto;
  width: 100%;
  min-width: 0;
  border: 0;
  outline: 0;
  background: transparent;
  color: var(--tx-fg);
  font: inherit;
  padding: 8px 0;
}
.input::placeholder { color: var(--tx-muted); }
.input:disabled { opacity: 0.6; cursor: not-allowed; }
.spinner {
  flex: 0 0 auto;
  width: 14px;
  height: 14px;
  border: 2px solid color-mix(in srgb, var(--tx-muted) 30%, transparent);
  border-top-color: var(--tx-accent);
  border-radius: 50%;
  margin-left: 6px;
  display: none;
  animation: tx-spin 0.65s linear infinite;
}
.spinner.visible { display: inline-block; }
@keyframes tx-spin { to { transform: rotate(360deg); } }
.clear {
  flex: 0 0 auto;
  border: 0;
  background: transparent;
  color: var(--tx-muted);
  cursor: pointer;
  font-size: 18px;
  line-height: 1;
  padding: 2px 4px;
  margin-left: 4px;
  display: none;
  border-radius: 4px;
}
.clear.visible { display: inline-flex; align-items: center; justify-content: center; }
.clear:hover { color: var(--tx-fg); }
.dropdown {
  position: absolute;
  top: calc(100% + 6px);
  left: 0;
  right: 0;
  z-index: 9999;
  background: var(--tx-bg);
  border: 1px solid var(--tx-border);
  border-radius: var(--tx-radius);
  box-shadow: var(--tx-shadow);
  overflow: hidden;
  display: none;
}
.dropdown.open { display: block; }
.list {
  list-style: none;
  margin: 0;
  padding: 4px 0;
  max-height: 280px;
  overflow-y: auto;
}
.item {
  padding: 9px 12px;
  cursor: pointer;
  display: flex;
  flex-direction: column;
  gap: 2px;
}
.item:hover, .item.active { background: var(--tx-bg-hover); }
.item-label {
  color: var(--tx-fg);
  font-weight: 500;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.item-label mark {
  background: transparent;
  color: var(--tx-accent);
  font-weight: 700;
}
.item-meta {
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 8px;
  font-size: 11.5px;
  color: var(--tx-muted);
}
.badge {
  font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
  font-size: 10.5px;
  padding: 1px 6px;
  border-radius: 4px;
  background: color-mix(in srgb, var(--tx-accent) 14%, transparent);
  color: var(--tx-accent);
}
.footer {
  padding: 6px 12px;
  font-size: 10.5px;
  font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
  color: var(--tx-muted);
  border-top: 1px solid var(--tx-border);
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 8px;
}
`;

const BaseHTMLElement = typeof HTMLElement !== "undefined" ? HTMLElement : class {};

export class TexspaceAddressInputElement extends BaseHTMLElement {
  static formAssociated = true;

  static get observedAttributes() {
    return [
      "src",
      "placeholder",
      "value",
      "name",
      "theme",
      "disabled",
      "required",
      "show-stats",
      "focus",
      "geoip",
      "limit",
      "debounce",
      "min-length",
      "autofill",
      "verify",
      "prefetch",
    ];
  }

  #internals = null;
  #clientPromise = null;
  #customClient = null;
  #openOptions = {};
  #geoipPromise = null;
  #geoipLocation = null;
  #geoipPrefetched = false;
  #input = null;
  #clearBtn = null;
  #spinner = null;
  #dropdown = null;
  #list = null;
  #footer = null;
  #results = [];
  #activeIdx = -1;
  #debounceTimer = null;
  #reqSeq = 0;
  #lastStats = null;
  #lastSelection = null;
  #listId = `tx-list-${Math.random().toString(36).slice(2, 9)}`;
  #mediaQuery = null;
  #onThemeChange = null;
  #onDocClick = null;

  constructor() {
    super();
    if (typeof this.attachInternals === "function") {
      try {
        this.#internals = this.attachInternals();
      } catch {
        this.#internals = null;
      }
    }
    if (typeof this.attachShadow === "function") {
      const shadow = this.attachShadow({ mode: "open" });
      shadow.innerHTML = `
        <style>${SHADOW_CSS}</style>
        <div class="wrap" part="container">
          <svg class="icon" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true">
            <circle cx="9" cy="9" r="6"></circle>
            <path d="M13.5 13.5L18 18" stroke-linecap="round"></path>
          </svg>
          <input
            class="input"
            part="input"
            type="search"
            role="combobox"
            autocomplete="off"
            spellcheck="false"
            aria-autocomplete="list"
            aria-expanded="false"
            aria-controls="${this.#listId}"
          />
          <span class="spinner" aria-hidden="true"></span>
          <button class="clear" part="clear" type="button" aria-label="Clear address">&times;</button>
        </div>
        <div class="dropdown" part="dropdown">
          <ul class="list" id="${this.#listId}" role="listbox"></ul>
          <div class="footer" part="footer"><span></span><span>texspace &middot; 0 servers &middot; $0</span></div>
        </div>
      `;
      this.#input = shadow.querySelector(".input");
      this.#clearBtn = shadow.querySelector(".clear");
      this.#spinner = shadow.querySelector(".spinner");
      this.#dropdown = shadow.querySelector(".dropdown");
      this.#list = shadow.querySelector(".list");
      this.#footer = shadow.querySelector(".footer");
    }
  }

  get src() {
    return this.getAttribute("src") || DEFAULT_TXG_URL;
  }
  set src(v) {
    if (v == null) this.removeAttribute("src");
    else this.setAttribute("src", String(v));
  }

  get value() {
    return this.#input ? this.#input.value : this.getAttribute("value") || "";
  }
  set value(v) {
    const str = String(v ?? "");
    if (this.#input && this.#input.value !== str) {
      this.#input.value = str;
    }
    this.#syncFormValue(str);
    this.#clearBtn?.classList.toggle("visible", str.length > 0);
  }

  get placeholder() {
    return this.getAttribute("placeholder") || "Start typing an address...";
  }
  set placeholder(v) {
    this.setAttribute("placeholder", String(v ?? ""));
  }

  get name() {
    return this.getAttribute("name") || "";
  }
  set name(v) {
    if (v == null) this.removeAttribute("name");
    else this.setAttribute("name", String(v));
  }

  get theme() {
    return this.getAttribute("theme") || "auto";
  }
  set theme(v) {
    this.setAttribute("theme", String(v || "auto"));
  }

  get limit() {
    const n = parseInt(this.getAttribute("limit") || "5", 10);
    return Number.isFinite(n) && n > 0 ? Math.min(n, 20) : 5;
  }
  set limit(v) {
    this.setAttribute("limit", String(v));
  }

  get debounceMs() {
    const n = parseInt(this.getAttribute("debounce") || "120", 10);
    return Number.isFinite(n) && n >= 0 ? n : 120;
  }
  set debounceMs(v) {
    this.setAttribute("debounce", String(v));
  }

  get minLength() {
    const n = parseInt(this.getAttribute("min-length") || "2", 10);
    return Number.isFinite(n) && n >= 1 ? n : 2;
  }
  set minLength(v) {
    this.setAttribute("min-length", String(v));
  }

  get autofill() {
    return parseBoolAttr(this, "autofill", true);
  }
  set autofill(v) {
    this.setAttribute("autofill", v ? "true" : "false");
  }

  get verify() {
    return parseBoolAttr(this, "verify", false);
  }
  set verify(v) {
    if (v) this.setAttribute("verify", "");
    else this.removeAttribute("verify");
  }

  get showStats() {
    return parseBoolAttr(this, "show-stats", true);
  }
  set showStats(v) {
    this.setAttribute("show-stats", v ? "true" : "false");
  }

  get prefetch() {
    return parseBoolAttr(this, "prefetch", true);
  }
  set prefetch(v) {
    this.setAttribute("prefetch", v ? "true" : "false");
  }

  /**
   * Origin-IP proximity focus endpoint (`"auto"` -> `https://api.texspace.dev/v1/geoip`,
   * a custom URL string, or `"off"` / `"false"` to disable). Ignored when explicit `focus="lat,lon"` is set.
   */
  get geoip() {
    if (!this.hasAttribute("geoip")) return false;
    const raw = (this.getAttribute("geoip") || "").trim();
    const low = raw.toLowerCase();
    if (low === "off" || low === "false" || low === "0" || low === "no") return false;
    if (!raw || low === "true" || low === "auto" || low === "on") return DEFAULT_GEOIP_URL;
    return raw;
  }
  set geoip(v) {
    if (v == null || v === false || v === "off" || v === "false") {
      this.setAttribute("geoip", "off");
    } else if (v === true || v === "" || v === "auto") {
      this.setAttribute("geoip", "auto");
    } else {
      this.setAttribute("geoip", String(v));
    }
  }

  get geoipLocation() {
    return this.#geoipLocation;
  }

  get resolvedFocus() {
    const explicit = parseFocusAttr(this.getAttribute("focus"));
    if (explicit) return explicit;
    if (this.#geoipLocation) return [this.#geoipLocation.lat, this.#geoipLocation.lon];
    return null;
  }

  get disabled() {
    return this.hasAttribute("disabled");
  }
  set disabled(v) {
    if (v) this.setAttribute("disabled", "");
    else this.removeAttribute("disabled");
  }

  get required() {
    return this.hasAttribute("required");
  }
  set required(v) {
    if (v) this.setAttribute("required", "");
    else this.removeAttribute("required");
  }

  get client() {
    return this.#customClient;
  }
  set client(c) {
    this.#customClient = c || null;
    this.#clientPromise = c ? Promise.resolve(c) : null;
  }

  get openOptions() {
    return this.#openOptions;
  }
  set openOptions(opts) {
    this.#openOptions = opts || {};
    if (!this.#customClient) this.#clientPromise = null;
  }

  get selectedAddress() {
    return this.#lastSelection;
  }

  connectedCallback() {
    this.#syncAttributes();
    this.#applyTheme();

    if (typeof window !== "undefined" && typeof window.matchMedia === "function") {
      this.#mediaQuery = window.matchMedia("(prefers-color-scheme: dark)");
      this.#onThemeChange = () => this.#applyTheme();
      this.#mediaQuery.addEventListener?.("change", this.#onThemeChange);
    }

    this.#input?.addEventListener("input", this.#handleInput);
    this.#input?.addEventListener("keydown", this.#handleKeyDown);
    this.#input?.addEventListener("focus", this.#handleFocus);
    this.#clearBtn?.addEventListener("click", this.#handleClearClick);

    this.#onDocClick = (ev) => {
      const path = typeof ev.composedPath === "function" ? ev.composedPath() : [];
      if (!path.includes(this)) {
        this.#closeDropdown();
      }
    };
    if (typeof document !== "undefined") {
      document.addEventListener("click", this.#onDocClick);
    }

    if (this.prefetch) {
      this.#kickoffPrefetch();
    }
    this.#kickoffGeoip();
  }

  disconnectedCallback() {
    if (this.#debounceTimer) clearTimeout(this.#debounceTimer);
    if (typeof document !== "undefined" && this.#onDocClick) {
      document.removeEventListener("click", this.#onDocClick);
    }
    if (this.#mediaQuery && this.#onThemeChange) {
      this.#mediaQuery.removeEventListener?.("change", this.#onThemeChange);
    }
    this.#input?.removeEventListener("input", this.#handleInput);
    this.#input?.removeEventListener("keydown", this.#handleKeyDown);
    this.#input?.removeEventListener("focus", this.#handleFocus);
    this.#clearBtn?.removeEventListener("click", this.#handleClearClick);
  }

  attributeChangedCallback(name) {
    if (name === "src" && !this.#customClient) {
      this.#clientPromise = null;
    }
    if (name === "geoip") {
      this.#geoipPromise = null;
      this.#geoipLocation = null;
      this.#geoipPrefetched = false;
      if (this.isConnected) this.#kickoffGeoip();
    }
    this.#syncAttributes();
    if (name === "theme") this.#applyTheme();
  }

  formResetCallback() {
    this.clear(false);
  }

  async getClient() {
    if (!this.#clientPromise) {
      this.#clientPromise = this.#customClient
        ? Promise.resolve(this.#customClient)
        : getSharedClient(this.src, this.#openOptions);
    }
    return this.#clientPromise;
  }

  async warm(items, options) {
    const geo = await this.getClient();
    if (typeof geo.warm === "function") {
      return geo.warm(items, options);
    }
    return { warmed: 0, skipped: Array.isArray(items) ? items.length : 0, elapsed_ms: 0 };
  }

  async query(text, { selectFirst = false } = {}) {
    const q = String(text ?? "");
    this.value = q;
    const resp = await this.#runQuery(q, "search");
    if (selectFirst && resp?.results?.[0]) {
      await this.#selectHit(resp.results[0], q);
    }
    return resp;
  }

  clear(focusInput = true) {
    if (this.#debounceTimer) clearTimeout(this.#debounceTimer);
    this.#reqSeq += 1;
    this.value = "";
    this.#results = [];
    this.#activeIdx = -1;
    this.#lastSelection = null;
    this.#setLoading(false);
    this.#closeDropdown();
    if (focusInput) this.#input?.focus();
    this.dispatchEvent(new CustomEvent("texspace:clear", { bubbles: true, composed: true }));
  }

  focus(options) {
    this.#input?.focus(options);
  }

  #syncAttributes() {
    if (!this.#input) return;
    this.#input.placeholder = this.placeholder;
    this.#input.disabled = this.disabled;
    this.#input.required = this.required;
    const ariaLabel = this.getAttribute("aria-label");
    if (ariaLabel) this.#input.setAttribute("aria-label", ariaLabel);
    if (this.hasAttribute("value") && this.#input.value !== this.getAttribute("value")) {
      const v = this.getAttribute("value") || "";
      this.#input.value = v;
      this.#syncFormValue(v);
      this.#clearBtn?.classList.toggle("visible", v.length > 0);
    }
    if (this.#footer) {
      this.#footer.style.display = this.showStats ? "flex" : "none";
    }
  }

  #syncFormValue(val) {
    if (this.#internals && typeof this.#internals.setFormValue === "function") {
      try {
        this.#internals.setFormValue(val);
      } catch {
        // Ignore non-form-associated contexts
      }
    }
  }

  #applyTheme() {
    const mode = this.theme;
    let resolved = "light";
    if (mode === "dark" || mode === "light") {
      resolved = mode;
    } else if (
      typeof window !== "undefined" &&
      typeof window.matchMedia === "function" &&
      window.matchMedia("(prefers-color-scheme: dark)").matches
    ) {
      resolved = "dark";
    }
    this.setAttribute("data-theme", resolved);
  }

  #kickoffPrefetch() {
    const f = this.resolvedFocus;
    this.getClient()
      .then((geo) => (f ? geo.prefetch(f[0], f[1]) : geo.prefetch()))
      .catch(() => {});
  }

  #kickoffGeoip() {
    if (parseFocusAttr(this.getAttribute("focus"))) return;
    const url = this.geoip;
    if (!url || this.#geoipPromise) return;
    this.#geoipPromise = resolveGeoipFocus(url)
      .then((loc) => {
        if (!loc || this.geoip !== url) return null;
        this.#geoipLocation = loc;
        this.dispatchEvent(
          new CustomEvent("texspace:geoip", { bubbles: true, composed: true, detail: loc })
        );
        if (this.prefetch && !this.#geoipPrefetched && !parseFocusAttr(this.getAttribute("focus"))) {
          this.#geoipPrefetched = true;
          this.getClient()
            .then((geo) => geo.prefetch(loc.lat, loc.lon))
            .catch(() => {});
        }
        return loc;
      })
      .catch(() => null);
  }

  async #resolveFocusForQuery() {
    const explicit = parseFocusAttr(this.getAttribute("focus"));
    if (explicit) return explicit;
    if (this.#geoipLocation) return [this.#geoipLocation.lat, this.#geoipLocation.lon];
    if (!this.geoip) return undefined;
    if (!this.#geoipPromise) this.#kickoffGeoip();
    if (!this.#geoipPromise) return undefined;
    const loc = await Promise.race([
      this.#geoipPromise,
      new Promise((resolve) => setTimeout(() => resolve(null), 200)),
    ]);
    return loc ? [loc.lat, loc.lon] : undefined;
  }

  #setLoading(flag) {
    this.#spinner?.classList.toggle("visible", Boolean(flag));
  }

  #handleClearClick = () => {
    this.clear(true);
  };

  #handleFocus = () => {
    if (this.prefetch) this.#kickoffPrefetch();
    if (this.#results.length > 0) this.#openDropdown();
  };

  #handleInput = () => {
    const val = this.#input.value;
    this.#syncFormValue(val);
    this.#clearBtn?.classList.toggle("visible", val.length > 0);
    this.dispatchEvent(new Event("input", { bubbles: true, composed: true }));

    if (this.#debounceTimer) clearTimeout(this.#debounceTimer);
    if (val.trim().length < this.minLength) {
      this.#results = [];
      this.#activeIdx = -1;
      this.#setLoading(false);
      this.#closeDropdown();
      return;
    }
    const trimmed = val.trim();
    const isIata = /^[a-zA-Z]{3}$/.test(trimmed);
    this.#debounceTimer = setTimeout(() => {
      this.#runQuery(val, isIata ? "search" : "autocomplete");
    }, this.debounceMs);
  };

  #handleKeyDown = (e) => {
    if (e.key === "ArrowDown") {
      if (this.#results.length === 0) return;
      e.preventDefault();
      this.#openDropdown();
      this.#activeIdx = (this.#activeIdx + 1) % this.#results.length;
      this.#syncActiveItem();
    } else if (e.key === "ArrowUp") {
      if (this.#results.length === 0) return;
      e.preventDefault();
      this.#openDropdown();
      this.#activeIdx = (this.#activeIdx - 1 + this.#results.length) % this.#results.length;
      this.#syncActiveItem();
    } else if (e.key === "Enter") {
      if (this.#activeIdx >= 0 && this.#results[this.#activeIdx]) {
        e.preventDefault();
        this.#selectHit(this.#results[this.#activeIdx]);
      } else {
        const val = this.#input.value.trim();
        if (val.length >= this.minLength) {
          e.preventDefault();
          this.#runQuery(val, "search").then((resp) => {
            if (resp?.results?.[0]) {
              this.#selectHit(resp.results[0], val);
            }
          });
        }
      }
    } else if (e.key === "Escape") {
      this.#closeDropdown();
    }
  };

  async #runQuery(text, mode) {
    const seq = ++this.#reqSeq;
    this.#setLoading(true);
    try {
      const [geo, focus] = await Promise.all([this.getClient(), this.#resolveFocusForQuery()]);
      const qOpts = { limit: this.limit, focus };
      let resp =
        mode === "autocomplete"
          ? await geo.autocomplete(text, qOpts)
          : await geo.search(text, qOpts);
      if (seq !== this.#reqSeq) return null;

      if (mode === "autocomplete" && (!resp.results || resp.results.length === 0) && text.trim().length >= 3) {
        resp = await geo.search(text, qOpts);
        if (seq !== this.#reqSeq) return null;
      }

      this.#lastStats = resp?.range_stats
        ? { ...resp.range_stats, elapsed_ms: resp.elapsed_ms }
        : null;
      this.#results = resp.results || [];
      this.#activeIdx = -1;
      this.#renderResults(resp);
      this.dispatchEvent(
        new CustomEvent("texspace:results", { bubbles: true, composed: true, detail: resp })
      );
      return resp;
    } catch (err) {
      if (seq === this.#reqSeq) {
        this.dispatchEvent(
          new CustomEvent("texspace:error", { bubbles: true, composed: true, detail: err })
        );
      }
      return null;
    } finally {
      if (seq === this.#reqSeq) {
        this.#setLoading(false);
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
      li.id = `${this.#listId}-opt-${idx}`;
      li.className = "item" + (idx === this.#activeIdx ? " active" : "");
      li.setAttribute("role", "option");
      li.setAttribute("part", "item");
      li.setAttribute("aria-selected", idx === this.#activeIdx ? "true" : "false");

      const badge = hit.match_level || hit.layer || "";
      const subParts = [];
      if (hit.components?.locality && !hit.label.includes(hit.components.locality)) {
        subParts.push(hit.components.locality);
      }
      if (hit.components?.country) subParts.push(hit.components.country);
      if (hit.apn) subParts.push(`APN ${hit.apn}`);
      const metaRight = subParts.join(" · ") || `${hit.lat.toFixed(4)}, ${hit.lon.toFixed(4)}`;

      li.innerHTML = `
        <span class="item-label">${renderHighlighted(hit.label, hit.highlights)}</span>
        <span class="item-meta">
          <span class="badge" part="badge">${escapeHtml(badge)}</span>
          <span>${escapeHtml(metaRight)}</span>
        </span>
      `;
      li.addEventListener("mousedown", (ev) => {
        ev.preventDefault();
        this.#selectHit(hit);
      });
      this.#list.appendChild(li);
    });

    if (this.showStats && this.#footer && resp?.range_stats) {
      const s = resp.range_stats;
      const kb = (s.bytes_fetched / 1024).toFixed(0);
      const ms = resp.elapsed_ms != null ? `${Math.round(resp.elapsed_ms)} ms` : "";
      this.#footer.firstElementChild.textContent = `HTTP 206 · ${s.rtt_rounds} RTTs · ${kb} KB · ${ms}`;
    }
    this.#openDropdown();
  }

  #syncActiveItem() {
    if (!this.#list) return;
    const items = this.#list.querySelectorAll(".item");
    items.forEach((el, idx) => {
      const active = idx === this.#activeIdx;
      el.classList.toggle("active", active);
      el.setAttribute("aria-selected", active ? "true" : "false");
      if (active) {
        this.#input?.setAttribute("aria-activedescendant", el.id);
        el.scrollIntoView?.({ block: "nearest" });
      }
    });
  }

  async #selectHit(hit, rawQuery = "") {
    this.#closeDropdown();
    const typedBefore = rawQuery || this.value || "";
    const rawDetail = extractAddressDetail(hit, null, this.#lastStats);
    const displayValue = this.autofill && rawDetail.addressLine1 ? rawDetail.addressLine1 : rawDetail.label;
    this.value = displayValue;

    let verification = null;
    if (this.verify) {
      this.#setLoading(true);
      try {
        const [geo, focus] = await Promise.all([this.getClient(), this.#resolveFocusForQuery()]);
        // If user submitted a full query with conflicts or unit, verify the original query first
        // so `corrections` (`corrected_city`, `extracted_unit`) and `conflicting_tokens` are preserved.
        const preferRaw =
          rawQuery.length > 0 ||
          (Array.isArray(hit.conflicting_tokens) && hit.conflicting_tokens.length > 0 && typedBefore.trim().length > 0);
        const canonicalVerify =
          hit.unit && !hit.label.toLowerCase().includes(hit.unit.toLowerCase())
            ? `${rawDetail.addressLine1 || hit.name} ${hit.unit}, ${[rawDetail.city, rawDetail.region, rawDetail.postcode, rawDetail.country].filter(Boolean).join(", ")}`
            : hit.label;
        const primary = await geo.verify(preferRaw ? typedBefore : canonicalVerify, { focus });
        if (preferRaw && primary?.label && hit.label && primary.label !== hit.label) {
          verification = await geo.verify(canonicalVerify, { focus });
        } else {
          verification = primary;
        }
      } catch {
        verification = null;
      } finally {
        this.#setLoading(false);
      }
    }

    const detail = extractAddressDetail(hit, verification, this.#lastStats);
    this.#lastSelection = detail;

    if (this.autofill) {
      const form = this.closest?.("form") || this.#internals?.form || null;
      if (form) {
        autofillFormFields(form, detail, this);
      }
    }

    this.dispatchEvent(new Event("change", { bubbles: true, composed: true }));
    this.dispatchEvent(
      new CustomEvent("texspace:select", {
        bubbles: true,
        composed: true,
        detail,
      })
    );
  }

  #openDropdown() {
    this.#dropdown?.classList.add("open");
    this.#input?.setAttribute("aria-expanded", "true");
  }

  #closeDropdown() {
    this.#dropdown?.classList.remove("open");
    this.#input?.setAttribute("aria-expanded", "false");
    this.#input?.removeAttribute("aria-activedescendant");
  }
}

/**
 * Register `<texspace-address-input>` (or a custom tag name) safely in browser environments.
 */
export function defineTexspaceAddressInput(tagName = "texspace-address-input") {
  if (typeof customElements === "undefined") return false;
  if (!customElements.get(tagName)) {
    customElements.define(tagName, TexspaceAddressInputElement);
  }
  return true;
}

defineTexspaceAddressInput();

export default TexspaceAddressInputElement;
