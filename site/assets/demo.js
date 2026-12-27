import { Texspace } from "/sdk/index.js?v=41";

const TXG_URL = "https://shards.texspace.dev/txg/v4";

const SAMPLE_BATCH = [
  "10 Downing Street, London, SW1A 2AA",
  "350 5th Ave Apt 4B, New York, NY 10118",
  "4865 Mission St, San Francisco, CA 94112",
  "4865 Mission St 94112 Sacramento",
  "1600 Pennsylvania Ave NW, Washington, DC 20500",
  "Friedrichstraße 43, 10117 Berlin",
  "99 Rue de Rivoli, 75001 Paris",
  "Damrak 1, 1012 LG Amsterdam",
  "Bahnhofstrasse 1, 8001 Zurich",
  "Shinjuku, Tokyo",
  "200 George Street, Sydney",
  "290 Bremner Blvd, Toronto",
  "SFO",
  "LHR",
  "99999 Qzxwvut Pkwy, Nonexistentia",
];

const esc = (s) =>
  String(s ?? "").replace(/[&<>"']/g, (c) => ({
    "&": "&amp;",
    "<": "&lt;",
    ">": "&gt;",
    '"': "&quot;",
    "'": "&#39;",
  }[c]));

function renderHighlighted(label, highlights) {
  if (!Array.isArray(highlights) || highlights.length === 0) return esc(label);
  const chars = Array.from(String(label || ""));
  let out = "";
  let pos = 0;
  for (const [start, end] of highlights) {
    const s = Math.max(pos, Math.min(chars.length, start));
    const e = Math.max(s, Math.min(chars.length, end));
    if (s > pos) out += esc(chars.slice(pos, s).join(""));
    if (e > s) out += `<mark>${esc(chars.slice(s, e).join(""))}</mark>`;
    pos = e;
  }
  if (pos < chars.length) out += esc(chars.slice(pos).join(""));
  return out;
}

function isLightTheme() {
  return document.documentElement.getAttribute("data-theme") === "light";
}

function mapStyleForTheme() {
  return isLightTheme()
    ? "https://tiles.openfreemap.org/styles/liberty"
    : "https://tiles.openfreemap.org/styles/dark";
}

function fallbackStyleForTheme() {
  return isLightTheme()
    ? "https://tiles.openfreemap.org/styles/positron"
    : "https://tiles.openfreemap.org/styles/fiord";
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

function zoomForHit(r) {
  if (typeof r?.zoom === "number" && Number.isFinite(r.zoom)) return r.zoom;
  const lvl = r?.layer || r?.match_level;
  switch (lvl) {
    case "country": return 4.5;
    case "region":
    case "state":
    case "fallback_region": return 6.5;
    case "county":
    case "macrocounty": return 9.0;
    case "locality":
    case "city":
    case "fallback_locality": return 11.0;
    case "borough":
    case "macrohood":
    case "localadmin": return 12.0;
    case "neighbourhood":
    case "microhood":
    case "postalcode":
    case "fallback_postalcode":
    case "po_box": return 13.5;
    case "venue":
    case "landmark":
    case "campus":
    case "poi": return 14.5;
    case "street":
    case "intersection": return 15.2;
    default: return 16.2;
  }
}

function levelBadgeClass(lvl, shardId) {
  if (shardId === "direct") return "b-amber";
  if (lvl === "parcel" || lvl === "parcel_apn" || lvl === "rooftop" || lvl === "address") return "b-rooftop";
  if (lvl === "interpolated" || lvl === "interpolated_building") return "b-bldg";
  if (lvl === "po_box") return "b-amber";
  return "b-poi";
}

function pinClassForLevel(lvl, shardId) {
  if (shardId === "direct") return "pin-direct";
  if (lvl === "parcel" || lvl === "parcel_apn" || lvl === "rooftop" || lvl === "address") return "pin-rooftop";
  if (lvl === "interpolated" || lvl === "interpolated_building") return "pin-interp";
  return "pin-poi";
}

function fmtBytes(bytes) {
  const b = Number(bytes || 0);
  if (b >= 1024 * 1024) return `${(b / (1024 * 1024)).toFixed(1)} MB`;
  return `${Math.round(b / 1024)} KB`;
}

function fmtDist(m) {
  const n = Number(m);
  if (!Number.isFinite(n)) return "";
  return n >= 1000 ? `${(n / 1000).toFixed(2)} km` : `${Math.round(n)} m`;
}

function compass(deg) {
  if (typeof deg !== "number" || !Number.isFinite(deg)) return "";
  const dirs = ["N", "NE", "E", "SE", "S", "SW", "W", "NW"];
  return dirs[Math.round((((deg % 360) + 360) % 360) / 45) % 8];
}

// ---------------------------------------------------------------------------
// MapLibre GL JS setup (synced with site light/dark theme)
// ---------------------------------------------------------------------------
let currentStyle = mapStyleForTheme();
let triedFallback = false;
let lastOverlayGeometry = null;
let markers = [];

const map = new window.maplibregl.Map({
  container: "map",
  style: currentStyle,
  center: [-0.12764, 51.5034],
  zoom: 15.2,
});
map.addControl(new window.maplibregl.NavigationControl(), "top-left");

map.on("error", () => {
  if (!triedFallback) {
    triedFallback = true;
    map.setStyle(fallbackStyleForTheme());
  }
});

map.on("style.load", () => {
  if (lastOverlayGeometry) drawPolygonOverlay(lastOverlayGeometry);
});

window.addEventListener("texspace:themechange", () => {
  const nextStyle = mapStyleForTheme();
  if (nextStyle !== currentStyle) {
    currentStyle = nextStyle;
    triedFallback = false;
    map.setStyle(nextStyle);
  }
});

const OVERLAY_SRC = "texspace-demo-overlay-src";
const OVERLAY_FILL = "texspace-demo-overlay-fill";
const OVERLAY_LINE = "texspace-demo-overlay-line";

function clearOverlay() {
  lastOverlayGeometry = null;
  if (!map.isStyleLoaded()) return;
  try {
    const src = map.getSource(OVERLAY_SRC);
    if (src) src.setData({ type: "FeatureCollection", features: [] });
  } catch (_) {}
}

function drawPolygonOverlay(geomOrRing) {
  const geometry =
    Array.isArray(geomOrRing) && geomOrRing.length >= 4
      ? { type: "Polygon", coordinates: [geomOrRing] }
      : geomOrRing && typeof geomOrRing === "object" && geomOrRing.type
        ? geomOrRing
        : null;
  lastOverlayGeometry = geometry;
  if (!geometry) {
    clearOverlay();
    return;
  }
  const fc = {
    type: "FeatureCollection",
    features: [{ type: "Feature", geometry, properties: {} }],
  };
  const apply = () => {
    try {
      const src = map.getSource(OVERLAY_SRC);
      if (src) {
        src.setData(fc);
        return;
      }
      map.addSource(OVERLAY_SRC, { type: "geojson", data: fc });
      map.addLayer({
        id: OVERLAY_FILL,
        type: "fill",
        source: OVERLAY_SRC,
        paint: { "fill-color": "#38bdf8", "fill-opacity": 0.16 },
      });
      map.addLayer({
        id: OVERLAY_LINE,
        type: "line",
        source: OVERLAY_SRC,
        paint: { "line-color": "#38bdf8", "line-width": 2 },
      });
    } catch (_) {}
  };
  if (!map.isStyleLoaded()) {
    map.once("load", apply);
  } else {
    apply();
  }
}

function clearMarkers() {
  markers.forEach((m) => m.remove());
  markers = [];
  clearOverlay();
}

function addPin(lat, lon, cls, popupHtml, textLabel = "") {
  const el = document.createElement("div");
  el.className = textLabel ? cls : `pin-marker ${cls}`;
  if (textLabel) el.textContent = textLabel;
  const popup = new window.maplibregl.Popup({ offset: 14, closeButton: false }).setHTML(
    `<div style="color:#0f172a;font-size:12px;line-height:1.4;max-width:260px;">${popupHtml}</div>`
  );
  const m = new window.maplibregl.Marker({ element: el })
    .setLngLat([lon, lat])
    .setPopup(popup)
    .addTo(map);
  markers.push(m);
  return m;
}

function focusHitCamera(r) {
  if (!r || typeof r.lat !== "number" || typeof r.lon !== "number") return;
  const overlay =
    r.geometry ||
    r.parcel_geometry ||
    (Array.isArray(r.polygon) && r.polygon.length >= 4 ? r.polygon : null);
  if (overlay) {
    drawPolygonOverlay(overlay);
  } else {
    clearOverlay();
  }
  const cur = map.getCenter();
  const nearby = Math.abs(cur.lat - r.lat) < 0.5 && Math.abs(cur.lng - r.lon) < 0.5;
  if (isValidBbox(r.bbox)) {
    const [minLat, minLon, maxLat, maxLon] = r.bbox;
    map.fitBounds(
      [
        [minLon, minLat],
        [maxLon, maxLat],
      ],
      { padding: 64, maxZoom: 17, duration: nearby ? 450 : 0 }
    );
    return;
  }
  const zoom = zoomForHit(r);
  if (nearby) {
    map.easeTo({ center: [r.lon, r.lat], zoom, duration: 450, essential: true });
  } else {
    map.jumpTo({ center: [r.lon, r.lat], zoom });
  }
}

// ---------------------------------------------------------------------------
// Serverless TXG v4 WASM Client
// ---------------------------------------------------------------------------
const metaDot = document.getElementById("meta-dot");
const metaText = document.getElementById("meta-text");
let geoPromise = null;

function getClient() {
  if (!geoPromise) {
    geoPromise = Texspace.open(TXG_URL)
      .then((client) => {
        metaDot.classList.remove("err");
        metaText.textContent = "HTTP 206 · ready";
        return client;
      })
      .catch((err) => {
        metaDot.classList.add("err");
        metaText.textContent = "WASM error";
        geoPromise = null;
        throw err;
      });
  }
  return geoPromise;
}

// ---------------------------------------------------------------------------
// Bidirectional Spatial Inspector (S2 / H3 / Geohash / Plus Code / tz.txg)
// ---------------------------------------------------------------------------
const inspectorEl = document.getElementById("inspector");
const inspTitle = document.getElementById("insp-title");
const inspTz = document.getElementById("insp-tz");
const inspGrid = document.getElementById("insp-grid");
const btnInspect = document.getElementById("btn-inspect");
let lastPoint = { lat: 51.5034, lon: -0.12764 };

async function updateInspector(lat, lon) {
  lastPoint = { lat, lon };
  if (!inspectorEl.classList.contains("open")) return;
  try {
    const geo = await getClient();
    const enc = geo.encodeSpatial(lat, lon);
    if (!enc) return;
    inspTitle.textContent = `${lat.toFixed(5)}, ${lon.toFixed(5)} · click any cell to render polygon & copy`;
    const cells = [
      { k: "S2 L10", v: `s2:${enc.s2_l10}`, draw: true },
      { k: "S2 L13", v: `s2:${enc.s2_l13}`, draw: true },
      { k: "S2 L16", v: `s2:${enc.s2_l16}`, draw: true },
      { k: "H3 R5", v: enc.h3_r5, draw: true },
      { k: "H3 R7", v: enc.h3_r7, draw: true },
      { k: "H3 R9", v: enc.h3_r9, draw: true },
      { k: "Geohash", v: `gh:${enc.geohash_8}`, draw: true },
      { k: "Plus Code", v: enc.plus_code, draw: true },
      { k: "Tile z14", v: enc.tile_z14, draw: true },
      { k: "Quadkey", v: `qk:${enc.quadkey_12}`, draw: true },
      { k: "DMS", v: enc.dms, draw: false },
      { k: "WKT", v: enc.wkt, draw: false },
    ];
    inspGrid.innerHTML = cells
      .map(
        (c, idx) =>
          `<button type="button" class="icell" data-idx="${idx}"><b>${esc(c.k)}</b>${esc(c.v)}</button>`
      )
      .join("");
    inspGrid.querySelectorAll(".icell").forEach((btn) => {
      btn.addEventListener("click", () => {
        const c = cells[Number(btn.dataset.idx)];
        try { navigator.clipboard?.writeText(c.v); } catch (_) {}
        if (c.draw) {
          const loc = geo.parseDirect(c.v);
          if (loc?.polygon) {
            drawPolygonOverlay(loc.polygon);
            if (isValidBbox(loc.bbox)) {
              map.fitBounds(
                [
                  [loc.bbox[1], loc.bbox[0]],
                  [loc.bbox[3], loc.bbox[2]],
                ],
                { padding: 64, maxZoom: 17, duration: 350 }
              );
            }
          }
        }
        inspTitle.textContent = `Copied ${c.v}${c.draw ? " · rendered cell polygon" : ""}`;
      });
    });

    inspTz.textContent = "loading tz.txg...";
    geo
      .timezone(lat, lon)
      .then((tz) => {
        if (lastPoint.lat !== lat || lastPoint.lon !== lon) return;
        inspTz.textContent = `${tz.tzid} (${tz.abbreviation} ${tz.utc_offset})`;
      })
      .catch(() => {
        inspTz.textContent = "";
      });
  } catch (_) {}
}

btnInspect.addEventListener("click", () => {
  const open = inspectorEl.classList.toggle("open");
  btnInspect.classList.toggle("active", open);
  if (open) updateInspector(lastPoint.lat, lastPoint.lon);
});

// ---------------------------------------------------------------------------
// Tabs
// ---------------------------------------------------------------------------
function activateTab(tabName) {
  document.querySelectorAll(".demo-tab").forEach((b) => {
    const active = b.dataset.tab === tabName;
    b.classList.toggle("active", active);
    b.setAttribute("aria-selected", active ? "true" : "false");
  });
  document.querySelectorAll(".demo-pane").forEach((p) => {
    p.classList.toggle("active", p.id === `pane-${tabName}`);
  });
}

document.querySelectorAll(".demo-tab").forEach((btn) => {
  btn.addEventListener("click", () => activateTab(btn.dataset.tab));
});

// ---------------------------------------------------------------------------
// JSON & JS Snippet Inspector
// ---------------------------------------------------------------------------
let lastJsonObj = null;
let lastJsSnippet = "";

function showJson(obj, jsSnippet) {
  lastJsonObj = obj;
  lastJsSnippet = jsSnippet;
  document.getElementById("search-json-box").style.display = "block";
  document.getElementById("search-json").textContent = JSON.stringify(obj, null, 2);
}

function wireCopyAct(id, getText) {
  const el = document.getElementById(id);
  if (!el) return;
  el.addEventListener("click", (e) => {
    e.preventDefault();
    e.stopPropagation();
    const orig = el.textContent;
    navigator.clipboard?.writeText(getText()).catch(() => {});
    el.textContent = "Copied!";
    setTimeout(() => { el.textContent = orig; }, 1200);
  });
}
wireCopyAct("copy-json", () => JSON.stringify(lastJsonObj, null, 2));
wireCopyAct("copy-js", () => lastJsSnippet);

// ---------------------------------------------------------------------------
// Shared Result Cards Renderer
// ---------------------------------------------------------------------------
function renderResultCards(results, containerId = "search-results") {
  const box = document.getElementById(containerId);
  if (!results.length) {
    box.innerHTML = `<div class="empty-state"><strong>Honest Abstention (0 results)</strong><br/>texspace refused to hallucinate a fake street or impossible house number.</div>`;
    return;
  }
  box.innerHTML = results
    .map((r, i) => {
      const conflicts = r.conflicting_tokens || r.field_conflicts || [];
      const lvl = r.match_level || r.layer || "match";
      const distBadge =
        r.distance_m != null
          ? `<span class="badge">${esc(fmtDist(r.distance_m))}${r.bearing_deg != null ? " " + esc(compass(r.bearing_deg)) : ""}</span>`
          : "";
      return `<div class="card ${i === 0 ? "selected" : ""}" data-idx="${i}">
        <div class="card-top">
          <div class="card-title">${esc(r.label)}</div>
          <span class="badge ${levelBadgeClass(lvl, r.shard_id)}">${esc(lvl)}</span>
        </div>
        <div class="badges">
          ${r.shard_id ? `<span class="badge">${esc(r.shard_id)}</span>` : ""}
          ${r.unit ? `<span class="badge b-amber">${esc(r.unit)}</span>` : ""}
          ${r.apn ? `<span class="badge">APN ${esc(r.apn)}</span>` : ""}
          ${r.confidence != null ? `<span class="badge">conf ${(r.confidence * 100).toFixed(0)}%</span>` : ""}
          ${distBadge}
          ${conflicts.length ? `<span class="badge b-warn">conflicts: ${esc(conflicts.join(", "))}</span>` : ""}
        </div>
        <div class="coords">${Number(r.lat).toFixed(6)}, ${Number(r.lon).toFixed(6)}</div>
      </div>`;
    })
    .join("");

  box.querySelectorAll(".card").forEach((el) => {
    el.addEventListener("click", () => {
      const r = results[Number(el.dataset.idx)];
      box.querySelectorAll(".card").forEach((c) => c.classList.remove("selected"));
      el.classList.add("selected");
      map.stop();
      focusHitCamera(r);
      updateInspector(r.lat, r.lon);
    });
  });
}

// ---------------------------------------------------------------------------
// TAB 1: SEARCH, AUTOCOMPLETE & REVERSE
// ---------------------------------------------------------------------------
const qInput = document.getElementById("q-input");
const qFocus = document.getElementById("q-focus");
const acList = document.getElementById("ac-list");
let searchSeq = 0;
let acSeq = 0;
let acTimer = null;
let acItems = [];
let acLastResp = null;
let acActiveIdx = -1;

function getFocusOption() {
  if (!qFocus?.checked) return undefined;
  const c = map.getCenter();
  return c && Number.isFinite(c.lat) && Number.isFinite(c.lng) ? [c.lat, c.lng] : undefined;
}

function closeAc() {
  acList.classList.remove("open");
  acItems = [];
  acActiveIdx = -1;
}

function syncAcHighlight() {
  acList.querySelectorAll(".ac-item").forEach((el, idx) => {
    el.classList.toggle("active", idx === acActiveIdx);
  });
}

function showMetrics(resp, top, isReverse = false) {
  const rs = resp?.range_stats || {};
  document.getElementById("search-metrics").style.display = "grid";
  document.getElementById("m-ms").textContent = `${Math.round(resp.elapsed_ms ?? 0)} ms`;
  document.getElementById("m-io").textContent = `${rs.rtt_rounds ?? 0} RTT · ${fmtBytes(rs.bytes_fetched)}`;
  document.getElementById("m-lvl").textContent = top ? (top.match_level || top.layer) : "abstain";
  document.getElementById("m-conf-k").textContent = isReverse ? "Dist" : "Conf";
  document.getElementById("m-conf").textContent = isReverse
    ? top && top.distance_m != null
      ? fmtDist(top.distance_m)
      : "—"
    : top && top.confidence != null
      ? `${(top.confidence * 100).toFixed(0)}%`
      : "0%";
}

async function runReverse(lat, lon, moveCamera = false) {
  const seq = ++searchSeq;
  activateTab("search");
  closeAc();
  metaText.textContent = "reversing...";
  try {
    const geo = await getClient();
    const resp = await geo.reverse(lat, lon, { limit: 5 });
    if (seq !== searchSeq) return;
    metaText.textContent = "HTTP 206 · ready";
    const results = resp.results || [];
    const top = results[0];
    showMetrics(resp, top, true);
    renderResultCards(results);
    showJson(
      resp,
      `import { Texspace } from "texspace";\nconst geo = await Texspace.open("${TXG_URL}");\nconst res = await geo.reverse(${lat.toFixed(6)}, ${lon.toFixed(6)}, { limit: 5 });`
    );
    clearMarkers();
    const pin = addPin(
      lat,
      lon,
      top ? pinClassForLevel(top.match_level || top.layer, top.shard_id) : "pin-direct",
      top
        ? `<strong>${esc(top.label)}</strong><br/><code>${esc(top.match_level || top.layer)}</code> · ${fmtDist(top.distance_m)}`
        : `<strong>${lat.toFixed(5)}, ${lon.toFixed(5)}</strong><br/>No nearby entity`
    );
    pin.togglePopup();
    if (moveCamera) {
      map.easeTo({ center: [lon, lat], zoom: 16.0, duration: 450, essential: true });
    }
    updateInspector(lat, lon);
  } catch (err) {
    if (seq !== searchSeq) return;
    metaDot.classList.add("err");
    metaText.textContent = "error";
    document.getElementById("search-results").innerHTML = `<div class="empty-state">${esc(err?.message || err)}</div>`;
  }
}

async function runSearch(qText, { updateUrl = true } = {}) {
  const q = (qText ?? qInput.value).trim();
  if (!q) return;
  qInput.value = q;
  closeAc();

  if (updateUrl) {
    try {
      const next = new URL(window.location.href);
      next.searchParams.set("q", q);
      window.history.replaceState(null, "", next.pathname + next.search);
    } catch (_) {}
  }

  // Raw "lat, lon" runs serverless reverse geocoding directly
  const coordMatch = /^\s*(-?\d+(?:\.\d+)?)\s*,\s*(-?\d+(?:\.\d+)?)\s*$/.exec(q);
  if (coordMatch) {
    const la = parseFloat(coordMatch[1]);
    const lo = parseFloat(coordMatch[2]);
    if (Math.abs(la) <= 90 && Math.abs(lo) <= 180) {
      await runReverse(la, lo, true);
      return;
    }
  }

  const seq = ++searchSeq;
  metaText.textContent = "fetching HTTP 206...";
  try {
    const geo = await getClient();
    const focus = getFocusOption();
    const resp = await geo.search(q, { limit: 5, focus });
    if (seq !== searchSeq) return;
    metaText.textContent = "HTTP 206 · ready";
    const results = resp.results || [];
    const top = results[0];

    showMetrics(resp, top, false);
    renderResultCards(results);
    const focusArg = focus ? `, focus: [${focus[0].toFixed(4)}, ${focus[1].toFixed(4)}]` : "";
    showJson(
      resp,
      `import { Texspace } from "texspace";\nconst geo = await Texspace.open("${TXG_URL}");\nconst res = await geo.search(${JSON.stringify(q)}, { limit: 5${focusArg} });`
    );

    clearMarkers();
    if (top) {
      results.forEach((r, i) => {
        const cls = i === 0 ? pinClassForLevel(r.match_level || r.layer, r.shard_id) : "pin-secondary";
        const m = addPin(
          r.lat,
          r.lon,
          cls,
          `<strong>${esc(r.label)}</strong><br/><code>${esc(r.match_level || r.layer)}</code>${r.unit ? " · " + esc(r.unit) : ""}<br/>conf ${(r.confidence * 100).toFixed(0)}%`
        );
        if (i === 0) m.togglePopup();
      });
      focusHitCamera(top);
      updateInspector(top.lat, top.lon);
    }
  } catch (err) {
    if (seq !== searchSeq) return;
    metaDot.classList.add("err");
    metaText.textContent = "error";
    document.getElementById("search-results").innerHTML = `<div class="empty-state">${esc(err?.message || err)}</div>`;
  }
}

document.getElementById("q-go").addEventListener("click", () => runSearch());

qInput.addEventListener("keydown", (e) => {
  if (e.key === "ArrowDown" && acItems.length) {
    e.preventDefault();
    acActiveIdx = (acActiveIdx + 1) % acItems.length;
    syncAcHighlight();
  } else if (e.key === "ArrowUp" && acItems.length) {
    e.preventDefault();
    acActiveIdx = (acActiveIdx - 1 + acItems.length) % acItems.length;
    syncAcHighlight();
  } else if (e.key === "Enter") {
    e.preventDefault();
    if (acActiveIdx >= 0 && acItems[acActiveIdx]) {
      selectAcHit(acItems[acActiveIdx]);
    } else {
      runSearch();
    }
  } else if (e.key === "Escape") {
    closeAc();
  }
});

function selectAcHit(hit) {
  qInput.value = hit.label;
  const resp = acLastResp;
  closeAc();
  try {
    const next = new URL(window.location.href);
    next.searchParams.set("q", hit.label);
    window.history.replaceState(null, "", next.pathname + next.search);
  } catch (_) {}
  if (resp) {
    showMetrics(resp, hit, false);
    showJson(
      { ...resp, results: [hit] },
      `import { Texspace } from "texspace";\nconst geo = await Texspace.open("${TXG_URL}");\nconst res = await geo.search(${JSON.stringify(hit.label)}, { limit: 5 });`
    );
  }
  clearMarkers();
  const m = addPin(
    hit.lat,
    hit.lon,
    pinClassForLevel(hit.match_level || hit.layer, hit.shard_id),
    `<strong>${esc(hit.label)}</strong><br/><code>${esc(hit.match_level || hit.layer)}</code>`
  );
  m.togglePopup();
  focusHitCamera(hit);
  updateInspector(hit.lat, hit.lon);
  renderResultCards([hit]);
}

qInput.addEventListener("input", (e) => {
  clearTimeout(acTimer);
  const v = e.target.value.trim();
  if (v.length < 2) {
    closeAc();
    return;
  }
  const seq = ++acSeq;
  acTimer = setTimeout(async () => {
    try {
      const geo = await getClient();
      const focus = getFocusOption();
      const isIata = /^[a-zA-Z]{3}$/.test(v);
      const resp = isIata
        ? await geo.search(v, { limit: 5, focus })
        : await geo.autocomplete(v, { limit: 5, focus });
      if (seq !== acSeq) return;
      const items = resp.results || [];
      if (!items.length) {
        closeAc();
        return;
      }
      acItems = items;
      acLastResp = resp;
      acActiveIdx = -1;
      const rs = resp.range_stats || {};
      acList.innerHTML =
        items
          .map(
            (it, idx) =>
              `<div class="ac-item" data-idx="${idx}" role="option">
                <span class="ac-label">${renderHighlighted(it.label, it.highlights)}</span>
                <span class="ac-meta">${esc(it.match_level || it.layer)}</span>
              </div>`
          )
          .join("") +
        `<div class="ac-foot"><span>HTTP 206 · ${rs.rtt_rounds ?? 0} RTT · ${fmtBytes(rs.bytes_fetched)} · ${Math.round(resp.elapsed_ms ?? 0)} ms</span><span>Enter for full search</span></div>`;
      acList.classList.add("open");
      acList.querySelectorAll(".ac-item").forEach((el) => {
        el.addEventListener("mousedown", (ev) => {
          ev.preventDefault();
          selectAcHit(acItems[Number(el.dataset.idx)]);
        });
      });
    } catch (_) {}
  }, 110);
});

document.addEventListener("click", (e) => {
  if (!e.target.closest(".search-wrap")) closeAc();
});

document.querySelectorAll("#sample-chips .chip").forEach((c) => {
  c.addEventListener("click", () => runSearch(c.dataset.q));
});

// Map hover coords + click reverse geocode
map.on("mousemove", (e) => {
  document.getElementById("hud-coord").textContent = `${e.lngLat.lat.toFixed(5)}, ${e.lngLat.lng.toFixed(5)}`;
});
map.on("click", (e) => {
  runReverse(e.lngLat.lat, e.lngLat.lng, false);
});

// ---------------------------------------------------------------------------
// TAB 2: VERIFY
// ---------------------------------------------------------------------------
async function runVerify(qText) {
  const q = (qText ?? document.getElementById("ver-input").value).trim();
  if (!q) return;
  document.getElementById("ver-input").value = q;
  const out = document.getElementById("ver-results");
  out.innerHTML = `<div class="empty-state">Verifying via HTTP 206 Range...</div>`;
  try {
    const geo = await getClient();
    const v = await geo.verify(q);
    const rs = v.range_stats || {};
    const okCls = v.deliverable ? "b-rooftop" : v.verified ? "b-bldg" : "b-warn";
    const comps = v.components || {};
    const compEntries = Object.entries(comps).filter(([, val]) => val);
    out.innerHTML = `<div class="ver-box">
      <div class="card-top">
        <div class="card-title">${esc(v.label || "Unverified Address")}</div>
        <span class="badge ${okCls}">${esc(v.status)}</span>
      </div>
      <div class="badges">
        <span class="badge ${v.deliverable ? "b-rooftop" : "b-warn"}">${v.deliverable ? "deliverable" : "not deliverable"}</span>
        <span class="badge">precision: ${esc(v.precision)}</span>
        <span class="badge">conf ${(Number(v.confidence || 0) * 100).toFixed(0)}%</span>
        ${v.apn ? `<span class="badge">APN ${esc(v.apn)}</span>` : ""}
        <span class="badge">${Math.round(v.elapsed_ms ?? 0)} ms · ${rs.rtt_rounds ?? 0} RTT · ${fmtBytes(rs.bytes_fetched)}</span>
      </div>
      ${
        Array.isArray(v.formatted_lines) && v.formatted_lines.length
          ? `<div class="ver-lines">${v.formatted_lines.map(esc).join("<br/>")}</div>`
          : ""
      }
      ${
        Array.isArray(v.corrections) && v.corrections.length
          ? `<div class="badges">${v.corrections.map((c) => `<span class="badge b-bldg">correction: ${esc(c)}</span>`).join("")}</div>`
          : ""
      }
      ${
        Array.isArray(v.conflicting_tokens) && v.conflicting_tokens.length
          ? `<div class="badges">${v.conflicting_tokens.map((c) => `<span class="badge b-warn">conflict: ${esc(c)}</span>`).join("")}</div>`
          : ""
      }
      ${
        compEntries.length
          ? `<div class="comp-grid">${compEntries.map(([k, val]) => `<div class="comp-cell"><span>${esc(k)}</span>${esc(val)}</div>`).join("")}</div>`
          : ""
      }
    </div>
    <details class="json-box" open>
      <summary><span>Verify JSON</span></summary>
      <pre class="json-pre">${esc(JSON.stringify(v, null, 2))}</pre>
    </details>`;

    clearMarkers();
    if (typeof v.lat === "number" && typeof v.lon === "number") {
      const m = addPin(
        v.lat,
        v.lon,
        pinClassForLevel(v.precision),
        `<strong>${esc(v.label || q)}</strong><br/><code>${esc(v.status)}</code>`
      );
      m.togglePopup();
      focusHitCamera({ lat: v.lat, lon: v.lon, match_level: v.precision });
      updateInspector(v.lat, v.lon);
    }
  } catch (err) {
    out.innerHTML = `<div class="empty-state">${esc(err?.message || err)}</div>`;
  }
}

document.getElementById("ver-go").addEventListener("click", () => runVerify());
document.getElementById("ver-input").addEventListener("keydown", (e) => {
  if (e.key === "Enter") runVerify();
});
document.querySelectorAll("#ver-chips .chip").forEach((c) => {
  c.addEventListener("click", () => runVerify(c.dataset.q));
});

// ---------------------------------------------------------------------------
// TAB 3: NEARBY & STRUCTURED
// ---------------------------------------------------------------------------
async function runNearby(qText) {
  const q = (qText ?? document.getElementById("nb-input").value).trim();
  if (!q) return;
  document.getElementById("nb-input").value = q;
  const out = document.getElementById("extra-results");
  out.innerHTML = `<div class="empty-state">Running serverless nearby scan...</div>`;
  try {
    const geo = await getClient();
    const resp = await geo.nearby(q, { limit: 10, includePlanet: true });
    const results = resp.results || [];
    renderResultCards(results, "extra-results");
    clearMarkers();
    const bounds = new window.maplibregl.LngLatBounds();
    if (typeof resp.anchor_lat === "number" && typeof resp.anchor_lon === "number") {
      addPin(
        resp.anchor_lat,
        resp.anchor_lon,
        "pin-direct",
        `<strong>Anchor</strong><br/>${esc(resp.anchor_label || q)}`
      );
      bounds.extend([resp.anchor_lon, resp.anchor_lat]);
      updateInspector(resp.anchor_lat, resp.anchor_lon);
    }
    results.forEach((r, i) => {
      addPin(
        r.lat,
        r.lon,
        "pin-num",
        `<strong>#${i + 1} ${esc(r.label)}</strong><br/>${fmtDist(r.distance_m)} ${compass(r.bearing_deg)}`,
        String(i + 1)
      );
      bounds.extend([r.lon, r.lat]);
    });
    if (!bounds.isEmpty()) map.fitBounds(bounds, { padding: 60, maxZoom: 15, duration: 600 });
  } catch (err) {
    out.innerHTML = `<div class="empty-state">${esc(err?.message || err)}</div>`;
  }
}

document.getElementById("nb-go").addEventListener("click", () => runNearby());
document.getElementById("nb-input").addEventListener("keydown", (e) => {
  if (e.key === "Enter") runNearby();
});
document.querySelectorAll(".nb-chip").forEach((c) => {
  c.addEventListener("click", () => runNearby(c.dataset.q));
});

document.getElementById("st-go").addEventListener("click", async () => {
  const out = document.getElementById("extra-results");
  out.innerHTML = `<div class="empty-state">Running structured field geocode...</div>`;
  const fields = {};
  const mapFields = [
    ["st-hn", "housenumber"],
    ["st-st", "street"],
    ["st-unit", "unit"],
    ["st-loc", "locality"],
    ["st-pc", "postcode"],
  ];
  for (const [id, key] of mapFields) {
    const val = document.getElementById(id).value.trim();
    if (val) fields[key] = val;
  }
  try {
    const geo = await getClient();
    const resp = await geo.structured(fields, { limit: 5 });
    const results = resp.results || [];
    renderResultCards(results, "extra-results");
    clearMarkers();
    if (results[0]) {
      const m = addPin(
        results[0].lat,
        results[0].lon,
        pinClassForLevel(results[0].match_level || results[0].layer, results[0].shard_id),
        `<strong>${esc(results[0].label)}</strong><br/><code>${esc(results[0].match_level || results[0].layer)}</code>`
      );
      m.togglePopup();
      focusHitCamera(results[0]);
      updateInspector(results[0].lat, results[0].lon);
    }
  } catch (err) {
    out.innerHTML = `<div class="empty-state">${esc(err?.message || err)}</div>`;
  }
});

// ---------------------------------------------------------------------------
// TAB 4: CLIENT-SIDE BATCH (0 UPLOAD)
// ---------------------------------------------------------------------------
const batchInput = document.getElementById("batch-input");
batchInput.value = SAMPLE_BATCH.join("\n");
let lastBatchRows = [];

document.getElementById("batch-load-sample").addEventListener("click", () => {
  batchInput.value = SAMPLE_BATCH.join("\n");
});

function parseCsvSimple(text) {
  const lines = text.split(/\r?\n/).filter((l) => l.trim().length > 0);
  if (!lines.length) return [];
  const splitRow = (row) => {
    const out = [];
    let cur = "";
    let inQ = false;
    for (let i = 0; i < row.length; i++) {
      const ch = row[i];
      if (ch === '"') {
        if (inQ && row[i + 1] === '"') {
          cur += '"';
          i++;
        } else {
          inQ = !inQ;
        }
      } else if (ch === "," && !inQ) {
        out.push(cur.trim());
        cur = "";
      } else {
        cur += ch;
      }
    }
    out.push(cur.trim());
    return out;
  };
  const first = splitRow(lines[0]);
  const qColIdx = first.findIndex((h) =>
    /^(address|query|full_address|text|location|street_address)$/i.test(h)
  );
  if (qColIdx >= 0 && lines.length > 1) {
    const isLastCol = qColIdx === first.length - 1;
    return lines
      .slice(1)
      .map((l) => {
        const cols = splitRow(l);
        if (isLastCol && cols.length > first.length) {
          return cols.slice(qColIdx).filter(Boolean).join(", ");
        }
        return cols[qColIdx] || "";
      })
      .filter(Boolean);
  }
  return lines;
}

function handleBatchFile(file) {
  if (!file) return;
  const reader = new FileReader();
  reader.onload = () => {
    const queries = parseCsvSimple(String(reader.result || ""));
    batchInput.value = queries.slice(0, 500).join("\n");
    document.getElementById("csv-drop").innerHTML = `Loaded <strong>${esc(file.name)}</strong> (${queries.length.toLocaleString()} rows, local RAM only)`;
  };
  reader.readAsText(file);
}

const dropzone = document.getElementById("csv-drop");
dropzone.addEventListener("click", () => {
  const fi = dropzone.querySelector("#csv-file");
  if (fi) fi.click();
});
document.getElementById("csv-file").addEventListener("change", (e) => handleBatchFile(e.target.files[0]));
dropzone.addEventListener("dragover", (e) => { e.preventDefault(); dropzone.classList.add("drag"); });
dropzone.addEventListener("dragleave", () => dropzone.classList.remove("drag"));
dropzone.addEventListener("drop", (e) => {
  e.preventDefault();
  dropzone.classList.remove("drag");
  handleBatchFile(e.dataTransfer.files[0]);
});

document.getElementById("batch-go").addEventListener("click", async () => {
  const lines = batchInput.value
    .split(/\r?\n/)
    .map((s) => s.trim())
    .filter(Boolean);
  if (!lines.length) return;
  const btn = document.getElementById("batch-go");
  btn.disabled = true;
  btn.textContent = `0 / ${lines.length}...`;
  try {
    const geo = await getClient();
    const resp = await geo.batch(lines.slice(0, 500), {
      limit: 1,
      onProgress: (p) => {
        btn.textContent = `${p.completed} / ${p.total}...`;
      },
    });

    lastBatchRows = resp.results.map((r, idx) => ({
      idx: idx + 1,
      query: r.query,
      top: r.hit,
    }));

    document.getElementById("batch-metrics").style.display = "grid";
    document.getElementById("bm-ms").textContent = `${Math.round(resp.elapsed_ms)} ms`;
    document.getElementById("bm-hit").textContent = `${resp.matched}/${resp.total}`;
    document.getElementById("bm-io").textContent = fmtBytes(resp.range_stats?.bytes_fetched);
    document.getElementById("batch-dl-csv").disabled = false;
    document.getElementById("batch-dl-geojson").disabled = false;

    const tbody = document.getElementById("batch-tbody");
    tbody.innerHTML = lastBatchRows
      .map((row) => {
        const t = row.top;
        return `<tr class="row-click" data-i="${row.idx - 1}">
          <td class="mono muted">${row.idx}</td>
          <td>${esc(row.query)}</td>
          <td>${
            t
              ? `<span class="badge ${levelBadgeClass(t.match_level || t.layer, t.shard_id)}">${esc(t.match_level || t.layer)}</span>${t.unit ? ` <span class="badge b-amber">${esc(t.unit)}</span>` : ""}<div style="margin-top:3px;color:var(--text-2);">${esc(t.label)}</div>`
              : `<span class="badge b-warn">abstain (0)</span>`
          }</td>
        </tr>`;
      })
      .join("");
    document.getElementById("batch-results-wrap").style.display = "block";

    clearMarkers();
    const bounds = new window.maplibregl.LngLatBounds();
    let pinCount = 0;
    lastBatchRows.forEach((row) => {
      if (!row.top) return;
      const t = row.top;
      addPin(
        t.lat,
        t.lon,
        pinClassForLevel(t.match_level || t.layer, t.shard_id),
        `<strong>#${row.idx} ${esc(row.query)}</strong><br/>${esc(t.label)}<br/><code>${esc(t.match_level || t.layer)}</code>`
      );
      bounds.extend([t.lon, t.lat]);
      pinCount++;
    });
    if (pinCount > 0) map.fitBounds(bounds, { padding: 50, maxZoom: 14, duration: 750 });

    tbody.querySelectorAll("tr").forEach((tr) => {
      tr.addEventListener("click", () => {
        const row = lastBatchRows[Number(tr.dataset.i)];
        if (row?.top) {
          focusHitCamera(row.top);
          updateInspector(row.top.lat, row.top.lon);
        }
      });
    });
  } finally {
    btn.disabled = false;
    btn.textContent = "Geocode Batch";
  }
});

function downloadBlob(content, filename, mime) {
  const a = document.createElement("a");
  a.href = URL.createObjectURL(new Blob([content], { type: mime }));
  a.download = filename;
  a.click();
}

document.getElementById("batch-dl-csv").addEventListener("click", () => {
  const qEsc = (v) => `"${String(v ?? "").replace(/"/g, '""')}"`;
  const header = ["query", "label", "lat", "lon", "match_level", "confidence", "housenumber", "unit", "conflicting_tokens"];
  const rows = [header.join(",")];
  lastBatchRows.forEach((r) => {
    const t = r.top;
    rows.push(
      [
        r.query,
        t?.label ?? "",
        t?.lat ?? "",
        t?.lon ?? "",
        t?.match_level ?? "abstain",
        t?.confidence ?? "",
        t?.housenumber ?? "",
        t?.unit ?? "",
        (t?.conflicting_tokens || []).join("|"),
      ]
        .map(qEsc)
        .join(",")
    );
  });
  downloadBlob(rows.join("\n") + "\n", "texspace_batch_results.csv", "text/csv");
});

document.getElementById("batch-dl-geojson").addEventListener("click", () => {
  const fc = {
    type: "FeatureCollection",
    features: lastBatchRows
      .filter((r) => r.top)
      .map((r) => ({
        type: "Feature",
        geometry: { type: "Point", coordinates: [r.top.lon, r.top.lat] },
        properties: {
          query: r.query,
          label: r.top.label,
          match_level: r.top.match_level,
          confidence: r.top.confidence,
          unit: r.top.unit ?? null,
        },
      })),
  };
  downloadBlob(JSON.stringify(fc, null, 2), "texspace_batch_results.geojson", "application/geo+json");
});

// ---------------------------------------------------------------------------
// Initial boot from URL params (?q=... & ?tab=...)
// ---------------------------------------------------------------------------
const urlParams = new URLSearchParams(window.location.search);
const initTab = urlParams.get("tab");
if (initTab && ["search", "verify", "nearby", "batch"].includes(initTab)) {
  activateTab(initTab);
}
const initQ = urlParams.get("q") || "10 Downing Street, London, SW1A 2AA";
runSearch(initQ, { updateUrl: false });
