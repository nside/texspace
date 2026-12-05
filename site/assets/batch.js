/**
 * texspace.dev/batch — 100% Zero-Upload Private Browser Batch Geocoder
 * Powered by pure-Rust WebAssembly + HTTP 206 Partial Content against static TXG v2 + tz.txg.
 */

const TXG_BASE = "https://shards.texspace.dev/txg/v3";
const WASM_JS_URL = new URL("../wasm/texspace_wasm.js?v=28", import.meta.url).href;
const WASM_BIN_URL = new URL("../wasm/texspace_wasm_bg.wasm?v=28", import.meta.url).href;

const SAMPLE_CSV = `name,address
10 Downing Street,10 Downing Street, London, SW1A 2AA
Mission District SF,4865 Mission St Apt 4B, San Francisco, CA 94112
Palo Alto Midtown,2750 Middlefield Rd, Palo Alto, CA 94306
Philly Parcel,1735 Market St, Philadelphia, PA 19103
Phoenix Parcel,11350 W Civic Center Dr, Avondale, AZ 85323
Montreal Postcode,H3B 2Y5
Amsterdam Postcode,1012 JS
Sao Paulo Paulista,Avenida Paulista 1578, São Paulo 01310-200
Berlin Friedrichstr,Friedrichstraße 43, Berlin
Tokyo Shibuya Postcode,150-0001
Montreal Airport,YUL
Quebec City Airport,YQB
San Francisco Airport,SFO
California State,California
France Country,France
Montreal City,Montreal`;

// ---------------------------------------------------------------------------
// WASM + Cached HTTP 206 Range Engine
// ---------------------------------------------------------------------------
let wasmModPromise = null;
let txgClientPromise = null;
let cachePromise = null;
const memCache = new Map();
const MAX_MEM_ENTRIES = 512;
const MAX_MEM_BYTES = 24 * 1024 * 1024;
let memBytes = 0;
const inflightRanges = new Map();

function memGet(key) {
  const val = memCache.get(key);
  if (!val) return null;
  memCache.delete(key);
  memCache.set(key, val);
  return val;
}

function memSet(key, bytes) {
  if (!bytes || bytes.byteLength === 0 || bytes.byteLength > MAX_MEM_BYTES / 2) return;
  const prev = memCache.get(key);
  if (prev) {
    memBytes -= prev.byteLength;
    memCache.delete(key);
  }
  memCache.set(key, bytes);
  memBytes += bytes.byteLength;
  while (memCache.size > MAX_MEM_ENTRIES || memBytes > MAX_MEM_BYTES) {
    const oldestKey = memCache.keys().next().value;
    const oldest = memCache.get(oldestKey);
    memCache.delete(oldestKey);
    if (oldest) memBytes -= oldest.byteLength;
  }
}

async function ensureWasm() {
  if (!wasmModPromise) {
    wasmModPromise = (async () => {
      const mod = await import(WASM_JS_URL);
      await mod.default({ module_or_path: WASM_BIN_URL });
      return mod;
    })();
  }
  return wasmModPromise;
}

async function ensureClient() {
  if (!txgClientPromise) {
    txgClientPromise = (async () => {
      const mod = await ensureWasm();
      return mod.TxgClient.routed("router.txg");
    })();
  }
  return txgClientPromise;
}

function getBrowserCache() {
  if (cachePromise !== null) return cachePromise;
  if (typeof window === "undefined" || !window.caches || typeof Response === "undefined") {
    cachePromise = Promise.resolve(null);
    return cachePromise;
  }
  cachePromise = window.caches.open("texspace-txg-v3").catch(() => null);
  return cachePromise;
}

function fetchRangeBytes(r) {
  const end = r.offset + r.len - 1;
  const url = `${TXG_BASE}/${r.path}`;
  const cacheKey = `${url}?txg_range=${r.offset}-${end}`;

  const memHit = memGet(cacheKey);
  if (memHit) return Promise.resolve(memHit);

  const pending = inflightRanges.get(cacheKey);
  if (pending) return pending;

  const promise = (async () => {
    const browserCache = await getBrowserCache();
    if (browserCache) {
      try {
        const hit = await browserCache.match(cacheKey);
        if (hit) {
          const buf = new Uint8Array(await hit.arrayBuffer());
          memSet(cacheKey, buf);
          return buf;
        }
      } catch (_) {}
    }
    for (let attempt = 0; attempt < 2; attempt++) {
      try {
        const resp = await fetch(url, { headers: { Range: `bytes=${r.offset}-${end}` } });
        if (resp.status !== 206 && resp.status !== 200) {
          throw new Error(`HTTP ${resp.status} for ${r.path}`);
        }
        const buf = new Uint8Array(await resp.arrayBuffer());
        memSet(cacheKey, buf);
        if (browserCache && buf.byteLength > 0) {
          try {
            browserCache
              .put(
                cacheKey,
                new Response(buf.slice().buffer, {
                  status: 200,
                  headers: {
                    "Content-Type": "application/octet-stream",
                    "Cache-Control": "public, max-age=31536000, immutable",
                  },
                })
              )
              .catch(() => {});
          } catch (_) {}
        }
        return buf;
      } catch (err) {
        if (attempt === 1) throw err;
      }
    }
  })();

  inflightRanges.set(cacheKey, promise);
  return promise.finally(() => inflightRanges.delete(cacheKey));
}

async function runStep(client, stepFn) {
  client.beginQuery();
  for (let round = 0; round < 16; round++) {
    const step = JSON.parse(stepFn(client));
    if (step.error) throw new Error(step.error);
    if (step.done) return step.result;
    const fetched = await Promise.all(step.ranges.map(async (r) => [r, await fetchRangeBytes(r)]));
    for (const [r, buf] of fetched) {
      client.provideRange(r.path, r.offset, r.len, r.clamp_eof, buf);
    }
    client.finishRound();
  }
  throw new Error("TXG exceeded max range rounds");
}

// ---------------------------------------------------------------------------
// RFC 4180 CSV / TSV / Plain-Text Parser
// ---------------------------------------------------------------------------
function detectDelimiter(sample) {
  const firstLine = sample.split(/\r?\n/).find((l) => l.trim().length > 0) || "";
  const tabs = (firstLine.match(/\t/g) || []).length;
  const commas = (firstLine.match(/,/g) || []).length;
  if (tabs > 0 && tabs >= commas) return "\t";
  return ",";
}

function parseDelimited(text, delim) {
  const rows = [];
  let row = [];
  let field = "";
  let inQuotes = false;
  for (let i = 0; i < text.length; i++) {
    const c = text[i];
    if (inQuotes) {
      if (c === '"') {
        if (text[i + 1] === '"') {
          field += '"';
          i++;
        } else {
          inQuotes = false;
        }
      } else {
        field += c;
      }
    } else if (c === '"') {
      inQuotes = true;
    } else if (c === delim) {
      row.push(field);
      field = "";
    } else if (c === "\r" || c === "\n") {
      if (c === "\r" && text[i + 1] === "\n") i++;
      row.push(field);
      if (row.some((v) => v.trim().length > 0)) rows.push(row);
      row = [];
      field = "";
    } else {
      field += c;
    }
  }
  if (field.length > 0 || row.length > 0) {
    row.push(field);
    if (row.some((v) => v.trim().length > 0)) rows.push(row);
  }
  return rows;
}

const HEADER_HINTS = /^(id|name|label|address|full_address|street|street_address|addr|city|locality|town|state|province|region|zip|zipcode|postal|postcode|postal_code|country|query|location)$/i;
const ADDR_COL_HINTS = /^(address|full_address|street_address|addr|location|query)$/i;
const MULTI_COL_HINTS = [
  /^(housenumber|house_number|number)$/i,
  /^(street|street_address|address1|addr1|line1)$/i,
  /^(address2|addr2|unit|suite|apt)$/i,
  /^(city|locality|town|municipality)$/i,
  /^(state|province|region|state_code)$/i,
  /^(zip|zipcode|zip_code|postal|postcode|postal_code)$/i,
  /^(country|country_code)$/i,
];

function parseInputTable(rawText) {
  const trimmed = String(rawText || "").trim();
  if (!trimmed) return { headers: ["query"], rows: [], mode: "lines", detectedCols: [0] };

  const lines = trimmed.split(/\r?\n/).filter((l) => l.trim().length > 0);
  const delim = detectDelimiter(trimmed);
  const firstCols = parseDelimited(lines[0], delim)[0] || [];

  const looksLikeHeader =
    firstCols.length >= 2 &&
    lines.length >= 2 &&
    firstCols.some((h) => HEADER_HINTS.test(h.trim()));

  if (!looksLikeHeader) {
    // Plain newline-separated address list (commas inside addresses preserved intact!)
    return {
      headers: ["query"],
      rows: lines.map((l) => [l.trim()]),
      mode: "lines",
      detectedCols: [0],
    };
  }

  const all = parseDelimited(trimmed, delim);
  const headers = all[0].map((h, i) => h.trim() || `col_${i + 1}`);
  const dataRows = all.slice(1).map((r) => {
    const padded = r.slice(0, headers.length);
    while (padded.length < headers.length) padded.push("");
    return padded;
  });

  // Check for single explicit address column first
  const singleIdx = headers.findIndex((h) => ADDR_COL_HINTS.test(h));
  if (singleIdx >= 0) {
    // Check if separate city/state/zip columns ALSO exist alongside `street`/`address`
    const extraCols = [];
    for (let i = 0; i < headers.length; i++) {
      if (i === singleIdx) continue;
      if (/^(city|locality|town|state|province|region|zip|zipcode|postal|postcode|postal_code|country)$/i.test(headers[i])) {
        extraCols.push(i);
      }
    }
    return {
      headers,
      rows: dataRows,
      mode: "csv",
      detectedCols: [singleIdx, ...extraCols],
    };
  }

  // Otherwise auto-combine multi-column postal fields
  const multi = [];
  for (const pat of MULTI_COL_HINTS) {
    const idx = headers.findIndex((h) => pat.test(h));
    if (idx >= 0 && !multi.includes(idx)) multi.push(idx);
  }
  return {
    headers,
    rows: dataRows,
    mode: "csv",
    detectedCols: multi.length > 0 ? multi : [0],
  };
}

// ---------------------------------------------------------------------------
// MapLibre Map + Pins + GeoJSON Boundary Overlay
// ---------------------------------------------------------------------------
const OVERLAY_SRC = "batch-overlay-src";
const OVERLAY_FILL = "batch-overlay-fill";
const OVERLAY_LINE = "batch-overlay-line";

function isLightTheme() {
  return document.documentElement.getAttribute("data-theme") === "light";
}

function mapStyleForTheme() {
  return isLightTheme()
    ? "https://tiles.openfreemap.org/styles/liberty"
    : "https://tiles.openfreemap.org/styles/dark";
}

let currentMapStyle = mapStyleForTheme();
let lastOverlayGeometry = null;

const map = new window.maplibregl.Map({
  container: "batch-map",
  style: currentMapStyle,
  center: [-40, 32],
  zoom: 1.6,
  attributionControl: false,
});
let triedFallback = false;
map.on("error", () => {
  if (!triedFallback) {
    triedFallback = true;
    map.setStyle(isLightTheme() ? "https://tiles.openfreemap.org/styles/positron" : "https://tiles.openfreemap.org/styles/fiord");
  }
});
map.on("style.load", () => {
  if (lastOverlayGeometry) setMapOverlay(lastOverlayGeometry);
});
window.addEventListener("texspace:themechange", () => {
  const nextStyle = mapStyleForTheme();
  if (nextStyle !== currentMapStyle) {
    currentMapStyle = nextStyle;
    triedFallback = false;
    map.setStyle(nextStyle);
  }
});
map.addControl(new window.maplibregl.NavigationControl({ showCompass: false }), "top-right");

let mapMarkers = [];

function clearMapObjects() {
  for (const m of mapMarkers) m.remove();
  mapMarkers = [];
  setMapOverlay(null);
}

function setMapOverlay(geometry) {
  lastOverlayGeometry = geometry || null;
  if (!map || typeof map.getSource !== "function") return;
  const fc = geometry && geometry.type
    ? { type: "FeatureCollection", features: [{ type: "Feature", geometry, properties: {} }] }
    : { type: "FeatureCollection", features: [] };
  const apply = () => {
    try {
      const src = map.getSource(OVERLAY_SRC);
      if (src && typeof src.setData === "function") {
        src.setData(fc);
        return;
      }
      if (fc.features.length === 0) return;
      map.addSource(OVERLAY_SRC, { type: "geojson", data: fc });
      map.addLayer({ id: OVERLAY_FILL, type: "fill", source: OVERLAY_SRC, paint: { "fill-color": "#38bdf8", "fill-opacity": 0.18 } });
      map.addLayer({ id: OVERLAY_LINE, type: "line", source: OVERLAY_SRC, paint: { "line-color": "#38bdf8", "line-width": 2 } });
    } catch (_) {}
  };
  if (!map.isStyleLoaded()) map.once("load", apply);
  else apply();
}

function precisionTier(hit) {
  if (!hit) return { cls: "lvl-miss", color: "#f43f5e" };
  const l = hit.match_level || hit.layer || "";
  if (["parcel", "parcel_apn", "rooftop"].includes(l)) return { cls: "lvl-hi", color: "#10b981" };
  if (["interpolated", "interpolated_building", "intersection", "s2", "h3", "tile", "quadkey", "geohash", "plus_code", "coordinate", "dms", "wkt", "geo_uri", "map_url"].includes(l)) {
    return { cls: "lvl-mid", color: "#38bdf8" };
  }
  return { cls: "lvl-lo", color: "#f59e0b" };
}

function zoomForHit(hit) {
  if (typeof hit?.zoom === "number" && Number.isFinite(hit.zoom)) return hit.zoom;
  const l = hit?.layer || hit?.match_level || "";
  if (l === "country") return 4.5;
  if (l === "region" || l === "state") return 6.5;
  if (l === "county") return 9.0;
  if (l === "locality" || l === "city") return 11.0;
  if (l === "neighbourhood" || l === "macrohood" || l === "postalcode") return 13.5;
  if (l === "landmark" || l === "campus" || l === "venue") return 14.5;
  if (l === "street") return 15.2;
  return 16.2;
}

function focusRowOnMap(rowObj) {
  const hit = rowObj?.hit;
  if (!hit) return;
  const geom =
    hit.geometry ||
    (Array.isArray(hit.polygon) && hit.polygon.length >= 4
      ? { type: "Polygon", coordinates: [hit.polygon] }
      : null);
  setMapOverlay(geom);
  const bb = hit.bbox;
  if (Array.isArray(bb) && bb.length === 4 && bb[2] > bb[0] && bb[3] > bb[1] && bb[3] - bb[1] < 170) {
    map.fitBounds([[bb[1], bb[0]], [bb[3], bb[2]]], { padding: 48, maxZoom: 17, duration: 350 });
  } else {
    map.easeTo({ center: [hit.lon, hit.lat], zoom: zoomForHit(hit), duration: 350 });
  }
  renderInspector(rowObj);
}

// ---------------------------------------------------------------------------
// DOM Wiring & Batch Execution
// ---------------------------------------------------------------------------
const dropzone = document.getElementById("dropzone");
const fileInput = document.getElementById("file-input");
const colPicker = document.getElementById("col-picker");
const colSelect = document.getElementById("col-select");
const fileInfo = document.getElementById("file-info");
const addrInput = document.getElementById("addr-input");
const optSpatial = document.getElementById("opt-spatial");
const optTz = document.getElementById("opt-tz");
const btnSample = document.getElementById("btn-sample");
const btnRun = document.getElementById("btn-run");
const btnStop = document.getElementById("btn-stop");
const btnCsv = document.getElementById("btn-csv");
const btnGeoJson = document.getElementById("btn-geojson");
const btnClear = document.getElementById("btn-clear");
const progFill = document.getElementById("prog-fill");
const progStatus = document.getElementById("prog-status");
const progStats = document.getElementById("prog-stats");
const tableWrap = document.getElementById("table-wrap");
const tbody = document.getElementById("results-tbody");
const inspectorBar = document.getElementById("inspector-bar");
const inspectorTitle = document.getElementById("inspector-title");
const inspectorChips = document.getElementById("inspector-chips");

let parsedTable = null;
let batchResults = [];
let abortFlag = false;
let running = false;

function esc(s) {
  return String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
}

function refreshParsedPreview(sourceName = "") {
  parsedTable = parseInputTable(addrInput.value);
  if (parsedTable.mode === "csv" && parsedTable.headers.length > 1) {
    colPicker.classList.add("visible");
    colSelect.innerHTML = "";
    const autoLabel = parsedTable.detectedCols.map((i) => parsedTable.headers[i]).join(" + ");
    const autoOpt = document.createElement("option");
    autoOpt.value = "auto";
    autoOpt.textContent = `Auto (${autoLabel})`;
    colSelect.appendChild(autoOpt);
    parsedTable.headers.forEach((h, idx) => {
      const o = document.createElement("option");
      o.value = String(idx);
      o.textContent = `Column: ${h}`;
      colSelect.appendChild(o);
    });
    fileInfo.textContent = `${parsedTable.rows.length.toLocaleString()} rows${sourceName ? ` · ${sourceName}` : ""}`;
  } else {
    colPicker.classList.remove("visible");
  }
}

function getQueryForRow(row) {
  if (!parsedTable || parsedTable.mode === "lines") return row[0] || "";
  const sel = colSelect.value;
  if (sel !== "auto") {
    return (row[Number(sel)] || "").trim();
  }
  return parsedTable.detectedCols
    .map((i) => (row[i] || "").trim())
    .filter(Boolean)
    .join(", ");
}

function renderInspector(rowObj) {
  const hit = rowObj?.hit;
  if (!hit) {
    inspectorBar.classList.remove("visible");
    return;
  }
  inspectorBar.classList.add("visible");
  inspectorTitle.textContent = `${hit.label} (${hit.lat.toFixed(5)}, ${hit.lon.toFixed(5)})`;
  const chips = [];
  const sp = rowObj.spatial;
  if (sp) {
    chips.push({ k: "S2 L13", v: `s2:${sp.s2_l13}`, draw: true });
    chips.push({ k: "H3 R9", v: sp.h3_r9, draw: true });
    chips.push({ k: "Geohash", v: `gh:${sp.geohash_8}`, draw: true });
    chips.push({ k: "Plus Code", v: sp.plus_code, draw: true });
    chips.push({ k: "Tile z14", v: sp.tile_z14, draw: true });
  }
  if (rowObj.tz) {
    chips.push({ k: "TZ", v: `${rowObj.tz.tzid} (${rowObj.tz.abbreviation} ${rowObj.tz.utc_offset})`, draw: false });
  }
  if (hit.apn) {
    chips.push({ k: "APN", v: hit.apn, draw: false });
  }
  inspectorChips.innerHTML = chips
    .map((c, idx) => `<button type="button" class="ichip" data-idx="${idx}" title="Click to copy${c.draw ? " &amp; highlight cell" : ""}"><b>${esc(c.k)}</b>${esc(c.v)}</button>`)
    .join("");
  inspectorChips.querySelectorAll(".ichip").forEach((btn) => {
    btn.addEventListener("click", async () => {
      const c = chips[Number(btn.dataset.idx)];
      try { navigator.clipboard?.writeText(c.v); } catch (_) {}
      if (c.draw) {
        const mod = await ensureWasm();
        const loc = JSON.parse(mod.parseDirectLocationJson(c.v));
        if (loc?.polygon) {
          setMapOverlay({ type: "Polygon", coordinates: [loc.polygon] });
          if (loc.bbox) {
            map.fitBounds([[loc.bbox[1], loc.bbox[0]], [loc.bbox[3], loc.bbox[2]]], { padding: 56, maxZoom: 17, duration: 350 });
          }
        }
      }
    });
  });
}

async function runBatch() {
  if (running) return;
  refreshParsedPreview();
  if (!parsedTable || parsedTable.rows.length === 0) {
    progStatus.textContent = "Paste addresses or drop a CSV file first.";
    return;
  }

  running = true;
  abortFlag = false;
  batchResults = [];
  clearMapObjects();
  tbody.innerHTML = "";
  tableWrap.style.display = "block";
  inspectorBar.classList.remove("visible");
  btnRun.disabled = true;
  btnStop.style.display = "inline-flex";
  btnCsv.disabled = true;
  btnGeoJson.disabled = true;
  progFill.style.width = "0%";
  progStatus.textContent = "Initializing pure-Rust WebAssembly engine...";
  progStats.textContent = "";

  try {
    const mod = await ensureWasm();
    const client = await ensureClient();
    const doSpatial = optSpatial.checked;
    const doTz = optTz.checked;
    const thSpatial = document.getElementById("th-spatial");
    const thTz = document.getElementById("th-tz");
    if (thSpatial) thSpatial.style.display = doSpatial ? "" : "none";
    if (thTz) thTz.style.display = doTz ? "" : "none";
    const total = parsedTable.rows.length;
    const before = JSON.parse(client.cacheStatsJson());
    const memo = new Map();
    const bounds = new window.maplibregl.LngLatBounds();
    let matched = 0;
    let pinCount = 0;
    const t0 = performance.now();
    const unixTs = Math.floor(Date.now() / 1000);

    for (let i = 0; i < total; i++) {
      if (abortFlag) break;
      const rawRow = parsedTable.rows[i];
      const q = getQueryForRow(rawRow);
      const key = q.trim().toLowerCase();
      let hit = null;
      let spatial = null;
      let tz = null;

      if (key.length > 0) {
        if (memo.has(key)) {
          ({ hit, spatial, tz } = memo.get(key));
        } else {
          try {
            const resp = await runStep(client, (c) => c.stepSearchJson(q, 1, NaN, NaN));
            hit = resp?.results?.[0] || null;
          } catch (_) {
            hit = null;
          }
          if (hit) {
            if (doSpatial) {
              try { spatial = JSON.parse(mod.encodeSpatialJson(hit.lat, hit.lon)); } catch (_) {}
            }
            if (doTz) {
              try { tz = await runStep(client, (c) => c.stepTimezoneJson("tz.txg", hit.lat, hit.lon, unixTs)); } catch (_) {}
            }
          }
          memo.set(key, { hit, spatial, tz });
        }
      }

      if (hit) {
        matched++;
        const tier = precisionTier(hit);
        const dot = document.createElement("div");
        dot.style.cssText = `width:10px;height:10px;border-radius:50%;background:${tier.color};border:1.5px solid #090d14;box-shadow:0 0 6px ${tier.color};cursor:pointer;`;
        const marker = new window.maplibregl.Marker({ element: dot }).setLngLat([hit.lon, hit.lat]).addTo(map);
        const rowIndex = i;
        dot.addEventListener("click", () => {
          tbody.querySelectorAll("tr").forEach((tr) => tr.classList.remove("active"));
          const tr = tbody.querySelector(`tr[data-idx="${rowIndex}"]`);
          if (tr) { tr.classList.add("active"); tr.scrollIntoView({ block: "nearest" }); }
          focusRowOnMap(batchResults[rowIndex]);
        });
        mapMarkers.push(marker);
        bounds.extend([hit.lon, hit.lat]);
        pinCount++;
      }

      const rowObj = { index: i, rawRow, query: q, hit, spatial, tz };
      batchResults.push(rowObj);

      const tier = precisionTier(hit);
      const tr = document.createElement("tr");
      tr.dataset.idx = String(i);
      tr.innerHTML = `
        <td class="mono">${i + 1}</td>
        <td>${esc(q)}</td>
        <td>${hit ? esc(hit.label) : '<span style="color:var(--accent-rose)">no match</span>'}</td>
        <td><span class="lvl-badge ${tier.cls} mono">${esc(hit ? (hit.match_level || hit.layer) : "miss")}</span></td>
        <td class="mono">${hit ? `${hit.lat.toFixed(5)}, ${hit.lon.toFixed(5)}` : "—"}</td>
        <td class="mono">${hit ? `${Math.round((hit.confidence || 0) * 100)}%` : "—"}</td>
        ${doSpatial ? `<td class="mono">${spatial ? `${esc(spatial.h3_r9)}<br/><span style="color:var(--muted)">s2:${esc(spatial.s2_l13)}</span>` : "—"}</td>` : ""}
        ${doTz ? `<td class="mono">${tz ? `${esc(tz.tzid)}<br/><span style="color:var(--muted)">${esc(tz.abbreviation)} ${esc(tz.utc_offset)}</span>` : "—"}</td>` : ""}
      `;
      tr.addEventListener("click", () => {
        tbody.querySelectorAll("tr").forEach((r) => r.classList.remove("active"));
        tr.classList.add("active");
        focusRowOnMap(rowObj);
      });
      tbody.appendChild(tr);

      const done = i + 1;
      const elapsed = performance.now() - t0;
      const avgMs = Math.round(elapsed / done);
      const after = JSON.parse(client.cacheStatsJson());
      const kb = ((after.total_bytes_fetched - before.total_bytes_fetched) / 1024).toFixed(0);
      const hits = after.total_cache_hits - before.total_cache_hits;
      progFill.style.width = `${Math.round((done / total) * 100)}%`;
      progStatus.textContent = `${abortFlag ? "Stopped" : done === total ? "Done" : "Geocoding"} · ${done}/${total} (${matched} matched) · 0 rows uploaded`;
      progStats.textContent = `${avgMs} ms/row · ${hits} cache hits · ${kb} KB via HTTP 206`;
    }

    if (pinCount > 1) {
      map.fitBounds(bounds, { padding: 48, maxZoom: 14, duration: 500 });
    } else if (pinCount === 1) {
      focusRowOnMap(batchResults.find((r) => r.hit));
    }
    if (batchResults.length > 0) {
      btnCsv.disabled = false;
      btnGeoJson.disabled = false;
    }
  } catch (err) {
    progStatus.textContent = `Error: ${err.message || err}`;
  } finally {
    running = false;
    btnRun.disabled = false;
    btnStop.style.display = "none";
  }
}

function csvCell(v) {
  const s = String(v ?? "");
  return /[",\r\n]/.test(s) ? `"${s.replace(/"/g, '""')}"` : s;
}

function downloadBlob(content, filename, mime) {
  const blob = new Blob([content], { type: mime });
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = filename;
  document.body.appendChild(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

btnCsv.addEventListener("click", () => {
  if (!batchResults.length || !parsedTable) return;
  const includeSp = batchResults.some((r) => r.spatial);
  const includeTz = batchResults.some((r) => r.tz);
  const extraHeaders = [
    "texspace_lat",
    "texspace_lon",
    "texspace_label",
    "texspace_layer",
    "texspace_match_level",
    "texspace_confidence",
    "texspace_apn",
  ];
  if (includeSp) extraHeaders.push("s2_l13", "h3_r9", "geohash_8", "plus_code", "tile_z14");
  if (includeTz) extraHeaders.push("tzid", "tz_abbr", "utc_offset");
  const lines = [[...parsedTable.headers, ...extraHeaders].map(csvCell).join(",")];
  for (const r of batchResults) {
    const h = r.hit;
    const cols = [
      ...r.rawRow,
      h ? h.lat.toFixed(6) : "",
      h ? h.lon.toFixed(6) : "",
      h ? h.label : "",
      h ? h.layer : "",
      h ? h.match_level : "",
      h ? h.confidence : "",
      h?.apn || "",
    ];
    if (includeSp) {
      cols.push(
        r.spatial?.s2_l13 || "",
        r.spatial?.h3_r9 || "",
        r.spatial?.geohash_8 || "",
        r.spatial?.plus_code || "",
        r.spatial?.tile_z14 || ""
      );
    }
    if (includeTz) {
      cols.push(r.tz?.tzid || "", r.tz?.abbreviation || "", r.tz?.utc_offset || "");
    }
    lines.push(cols.map(csvCell).join(","));
  }
  downloadBlob(lines.join("\n"), "texspace_geocoded.csv", "text/csv;charset=utf-8");
});

btnGeoJson.addEventListener("click", () => {
  if (!batchResults.length) return;
  const features = batchResults
    .filter((r) => r.hit)
    .map((r) => {
      const h = r.hit;
      const props = {
        query: r.query,
        label: h.label,
        layer: h.layer,
        match_level: h.match_level,
        confidence: h.confidence,
        apn: h.apn || null,
      };
      if (parsedTable?.headers) {
        parsedTable.headers.forEach((k, idx) => {
          if (!(k in props)) props[k] = r.rawRow[idx];
        });
      }
      if (r.spatial) {
        props.s2_l13 = r.spatial.s2_l13;
        props.h3_r9 = r.spatial.h3_r9;
        props.geohash_8 = r.spatial.geohash_8;
        props.plus_code = r.spatial.plus_code;
      }
      if (r.tz) {
        props.tzid = r.tz.tzid;
        props.utc_offset = r.tz.utc_offset;
      }
      return {
        type: "Feature",
        geometry: h.geometry || { type: "Point", coordinates: [h.lon, h.lat] },
        properties: props,
      };
    });
  const fc = { type: "FeatureCollection", features };
  downloadBlob(JSON.stringify(fc, null, 2), "texspace_geocoded.geojson", "application/geo+json");
});

btnSample.addEventListener("click", () => {
  addrInput.value = SAMPLE_CSV;
  refreshParsedPreview("16_global_samples.csv");
  runBatch();
});

// Pre-warm WASM + router.txg + tz.txg on page idle, and start warming sample queries on button hover/focus.
let sampleWarmStarted = false;
let sampleWarmAbort = null;
function cancelSampleWarm() {
  if (sampleWarmAbort) {
    sampleWarmAbort.abort();
    sampleWarmAbort = null;
  }
}

async function warmBatchRoots() {
  const conn = typeof navigator !== "undefined" ? navigator.connection : null;
  if (conn && (conn.saveData || conn.effectiveType === "2g" || conn.effectiveType === "slow-2g")) return;
  try {
    const mod = await ensureWasm();
    const warmClient = mod.TxgClient.routed("router.txg");
    try {
      await runStep(warmClient, (c) => c.stepPrefetchJson(NaN, NaN));
      await runStep(warmClient, (c) => c.stepTimezoneJson("tz.txg", 37.7749, -122.4194, Math.floor(Date.now() / 1000)));
    } finally {
      warmClient.free();
    }
    // Gently warm the 16-row sample CSV on idle so clicking "Load & Geocode Sample" finishes in milliseconds.
    if (!running && !addrInput.value.trim()) {
      warmSampleQueries({ delayMs: 80 }).catch(() => {});
    }
  } catch (_) {}
}

async function warmSampleQueries({ delayMs = 0 } = {}) {
  if (sampleWarmStarted || running) return;
  sampleWarmStarted = true;
  sampleWarmAbort = new AbortController();
  const signal = sampleWarmAbort.signal;
  try {
    const mod = await ensureWasm();
    const warmClient = mod.TxgClient.routed("router.txg");
    const sampleTable = parseInputTable(SAMPLE_CSV);
    try {
      for (const row of sampleTable.rows) {
        if (signal.aborted || running) break;
        const q = (row[1] || "").trim();
        if (!q) continue;
        try {
          await runStep(warmClient, (c) => c.stepSearchJson(q, 1, NaN, NaN));
        } catch (_) {}
        if (delayMs > 0 && !signal.aborted && !running) {
          await new Promise((r) => setTimeout(r, delayMs));
        }
      }
    } finally {
      warmClient.free();
    }
  } catch (_) {}
}

btnSample.addEventListener("pointerenter", () => warmSampleQueries().catch(() => {}));
btnSample.addEventListener("focus", () => warmSampleQueries().catch(() => {}));

if (typeof window.requestIdleCallback === "function") {
  window.requestIdleCallback(() => warmBatchRoots(), { timeout: 1500 });
} else {
  setTimeout(() => warmBatchRoots(), 400);
}

btnRun.addEventListener("click", () => {
  cancelSampleWarm();
  runBatch();
});
btnStop.addEventListener("click", () => { abortFlag = true; });
btnClear.addEventListener("click", () => {
  cancelSampleWarm();
  abortFlag = true;
  addrInput.value = "";
  batchResults = [];
  parsedTable = null;
  clearMapObjects();
  tbody.innerHTML = "";
  tableWrap.style.display = "none";
  colPicker.classList.remove("visible");
  inspectorBar.classList.remove("visible");
  btnCsv.disabled = true;
  btnGeoJson.disabled = true;
  progFill.style.width = "0%";
  progStatus.textContent = "Ready · 0 rows uploaded to any server";
  progStats.textContent = "";
});

addrInput.addEventListener("input", () => {
  cancelSampleWarm();
  refreshParsedPreview();
});

function handleFile(file) {
  if (!file) return;
  cancelSampleWarm();
  const reader = new FileReader();
  reader.onload = () => {
    addrInput.value = String(reader.result || "");
    refreshParsedPreview(file.name);
  };
  reader.readAsText(file);
}

dropzone.addEventListener("click", () => fileInput.click());
dropzone.addEventListener("keydown", (e) => { if (e.key === "Enter" || e.key === " ") fileInput.click(); });
fileInput.addEventListener("change", (e) => handleFile(e.target.files?.[0]));
["dragenter", "dragover"].forEach((ev) =>
  dropzone.addEventListener(ev, (e) => { e.preventDefault(); dropzone.classList.add("dragover"); })
);
["dragleave", "drop"].forEach((ev) =>
  dropzone.addEventListener(ev, (e) => { e.preventDefault(); dropzone.classList.remove("dragover"); })
);
dropzone.addEventListener("drop", (e) => handleFile(e.dataTransfer?.files?.[0]));
