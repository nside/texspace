(() => {
  'use strict';

  const API_BASE = window.location.protocol === 'file:' ? 'https://api.texspace.dev' : '';

  function escapeHtml(s) {
    return String(s)
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;');
  }

  function highlightJson(obj) {
    const raw = escapeHtml(JSON.stringify(obj, null, 2));
    return raw.replace(
      /("(\\u[a-zA-Z0-9]{4}|\\[^u]|[^\\"])*"(\s*:)?|\b(true|false|null)\b|-?\d+(?:\.\d*)?(?:[eE][+\-]?\d+)?)/g,
      (m) => {
        if (/^"/.test(m)) {
          return /:$/.test(m)
            ? `<span class="jk">${m}</span>`
            : `<span class="js">${m}</span>`;
        }
        if (/true|false|null/.test(m)) return `<span class="jb">${m}</span>`;
        return `<span class="jn">${m}</span>`;
      }
    );
  }

  function wireCopyButtons() {
    document.querySelectorAll('[data-copy]').forEach((btn) => {
      btn.addEventListener('click', async () => {
        const target = btn.getAttribute('data-copy');
        const text = target.startsWith('#')
          ? (document.querySelector(target)?.textContent || '').trim().replace(/^\$\s*/, '')
          : target;
        try {
          await navigator.clipboard.writeText(text);
          const orig = btn.textContent;
          btn.textContent = 'Copied';
          btn.classList.add('copied');
          setTimeout(() => {
            btn.textContent = orig;
            btn.classList.remove('copied');
          }, 1400);
        } catch {
          // Clipboard blocked
        }
      });
    });
  }

  async function checkHealth() {
    const badge = document.getElementById('nav-health-text');
    if (!badge) return;
    try {
      const r = await fetch(`${API_BASE}/health`);
      if (!r.ok) return;
      const d = await r.json();
      if (d && d.shards) {
        badge.textContent = `v${d.version || '0.9.2'} · MIT · ${d.shards} shards`;
      }
    } catch {
      // Keep default badge
    }
  }

  // ---------------------------------------------------------------------------
  // Live MapLibre GL Map + Multi-Endpoint Workbench
  // ---------------------------------------------------------------------------
  let heroMap = null;
  let heroMarker = null;
  let lastHeroPolygon = null;

  function isLightTheme() {
    return document.documentElement.getAttribute('data-theme') === 'light';
  }

  function heroStyleForTheme() {
    return isLightTheme()
      ? 'https://tiles.openfreemap.org/styles/liberty'
      : 'https://tiles.openfreemap.org/styles/dark';
  }

  function initHeroMap(onMapClick) {
    const el = document.getElementById('hero-map');
    if (!el || typeof window.maplibregl === 'undefined') return;

    try {
      let currentStyle = heroStyleForTheme();
      heroMap = new window.maplibregl.Map({
        container: 'hero-map',
        style: currentStyle,
        center: [-0.12764, 51.503396],
        zoom: 15.6,
        scrollZoom: false,
        attributionControl: false,
      });
      let triedFallback = false;
      heroMap.on('error', () => {
        if (!triedFallback) {
          triedFallback = true;
          heroMap.setStyle(isLightTheme() ? 'https://tiles.openfreemap.org/styles/positron' : 'https://tiles.openfreemap.org/styles/fiord');
        }
      });
      heroMap.on('style.load', () => {
        if (lastHeroPolygon) setHeroPolygon(lastHeroPolygon);
      });
      window.addEventListener('texspace:themechange', () => {
        const nextStyle = heroStyleForTheme();
        if (heroMap && nextStyle !== currentStyle) {
          currentStyle = nextStyle;
          triedFallback = false;
          heroMap.setStyle(nextStyle);
        }
      });
      heroMap.addControl(new window.maplibregl.NavigationControl({ showCompass: false }), 'bottom-right');
      heroMap.addControl(new window.maplibregl.AttributionControl({ compact: true }), 'bottom-right');

      heroMap.on('click', (e) => {
        if (onMapClick) onMapClick(e.lngLat.lat, e.lngLat.lng);
      });
    } catch {
      heroMap = null;
    }
  }

  const HERO_OVERLAY_SRC = 'texspace-hero-overlay-src';
  const HERO_OVERLAY_FILL = 'texspace-hero-overlay-fill';
  const HERO_OVERLAY_LINE = 'texspace-hero-overlay-line';

  function zoomForHit(hit, defaultZoom = 16.0) {
    if (typeof hit?.zoom === 'number' && Number.isFinite(hit.zoom)) {
      return hit.zoom;
    }
    const layer = hit?.layer || hit?.match_level;
    switch (layer) {
      case 'country': return Math.min(defaultZoom, 4.5);
      case 'region':
      case 'state':
      case 'fallback_region': return Math.min(defaultZoom, 6.5);
      case 'county':
      case 'macrocounty': return Math.min(defaultZoom, 9.0);
      case 'locality':
      case 'city':
      case 'fallback_locality': return Math.min(defaultZoom, 11.0);
      case 'borough':
      case 'macrohood':
      case 'localadmin': return Math.min(defaultZoom, 12.0);
      case 'neighbourhood':
      case 'microhood':
      case 'postalcode':
      case 'fallback_postalcode':
      case 'po_box': return Math.min(defaultZoom, 13.5);
      case 'venue':
      case 'landmark':
      case 'campus':
      case 'poi': return Math.min(defaultZoom, 14.5);
      case 'street':
      case 'intersection': return Math.min(defaultZoom, 15.2);
      default: return defaultZoom;
    }
  }

  function isValidBbox(bbox) {
    return (
      Array.isArray(bbox) &&
      bbox.length === 4 &&
      bbox.every((n) => typeof n === 'number' && Number.isFinite(n)) &&
      bbox[2] > bbox[0] &&
      bbox[3] > bbox[1] &&
      bbox[3] - bbox[1] < 170
    );
  }

  function setHeroPolygon(geomOrRing) {
    lastHeroPolygon = geomOrRing || null;
    if (!heroMap || typeof heroMap.getSource !== 'function') return;
    const geometry = Array.isArray(geomOrRing) && geomOrRing.length >= 4
      ? { type: 'Polygon', coordinates: [geomOrRing] }
      : geomOrRing && typeof geomOrRing === 'object' && geomOrRing.type
        ? geomOrRing
        : null;
    const fc = geometry
      ? {
          type: 'FeatureCollection',
          features: [{ type: 'Feature', geometry, properties: {} }],
        }
      : { type: 'FeatureCollection', features: [] };
    const apply = () => {
      try {
        const src = heroMap.getSource(HERO_OVERLAY_SRC);
        if (src && typeof src.setData === 'function') {
          src.setData(fc);
          return;
        }
        if (fc.features.length === 0) return;
        heroMap.addSource(HERO_OVERLAY_SRC, { type: 'geojson', data: fc });
        heroMap.addLayer({
          id: HERO_OVERLAY_FILL,
          type: 'fill',
          source: HERO_OVERLAY_SRC,
          paint: { 'fill-color': '#38bdf8', 'fill-opacity': 0.16 },
        });
        heroMap.addLayer({
          id: HERO_OVERLAY_LINE,
          type: 'line',
          source: HERO_OVERLAY_SRC,
          paint: { 'line-color': '#38bdf8', 'line-width': 2 },
        });
      } catch (_) {}
    };
    if (typeof heroMap.isStyleLoaded === 'function' && !heroMap.isStyleLoaded()) {
      heroMap.once('load', apply);
    } else {
      apply();
    }
  }

  function focusMap(lat, lon, zoom = 15.5, tzLabel = null, moveCamera = true, bbox = null, polygon = null) {
    const coordEl = document.getElementById('map-coord');
    const tzEl = document.getElementById('map-tz');
    if (coordEl && typeof lat === 'number' && typeof lon === 'number') {
      coordEl.textContent = `${lat.toFixed(6)}, ${lon.toFixed(6)}`;
    }
    if (tzEl && tzLabel) {
      tzEl.textContent = tzLabel;
    }
    if (!heroMap || typeof lat !== 'number' || typeof lon !== 'number') return;

    setHeroPolygon(polygon);

    if (!heroMarker) {
      const dot = document.createElement('div');
      dot.className = 'tex-pin';
      heroMarker = new window.maplibregl.Marker({ element: dot })
        .setLngLat([lon, lat])
        .addTo(heroMap);
    } else {
      heroMarker.setLngLat([lon, lat]);
    }
    if (!moveCamera) return;
    const cur = heroMap.getCenter();
    const dLat = Math.abs(cur.lat - lat);
    const dLon = Math.abs(cur.lng - lon);
    const nearby = dLat < 0.5 && dLon < 0.5;
    if (isValidBbox(bbox) && typeof heroMap.fitBounds === 'function') {
      const [minLat, minLon, maxLat, maxLon] = bbox;
      heroMap.fitBounds([[minLon, minLat], [maxLon, maxLat]], {
        padding: 48,
        maxZoom: 17,
        duration: nearby ? 450 : 0,
      });
    } else if (nearby) {
      heroMap.easeTo({ center: [lon, lat], zoom, duration: 450, essential: true });
    } else {
      heroMap.jumpTo({ center: [lon, lat], zoom });
    }
  }

  const ENDPOINTS = {
    txg: {
      placeholder: 'Address, ZIP, region, YUL, lat,lng, DMS, s2:, h3:, z/x/y, WKT (0 API calls)...',
      samples: [
        { label: '10 Downing St, UK', val: '10 Downing Street, London, SW1A 2AA' },
        { label: 'Wrong City Proof', val: '4865 Mission St Apt 4B 94112 Oakland' },
        { label: 'California', val: 'California' },
        { label: 'S2 Cell', val: 's2:80858014' },
        { label: 'H3 Hex', val: '8928308280fffff' },
        { label: 'Reverse SF', val: '37.7485, -122.5020' },
      ],
      buildUrl: (v) => `HTTP 206 Range · shards.texspace.dev/txg/v4/router.txg → 128 shards · 0 API calls`,
      demoUrl: (v) => `/demo?q=${encodeURIComponent(v)}`,
      extractCoords: (d) => {
        const hit = d?.results?.[0];
        if (hit && typeof hit.lat === 'number') {
          return {
            lat: hit.lat,
            lon: hit.lon,
            zoom: zoomForHit(hit, 16.0),
            bbox: hit.bbox || null,
            polygon: hit.geometry || hit.polygon || null,
            tz: `${hit.shard_id || 'txg'} · HTTP 206 Range`,
          };
        }
        return null;
      },
    },
    search: {
      placeholder: 'Address, region, ZIP, Plus Code, s2:, h3:, z/x/y, or IATA airport...',
      samples: [
        { label: '10 Downing St', val: '10 Downing Street, London' },
        { label: 'Mission St SF', val: '4865 Mission St Apt 4B, San Francisco, CA 94112' },
        { label: 'California', val: 'California' },
        { label: 'S2 Cell', val: 's2:80858014' },
        { label: 'Plus Code', val: '849VCWC8+R9' },
      ],
      buildUrl: (v) => `/v1/search?text=${encodeURIComponent(v)}&format=compact&size=2`,
      demoUrl: (v) => `/demo?q=${encodeURIComponent(v)}`,
      extractCoords: (d) => {
        const hit = d?.results?.[0];
        return hit && typeof hit.lat === 'number'
          ? {
              lat: hit.lat,
              lon: hit.lon,
              zoom: zoomForHit(hit, 16.0),
              bbox: hit.bbox || null,
              polygon: hit.geometry || hit.parcel_geometry || hit.polygon || null,
            }
          : null;
      },
    },
    verify: {
      placeholder: 'Address to verify, standardize & grade deliverability...',
      samples: [
        { label: 'Philly Tower', val: '1735 Market Street, 52nd Floor Philadelphia PA 19103' },
        { label: 'Conflicting City', val: '4865 Mission St 94112 Oakland' },
        { label: 'Munich DE', val: 'Marienplatz 8, 80331 München' },
      ],
      buildUrl: (v) => `/v1/verify?text=${encodeURIComponent(v)}`,
      demoUrl: (v) => `/demo?q=${encodeURIComponent(v)}`,
      extractCoords: (d) => {
        const lat = typeof d?.coordinates?.lat === 'number' ? d.coordinates.lat : d?.lat;
        const lon = typeof d?.coordinates?.lon === 'number' ? d.coordinates.lon : d?.lon;
        return typeof lat === 'number' && typeof lon === 'number'
          ? { lat, lon, zoom: zoomForHit({ match_level: d.precision }, 16.2) }
          : null;
      },
    },
    wasm: {
      placeholder: 'San Francisco address, landmark, s2:, h3:, or lat,lng (100% offline)...',
      samples: [
        { label: '4865 Mission St', val: '4865 Mission St Apt 4B, San Francisco 94112' },
        { label: 'Golden Gate', val: 'Golden Gate Bridge' },
        { label: 'S2 Cell', val: 's2:80858014' },
        { label: 'Typeahead: 4865 Miss', val: '4865 Miss' },
      ],
      buildUrl: (v) => `WASM (0 network) · sf_city.txw.zst · search("${v}")`,
      demoUrl: () => '/demo',
      extractCoords: (d) => {
        const hit = d?.results?.[0];
        return hit && typeof hit.lat === 'number'
          ? {
              lat: hit.lat,
              lon: hit.lon,
              zoom: zoomForHit(hit, 15.8),
              bbox: hit.bbox || null,
              polygon: hit.polygon || null,
              tz: 'America/Los_Angeles (offline WASM)',
            }
          : null;
      },
    },
    reverse: {
      placeholder: 'lat, lon (or click anywhere on the map)',
      samples: [
        { label: 'London', val: '51.5034, -0.1276' },
        { label: 'San Francisco', val: '37.72047, -122.43765' },
        { label: 'Paris', val: '48.8566, 2.3522' },
      ],
      buildUrl: (v) => {
        const [la, lo] = v.split(',').map((s) => s.trim());
        return `/v1/reverse?point.lat=${encodeURIComponent(la || '51.5034')}&point.lon=${encodeURIComponent(lo || '-0.1276')}&format=compact&size=2`;
      },
      demoUrl: () => '/demo',
      extractCoords: (d) => {
        const pt = d?.point || d?.results?.[0];
        return pt && typeof pt.lat === 'number' ? { lat: pt.lat, lon: pt.lon, zoom: 16.2 } : null;
      },
    },
    geoip: {
      placeholder: 'IPv4 or IPv6 (leave empty for your IP)',
      samples: [
        { label: '8.8.8.8', val: '8.8.8.8' },
        { label: '1.1.1.1', val: '1.1.1.1' },
        { label: '204.168.198.23', val: '204.168.198.23' },
        { label: 'my IP', val: '' },
      ],
      buildUrl: (v) => (v.trim() ? `/v1/geoip?ip=${encodeURIComponent(v.trim())}` : '/v1/geoip'),
      demoUrl: () => '/demo',
      extractCoords: (d) =>
        typeof d?.lat === 'number' ? { lat: d.lat, lon: d.lon, zoom: 9.5, tz: d.timezone } : null,
    },
    timezone: {
      placeholder: 'lat, lon (e.g. 37.7749, -122.4194)',
      samples: [
        { label: 'San Francisco', val: '37.7749, -122.4194' },
        { label: 'Kathmandu (+05:45)', val: '27.7172, 85.3240' },
        { label: 'Sydney', val: '-33.8688, 151.2093' },
        { label: 'Pacific Ocean', val: '0.0, -150.0' },
      ],
      buildUrl: (v) => `/v1/timezone?location=${encodeURIComponent(v.replace(/\s+/g, ''))}`,
      demoUrl: () => '/demo',
      extractCoords: (d) =>
        typeof d?.lat === 'number'
          ? { lat: d.lat, lon: d.lon, zoom: 8.5, tz: `${d.tzid} (${d.abbreviation} ${d.utc_offset})` }
          : null,
    },
  };

  const FALLBACK_DATA = {
    search: {
      count: 1,
      ms: 4.8,
      query: '10 Downing Street, London',
      results: [{
        label: '10 Downing Street, Westminster, London, SW1A 2AA',
        lat: 51.503396,
        lon: -0.12764,
        match_level: 'rooftop',
        housenumber: '10',
        confidence: 0.98,
      }],
    },
    verify: {
      query: '1735 Market Street, 52nd Floor Philadelphia PA 19103',
      verified: true,
      deliverable: true,
      status: 'verified_parcel',
      precision: 'parcel',
      match_level: 'parcel',
      confidence: 0.99,
      label: '1735 Market Street, Philadelphia, 19103, Pennsylvania',
      formatted_lines: [
        '1735 Market Street Floor 52',
        'Philadelphia, Pennsylvania 19103',
      ],
      components: {
        housenumber: '1735',
        street: 'Market Street',
        unit: 'Floor 52',
        locality: 'Philadelphia',
        region: 'Pennsylvania',
        postcode: '19103',
      },
      coordinates: { lat: 39.953629, lon: -75.169471 },
      apn: '001N100193',
      corrections: ['extracted_unit'],
      conflicting_tokens: [],
      ms: 5.2,
    },
    reverse: {
      count: 1,
      ms: 1.9,
      point: { lat: 51.5034, lon: -0.1276 },
      results: [{
        label: '10 Downing Street, Westminster, London, SW1A 2AA',
        distance_m: 3.1,
        match_level: 'address',
        confidence: 0.96,
      }],
    },
    geoip: {
      ip: '8.8.8.8',
      found: true,
      city: 'Mountain View',
      region: 'California',
      country_code: 'US',
      lat: 37.422,
      lon: -122.085,
      timezone: 'America/Los_Angeles',
      asn: 15169,
      org: 'GOOGLE - Google LLC',
      total_ms: 0.12,
    },
    timezone: {
      tzid: 'America/Los_Angeles',
      abbreviation: 'PST',
      utc_offset: '-08:00',
      is_dst: false,
      lat: 37.7749,
      lon: -122.4194,
      total_ms: 0.06,
    },
  };

  function initWorkbench() {
    const input = document.getElementById('pg-input');
    const runBtn = document.getElementById('pg-run');
    const samplesEl = document.getElementById('pg-samples');
    const urlEl = document.getElementById('pg-url');
    const statusEl = document.getElementById('pg-status');
    const outEl = document.getElementById('pg-output');
    const openDemo = document.getElementById('pg-open-demo');
    if (!input || !outEl) return;

    let currentEp = 'txg';
    let controller = null;
    let wasmModPromise = null;
    let wasmEnginePromise = null;
    let txgClientPromise = null;
    let visitorFocus = null;
    let visitorPrefetched = false;

    // Non-blocking city-level focus bias via /v1/geoip so street-only queries (e.g. "2750 middlefield rd")
    // bias toward the visitor's region while full addresses still resolve globally.
    const visitorFocusPromise = (async () => {
      try {
        const r = await fetch(`${API_BASE}/v1/geoip`);
        if (!r.ok) return null;
        const d = await r.json();
        if (d && d.found && typeof d.lat === 'number' && typeof d.lon === 'number') {
          visitorFocus = { lat: d.lat, lon: d.lon, city: d.city || d.region || '' };
          return visitorFocus;
        }
      } catch {
        // Optional focus hint; TXG still runs 100% serverless without it.
      }
      return null;
    })();

    async function ensureWasmModule() {
      if (!wasmModPromise) {
        wasmModPromise = (async () => {
          const modUrl = new URL('./wasm/texspace_wasm.js?v=34', window.location.href).href;
          const wasmUrl = new URL('./wasm/texspace_wasm_bg.wasm?v=34', window.location.href).href;
          const mod = await import(modUrl);
          await mod.default({ module_or_path: wasmUrl });
          return mod;
        })();
      }
      return wasmModPromise;
    }

    async function ensureWasmEngine() {
      if (!wasmEnginePromise) {
        wasmEnginePromise = (async () => {
          const mod = await ensureWasmModule();
          const packUrl = new URL('./wasm/sf_city.txw.zst', window.location.href).href;
          const packResp = await fetch(packUrl);
          if (!packResp.ok) throw new Error(`pack fetch ${packResp.status}`);
          const bytes = new Uint8Array(await packResp.arrayBuffer());
          return mod.TexspaceWasm.fromZstdBytes(bytes);
        })();
      }
      return wasmEnginePromise;
    }

    async function ensureTxgClient() {
      if (!txgClientPromise) {
        txgClientPromise = (async () => {
          const mod = await ensureWasmModule();
          return mod.TxgClient.routed('router.txg');
        })();
      }
      return txgClientPromise;
    }

    let txgBrowserCachePromise = null;
    const txgMemCache = new Map();
    const TXG_MAX_MEM_ENTRIES = 512;
    const TXG_MAX_MEM_BYTES = 24 * 1024 * 1024;
    let txgMemBytes = 0;
    const txgInflight = new Map();
    let txgQueue = Promise.resolve();
    let txgActiveQueries = 0;
    const txgIdleWaiters = [];
    const txgWarmedKeys = new Set();
    const txgWarmingKeys = new Set();
    let txgSamplesWarmStarted = false;

    function txgMemGet(key) {
      const val = txgMemCache.get(key);
      if (!val) return null;
      txgMemCache.delete(key);
      txgMemCache.set(key, val);
      return val;
    }

    function txgMemSet(key, bytes) {
      if (!bytes || bytes.byteLength === 0 || bytes.byteLength > TXG_MAX_MEM_BYTES / 2) return;
      const prev = txgMemCache.get(key);
      if (prev) {
        txgMemBytes -= prev.byteLength;
        txgMemCache.delete(key);
      }
      txgMemCache.set(key, bytes);
      txgMemBytes += bytes.byteLength;
      while (txgMemCache.size > TXG_MAX_MEM_ENTRIES || txgMemBytes > TXG_MAX_MEM_BYTES) {
        const oldestKey = txgMemCache.keys().next().value;
        const oldest = txgMemCache.get(oldestKey);
        txgMemCache.delete(oldestKey);
        if (oldest) txgMemBytes -= oldest.byteLength;
      }
    }

    const TXG_CACHE_NAME = 'texspace-txg-v4';

    function getTxgBrowserCache() {
      if (txgBrowserCachePromise !== null) return txgBrowserCachePromise;
      if (typeof window === 'undefined' || !window.caches || typeof Response === 'undefined') {
        txgBrowserCachePromise = Promise.resolve(null);
        return txgBrowserCachePromise;
      }
      if (typeof window.caches.keys === 'function') {
        window.caches.keys().then((names) => {
          for (const n of names) {
            if (n.startsWith('texspace-txg-') && n !== TXG_CACHE_NAME) {
              window.caches.delete(n).catch(() => {});
            }
          }
        }).catch(() => {});
      }
      txgBrowserCachePromise = window.caches.open(TXG_CACHE_NAME).catch(() => null);
      return txgBrowserCachePromise;
    }

    function fetchTxgRange(r) {
      const baseUrl = 'https://shards.texspace.dev/txg/v4';
      const end = r.offset + r.len - 1;
      const url = `${baseUrl}/${r.path}`;
      const cacheKey = `${url}?txg_range=${r.offset}-${end}`;

      const memHit = txgMemGet(cacheKey);
      if (memHit) return Promise.resolve(memHit);

      const pending = txgInflight.get(cacheKey);
      if (pending) return pending;

      const promise = (async () => {
        const browserCache = await getTxgBrowserCache();
        if (browserCache) {
          try {
            const hit = await browserCache.match(cacheKey);
            if (hit) {
              const buf = new Uint8Array(await hit.arrayBuffer());
              txgMemSet(cacheKey, buf);
              return buf;
            }
          } catch (_) {}
        }
        for (let attempt = 0; attempt < 2; attempt++) {
          try {
            const resp = await fetch(`${url}?r=${r.offset}-${end}`);
            if (resp.status !== 206 && resp.status !== 200) {
              throw new Error(`HTTP ${resp.status} for ${r.path} bytes=${r.offset}-${end}`);
            }
            const buf = new Uint8Array(await resp.arrayBuffer());
            txgMemSet(cacheKey, buf);
            if (browserCache && buf.byteLength > 0) {
              try {
                browserCache.put(
                  cacheKey,
                  new Response(buf.slice().buffer, {
                    status: 200,
                    headers: {
                      'Content-Type': 'application/octet-stream',
                      'Cache-Control': 'public, max-age=31536000, immutable',
                    },
                  })
                ).catch(() => {});
              } catch (_) {}
            }
            return buf;
          } catch (err) {
            if (attempt === 1) throw err;
          }
        }
      })();

      txgInflight.set(cacheKey, promise);
      return promise.finally(() => txgInflight.delete(cacheKey));
    }

    function waitTxgIdle() {
      if (txgActiveQueries === 0) return Promise.resolve();
      return new Promise((resolve) => txgIdleWaiters.push(resolve));
    }

    async function runTxgQuery(client, stepFn, trackStats = true) {
      txgActiveQueries += 1;
      const exec = async () => {
        const execT0 = performance.now();
        if (trackStats) client.beginQuery();
        for (let round = 0; round < 16; round++) {
          const step = JSON.parse(stepFn());
          if (step.error) throw new Error(step.error);
          if (step.done) {
            const res = step.result;
            if (res && typeof res === 'object') {
              res._exec_ms = Math.round(performance.now() - execT0);
            }
            return res;
          }
          const fetched = await Promise.all(
            step.ranges.map(async (r) => [r, await fetchTxgRange(r)])
          );
          for (const [r, buf] of fetched) {
            client.provideRange(r.path, r.offset, r.len, r.clamp_eof, buf);
          }
          if (trackStats) client.finishRound();
        }
        throw new Error('TXG exceeded max range rounds');
      };
      const next = txgQueue.then(exec, exec);
      txgQueue = next.catch(() => {});
      try {
        return await next;
      } finally {
        txgActiveQueries = Math.max(0, txgActiveQueries - 1);
        if (txgActiveQueries === 0 && txgIdleWaiters.length > 0) {
          const waiters = txgIdleWaiters.splice(0, txgIdleWaiters.length);
          for (const fn of waiters) fn();
        }
      }
    }

    async function warmTxgValues(values, { respectSaveData = true, delayMs = 90 } = {}) {
      const conn = typeof navigator !== 'undefined' ? navigator.connection : null;
      if (respectSaveData && conn && (conn.saveData || conn.effectiveType === '2g' || conn.effectiveType === 'slow-2g')) {
        return;
      }
      const list = Array.isArray(values) ? values : [];
      if (list.length === 0) return;
      let mod;
      try {
        mod = await ensureWasmModule();
      } catch {
        return;
      }
      const warmClient = mod.TxgClient.routed('router.txg');
      try {
        for (let i = 0; i < list.length; i++) {
          const raw = String(list[i] || '').trim();
          const key = raw.toLowerCase();
          if (!key || txgWarmedKeys.has(key) || txgWarmingKeys.has(key)) continue;
          await waitTxgIdle();
          if (txgWarmedKeys.has(key) || txgWarmingKeys.has(key)) continue;
          txgWarmingKeys.add(key);
          try {
            const coordMatch = /^\s*(-?\d+(?:\.\d+)?)\s*,\s*(-?\d+(?:\.\d+)?)\s*$/.exec(raw);
            warmClient.beginQuery();
            let ok = false;
            for (let round = 0; round < 16; round++) {
              await waitTxgIdle();
              const step = JSON.parse(
                coordMatch
                  ? warmClient.stepReverseJson(parseFloat(coordMatch[1]), parseFloat(coordMatch[2]), 3)
                  : warmClient.stepSearchJson(raw, 3, NaN, NaN)
              );
              if (step.error) break;
              if (step.done) {
                ok = true;
                break;
              }
              const fetched = await Promise.all(
                step.ranges.map(async (r) => [r, await fetchTxgRange(r)])
              );
              for (const [r, buf] of fetched) {
                warmClient.provideRange(r.path, r.offset, r.len, r.clamp_eof, buf);
              }
              warmClient.finishRound();
            }
            if (ok) txgWarmedKeys.add(key);
          } catch (_) {
            // Best-effort warming
          } finally {
            txgWarmingKeys.delete(key);
          }
          if (delayMs > 0 && i + 1 < list.length) {
            await new Promise((r) => setTimeout(r, delayMs));
          }
        }
      } finally {
        warmClient.free();
      }
    }

    function setTab(epName) {
      currentEp = epName;
      document.querySelectorAll('.wb-tab').forEach((t) => {
        const match = t.getAttribute('data-ep') === epName;
        t.classList.toggle('active', match);
        t.setAttribute('aria-selected', match ? 'true' : 'false');
      });
      renderSamples();
    }

    const apiPrefetchCache = new Map();
    const API_PREFETCH_TTL_MS = 60_000;

    function prefetchApiPath(path) {
      if (!path || !path.startsWith('/')) return;
      const existing = apiPrefetchCache.get(path);
      if (existing && (existing.inflight || Date.now() - existing.ts < API_PREFETCH_TTL_MS)) return;
      const t0 = performance.now();
      const entry = {
        inflight: true,
        ts: Date.now(),
        promise: fetch(`${API_BASE}${path}`)
          .then(async (resp) => {
            const dt = Math.round(performance.now() - t0);
            const data = await resp.json();
            const done = { inflight: false, ts: Date.now(), status: resp.status, dt, data };
            apiPrefetchCache.set(path, done);
            return done;
          })
          .catch(() => {
            apiPrefetchCache.delete(path);
            return null;
          }),
      };
      apiPrefetchCache.set(path, entry);
    }

    function renderSamples() {
      const ep = ENDPOINTS[currentEp];
      input.placeholder = ep.placeholder;
      samplesEl.innerHTML = '';
      ep.samples.forEach((s, idx) => {
        const b = document.createElement('button');
        b.className = 'wb-chip' + (idx === 0 ? ' active' : '');
        b.textContent = s.label;
        if (currentEp === 'txg') {
          const triggerWarm = () => warmTxgValues([s.val], { respectSaveData: false, delayMs: 0 }).catch(() => {});
          b.addEventListener('pointerenter', triggerWarm);
          b.addEventListener('focus', triggerWarm);
        } else if (currentEp === 'wasm') {
          const triggerWasm = () => ensureWasmEngine().catch(() => {});
          b.addEventListener('pointerenter', triggerWasm);
          b.addEventListener('focus', triggerWasm);
        } else {
          const triggerApi = () => prefetchApiPath(ep.buildUrl(s.val));
          b.addEventListener('pointerenter', triggerApi);
          b.addEventListener('focus', triggerApi);
        }
        b.addEventListener('click', () => {
          samplesEl.querySelectorAll('.wb-chip').forEach((c) => c.classList.remove('active'));
          b.classList.add('active');
          input.value = s.val;
          runQuery({ allowPrefetch: true });
        });
        samplesEl.appendChild(b);
      });
    }

    async function fetchTzTag(lat, lon) {
      try {
        const r = await fetch(`${API_BASE}/v1/timezone?lat=${lat.toFixed(5)}&lon=${lon.toFixed(5)}`);
        if (!r.ok) return;
        const tz = await r.json();
        const tzEl = document.getElementById('map-tz');
        if (tzEl && tz.tzid) {
          tzEl.textContent = `${tz.tzid} (${tz.abbreviation} ${tz.utc_offset})`;
        }
      } catch {
        // Optional enrichment
      }
    }

    let querySeq = 0;

    async function prefetchVisitorShardIdle(lat, lon) {
      let mod;
      try {
        mod = await ensureWasmModule();
      } catch {
        return;
      }
      const warmClient = mod.TxgClient.routed('router.txg');
      try {
        if (typeof warmClient.stepPrefetchJson !== 'function') return;
        for (let round = 0; round < 8; round++) {
          await waitTxgIdle();
          const step = JSON.parse(warmClient.stepPrefetchJson(lat, lon));
          if (step.error || step.done) break;
          const fetched = await Promise.all(
            step.ranges.map(async (r) => [r, await fetchTxgRange(r)])
          );
          for (const [r, buf] of fetched) {
            warmClient.provideRange(r.path, r.offset, r.len, r.clamp_eof, buf);
          }
        }
      } catch (_) {
        // Best-effort prefetch
      } finally {
        warmClient.free();
      }
    }

    async function runQuery({ allowPrefetch = false } = {}) {
      const seq = ++querySeq;
      const epName = currentEp;
      const ep = ENDPOINTS[epName];
      const val = input.value;
      const path = ep.buildUrl(val);
      urlEl.textContent = (epName === 'wasm' || epName === 'txg') ? path : `GET ${path}`;
      if (openDemo) openDemo.href = ep.demoUrl(val);
      if (controller) {
        controller.abort();
        controller = null;
      }

      if (epName === 'txg') {
        statusEl.textContent = txgClientPromise ? 'fetching HTTP 206 Ranges...' : 'loading WASM + router.txg...';
        try {
          const client = await ensureTxgClient();
          if (seq !== querySeq) return;
          // Use visitorFocus if already resolved, without stalling the initial query on /v1/geoip.
          const focus = visitorFocus;
          const focusLat = focus ? focus.lat : NaN;
          const focusLon = focus ? focus.lon : NaN;
          const t0 = performance.now();
          const coordMatch = /^\s*(-?\d+(?:\.\d+)?)\s*,\s*(-?\d+(?:\.\d+)?)\s*$/.exec(val);
          const clickLat = coordMatch ? parseFloat(coordMatch[1]) : NaN;
          const clickLon = coordMatch ? parseFloat(coordMatch[2]) : NaN;
          if (coordMatch) focusMap(clickLat, clickLon, undefined, null, false);
          const data = coordMatch
            ? await runTxgQuery(client, () =>
                client.stepReverseJson(clickLat, clickLon, 3)
              )
            : await runTxgQuery(client, () => client.stepSearchJson(val, 3, focusLat, focusLon));
          if (seq !== querySeq) return;
          const dt = typeof data._exec_ms === 'number' ? data._exec_ms : Math.round(performance.now() - t0);
          delete data._exec_ms;
          const rs = data.range_stats || {};
          const kb = ((rs.bytes_fetched || 0) / 1024).toFixed(1);
          statusEl.textContent = `206 Range · 0 API calls · ${rs.rtt_rounds || 0} RTTs · ${rs.range_requests || 0} reqs · ${kb} KB · ${dt} ms`;
          outEl.innerHTML = highlightJson(data);
          const pt = ep.extractCoords(data);
          if (coordMatch) {
            focusMap(clickLat, clickLon, undefined, pt?.tz || null, false);
          } else if (pt) {
            focusMap(pt.lat, pt.lon, pt.zoom, pt.tz || null, true, pt.bbox || null, pt.polygon || null);
          }
          if (!visitorPrefetched) {
            visitorPrefetched = true;
            visitorFocusPromise.then((f) => {
              if (f) prefetchVisitorShardIdle(f.lat, f.lon).catch(() => {});
            });
          }
          if (!txgSamplesWarmStarted) {
            txgSamplesWarmStarted = true;
            txgWarmedKeys.add(val.trim().toLowerCase());
            const remaining = ENDPOINTS.txg.samples
              .map((s) => s.val)
              .filter((v) => v.trim().toLowerCase() !== val.trim().toLowerCase());
            const scheduleWarm = () => warmTxgValues(remaining, { respectSaveData: true, delayMs: 80 }).catch(() => {});
            if (typeof window.requestIdleCallback === 'function') {
              window.requestIdleCallback(scheduleWarm, { timeout: 1500 });
            } else {
              setTimeout(scheduleWarm, 400);
            }
          }
        } catch (err) {
          if (seq !== querySeq) return;
          statusEl.textContent = 'txg range error';
          outEl.textContent = String(err);
        }
        return;
      }

      if (epName === 'wasm') {
        statusEl.textContent = wasmEnginePromise ? 'running offline...' : 'loading 949 KB SF WASM pack...';
        try {
          const eng = await ensureWasmEngine();
          if (seq !== querySeq) return;
          const t0 = performance.now();
          const isPrefix = val.trim().split(/\s+/).length <= 2 && val.trim().length <= 12 && /^\d+\s+[A-Za-z]+$/.test(val.trim());
          const raw = isPrefix ? eng.autocompleteJson(val, 4) : eng.searchJson(val, 3);
          const dt = (performance.now() - t0).toFixed(2);
          const data = JSON.parse(raw);
          data.mode = isPrefix ? 'wasm_autocomplete_offline' : 'wasm_search_offline';
          data.ms = Number(dt);
          statusEl.textContent = `WASM offline · ${dt} ms · 0 API calls`;
          outEl.innerHTML = highlightJson(data);
          const pt = ep.extractCoords(data);
          if (pt) focusMap(pt.lat, pt.lon, pt.zoom, pt.tz || null, true, pt.bbox || null, pt.polygon || null);
        } catch (err) {
          if (seq !== querySeq) return;
          statusEl.textContent = 'wasm error';
          outEl.textContent = String(err);
        }
        return;
      }

      if (allowPrefetch) {
        const cached = apiPrefetchCache.get(path);
        if (cached && (cached.inflight || Date.now() - cached.ts < API_PREFETCH_TTL_MS)) {
          statusEl.textContent = 'fetching...';
          const resolved = cached.inflight ? await cached.promise : cached;
          if (seq !== querySeq) return;
          if (resolved && resolved.data) {
            statusEl.textContent = `${resolved.status} · ${resolved.dt} ms`;
            outEl.innerHTML = highlightJson(resolved.data);
            const pt = ep.extractCoords(resolved.data);
            if (pt) {
              focusMap(pt.lat, pt.lon, pt.zoom, pt.tz || null, true, pt.bbox || null, pt.polygon || null);
              if (!pt.tz) fetchTzTag(pt.lat, pt.lon);
            }
            return;
          }
        }
      }

      statusEl.textContent = 'fetching...';

      controller = new AbortController();
      const t0 = performance.now();
      try {
        const resp = await fetch(`${API_BASE}${path}`, { signal: controller.signal });
        if (seq !== querySeq) return;
        const dt = Math.round(performance.now() - t0);
        const data = await resp.json();
        if (seq !== querySeq) return;
        statusEl.textContent = `${resp.status} · ${dt} ms`;
        outEl.innerHTML = highlightJson(data);
        const pt = ep.extractCoords(data);
        if (pt) {
          focusMap(pt.lat, pt.lon, pt.zoom, pt.tz || null, true, pt.bbox || null, pt.polygon || null);
          if (!pt.tz) fetchTzTag(pt.lat, pt.lon);
        }
      } catch (err) {
        if (seq !== querySeq || (err && err.name === 'AbortError')) return;
        const sample = FALLBACK_DATA[epName];
        if (sample) {
          statusEl.textContent = 'cached sample';
          outEl.innerHTML = highlightJson(sample);
          const pt = ep.extractCoords(sample);
          if (pt) focusMap(pt.lat, pt.lon, pt.zoom, pt.tz || null, true, pt.bbox || null, pt.polygon || null);
        } else {
          statusEl.textContent = 'request error';
          outEl.textContent = String(err);
        }
      }
    }

    document.querySelectorAll('.wb-tab').forEach((tab) => {
      const epName = tab.getAttribute('data-ep') || 'search';
      const warmTab = () => {
        if (epName === 'wasm') {
          ensureWasmEngine().catch(() => {});
        } else if (epName !== 'txg') {
          const ep = ENDPOINTS[epName];
          if (ep?.samples?.[0]) prefetchApiPath(ep.buildUrl(ep.samples[0].val));
        }
      };
      tab.addEventListener('pointerenter', warmTab);
      tab.addEventListener('focus', warmTab);
      tab.addEventListener('click', () => {
        setTab(epName);
        input.value = ENDPOINTS[epName].samples[0].val;
        runQuery({ allowPrefetch: true });
      });
    });

    runBtn.addEventListener('click', () => runQuery({ allowPrefetch: false }));
    input.addEventListener('keydown', (e) => {
      if (e.key === 'Enter') runQuery({ allowPrefetch: false });
    });

    initHeroMap((lat, lon) => {
      if (currentEp !== 'txg') setTab('reverse');
      samplesEl.querySelectorAll('.wb-chip').forEach((c) => c.classList.remove('active'));
      input.value = `${lat.toFixed(5)}, ${lon.toFixed(5)}`;
      runQuery();
    });

    renderSamples();
    runQuery();
  }

  // ---------------------------------------------------------------------------
  // Interactive Equal Earth 128-Shard Atlas
  // ---------------------------------------------------------------------------
  function initPlanetaryAtlas() {
    const canvas = document.getElementById('atlas-canvas');
    const dots = window.TEXSPACE_WORLD_DOTS || window.WORLD_CITY_DOTS;
    if (!canvas || !window.TEXSPACE_SHARDS || !dots) return;
    const ctx = canvas.getContext('2d');
    const W = canvas.width;
    const H = canvas.height;
    const CX = W / 2;
    const CY = H / 2 + 4;
    const SCALE = 190;

    const A1 = 1.340264;
    const A2 = -0.081106;
    const A3 = 0.000893;
    const A4 = 0.003796;
    const M = Math.sqrt(3) / 2;

    function project(lonDeg, latDeg) {
      const lam = (lonDeg * Math.PI) / 180;
      const phi = (latDeg * Math.PI) / 180;
      const theta = Math.asin(Math.max(-1, Math.min(1, M * Math.sin(phi))));
      const t2 = theta * theta;
      const t6 = t2 * t2 * t2;
      const x = (2 * Math.sqrt(3) * lam * Math.cos(theta)) /
        (3 * (9 * A4 * t6 * t2 + 7 * A3 * t6 + 3 * A2 * t2 + A1));
      const y = theta * (A1 + A2 * t2 + t6 * (A3 + A4 * t2));
      return [CX + x * SCALE, CY - y * SCALE];
    }

    const shards = window.TEXSPACE_SHARDS;
    const tooltip = document.getElementById('atlas-tooltip');
    const cmdText = document.getElementById('atlas-cmd-text');
    const statCount = document.getElementById('atlas-stat-count');
    const statEntities = document.getElementById('atlas-stat-entities');
    const statSize = document.getElementById('atlas-stat-size');

    // Keep preset shard matching aligned with `scripts/publish_r2.py:build_presets()`
    // so the atlas shard count and emitted `texspace pull <preset>` command match R2 manifest.json.
    const EU_PREFIXES = ['gb_', 'ie_', 'de_', 'fr_', 'nl_', 'be_', 'ch_', 'at_', 'it_', 'es_', 'pl_', 'dk_', 'se_', 'cz_', 'eu_', 'ru_'];
    const APAC_PREFIXES = ['jp_', 'kr_', 'tw_', 'sg_', 'au_', 'nz_', 'cn_', 'in_', 'sea_', 'asia_'];

    function matchPreset(shard, preset) {
      if (preset === 'planet') return true;
      if (preset === 'us') return shard.id.startsWith('us_');
      if (preset === 'eu') return EU_PREFIXES.some((p) => shard.id.startsWith(p));
      if (preset === 'apac') return APAC_PREFIXES.some((p) => shard.id.startsWith(p));
      if (preset === 'gb') return shard.id.startsWith('gb_');
      return shard.id === preset;
    }

    let activePreset = 'planet';
    let hoveredShard = null;
    let selectedShard = null;

    const projectedShards = shards.map((s) => {
      const [minLat, minLon, maxLat, maxLon] = s.bbox;
      const lo0 = Math.max(-179.5, Math.min(179.5, minLon));
      const lo1 = Math.max(-179.5, Math.min(179.5, maxLon));
      const pts = [];
      const steps = 6;
      for (let i = 0; i <= steps; i++) pts.push(project(lo0 + (lo1 - lo0) * (i / steps), maxLat));
      for (let i = 1; i <= steps; i++) pts.push(project(lo1, maxLat - (maxLat - minLat) * (i / steps)));
      for (let i = 1; i <= steps; i++) pts.push(project(lo1 - (lo1 - lo0) * (i / steps), minLat));
      for (let i = 1; i < steps; i++) pts.push(project(lo0, minLat + (maxLat - minLat) * (i / steps)));
      let x0 = 1e9, y0 = 1e9, x1 = -1e9, y1 = -1e9;
      pts.forEach(([px, py]) => {
        if (px < x0) x0 = px; if (px > x1) x1 = px;
        if (py < y0) y0 = py; if (py > y1) y1 = py;
      });
      return { ...s, pts, area: (x1 - x0) * (y1 - y0), x0, y0, x1, y1 };
    });

    function pointInPoly(px, py, pts) {
      let inside = false;
      for (let i = 0, j = pts.length - 1; i < pts.length; j = i++) {
        const [xi, yi] = pts[i], [xj, yj] = pts[j];
        const hit = ((yi > py) !== (yj > py)) &&
          (px < ((xj - xi) * (py - yi)) / ((yj - yi) || 1e-9) + xi);
        if (hit) inside = !inside;
      }
      return inside;
    }

    function shardTxgMb(s) {
      return typeof s.txg_mb === 'number' ? s.txg_mb : (s.core_mb || 0) / 5.0;
    }

    function updateSummary() {
      const list = selectedShard
        ? [selectedShard]
        : projectedShards.filter((s) => matchPreset(s, activePreset));
      const totalEnt = list.reduce((a, s) => a + (s.entities || 0), 0);
      const shardsMb = list.reduce((a, s) => a + shardTxgMb(s), 0);
      const routerExtraMb = list.length > 1 ? 504.3 : 0; // router.txg (504.3 MB) for multi-shard routing
      const totalGb = (shardsMb + routerExtraMb) / 1000;
      const target = selectedShard ? selectedShard.id : activePreset;
      if (cmdText) {
        if (list.length === 1) {
          const id = escapeHtml(list[0].id);
          cmdText.innerHTML = `<span class="prompt">$</span> texspace txg --txg <strong>https://shards.texspace.dev/txg/v4/shards/${id}.txg</strong> "Main St"`;
        } else {
          cmdText.innerHTML = `<span class="prompt">$</span> texspace txg --txg <strong>https://shards.texspace.dev/txg/v4</strong> "10 Downing Street, London"`;
        }
      }
      if (statCount) statCount.textContent = `${list.length} shard${list.length === 1 ? '' : 's'}`;
      if (statEntities) {
        statEntities.textContent = totalEnt >= 1e6
          ? `${(totalEnt / 1e6).toFixed(1)}M entities`
          : `${Math.round(totalEnt / 1e3).toLocaleString()}K entities`;
      }
      if (statSize) statSize.textContent = totalGb >= 1 ? `${totalGb.toFixed(1)} GB .txg` : `${Math.max(1, Math.round(shardsMb))} MB .txg`;
    }

    function render() {
      const light = isLightTheme();
      ctx.clearRect(0, 0, W, H);
      ctx.beginPath();
      for (let lat = -90; lat <= 90; lat += 3) {
        const [x, y] = project(-180, lat);
        if (lat === -90) ctx.moveTo(x, y); else ctx.lineTo(x, y);
      }
      for (let lat = 90; lat >= -90; lat -= 3) {
        const [x, y] = project(180, lat);
        ctx.lineTo(x, y);
      }
      ctx.closePath();
      ctx.fillStyle = light ? '#ffffff' : '#0b0e13';
      ctx.fill();
      ctx.strokeStyle = light ? 'rgba(15, 23, 42, 0.18)' : 'rgba(148, 163, 184, 0.22)';
      ctx.lineWidth = 1;
      ctx.stroke();

      ctx.save();
      ctx.clip();

      ctx.lineWidth = 0.6;
      for (let lon = -150; lon <= 150; lon += 30) {
        ctx.beginPath();
        for (let lat = -90; lat <= 90; lat += 5) {
          const [x, y] = project(lon, lat);
          if (lat === -90) ctx.moveTo(x, y); else ctx.lineTo(x, y);
        }
        ctx.strokeStyle = light ? 'rgba(15, 23, 42, 0.06)' : 'rgba(148, 163, 184, 0.07)';
        ctx.stroke();
      }
      [-60, -30, 0, 30, 60].forEach((lat) => {
        ctx.beginPath();
        for (let lon = -180; lon <= 180; lon += 6) {
          const [x, y] = project(lon, lat);
          if (lon === -180) ctx.moveTo(x, y); else ctx.lineTo(x, y);
        }
        ctx.strokeStyle = lat === 0
          ? (light ? 'rgba(15, 23, 42, 0.15)' : 'rgba(148, 163, 184, 0.16)')
          : (light ? 'rgba(15, 23, 42, 0.06)' : 'rgba(148, 163, 184, 0.07)');
        ctx.stroke();
      });

      for (let i = 0; i < dots.length; i += 3) {
        const [x, y] = project(dots[i] / 10, dots[i + 1] / 10);
        const tier = dots[i + 2];
        ctx.fillStyle = light
          ? (tier >= 3 ? 'rgba(15, 23, 42, 0.68)' : tier === 2 ? 'rgba(51, 65, 85, 0.42)' : 'rgba(100, 116, 139, 0.22)')
          : (tier >= 3 ? 'rgba(226, 232, 240, 0.72)' : tier === 2 ? 'rgba(148, 163, 184, 0.44)' : 'rgba(148, 163, 184, 0.20)');
        const sz = tier >= 3 ? 2 : 1.3;
        ctx.fillRect(x - sz / 2, y - sz / 2, sz, sz);
      }

      const sorted = [...projectedShards].sort((a, b) => b.area - a.area);
      sorted.forEach((s) => {
        const isPreset = selectedShard ? (selectedShard.id === s.id) : matchPreset(s, activePreset);
        const isHover = hoveredShard && hoveredShard.id === s.id;
        ctx.beginPath();
        s.pts.forEach(([px, py], i) => {
          if (i === 0) ctx.moveTo(px, py); else ctx.lineTo(px, py);
        });
        ctx.closePath();

        if (isHover) {
          ctx.fillStyle = light ? 'rgba(5, 150, 105, 0.24)' : 'rgba(45, 212, 160, 0.28)';
          ctx.strokeStyle = light ? '#059669' : '#2dd4a0';
          ctx.lineWidth = 1.6;
        } else if (isPreset) {
          ctx.fillStyle = activePreset === 'planet' && !selectedShard
            ? (light ? 'rgba(5, 150, 105, 0.06)' : 'rgba(45, 212, 160, 0.05)')
            : (light ? 'rgba(5, 150, 105, 0.16)' : 'rgba(45, 212, 160, 0.16)');
          ctx.strokeStyle = activePreset === 'planet' && !selectedShard
            ? (light ? 'rgba(5, 150, 105, 0.36)' : 'rgba(45, 212, 160, 0.30)')
            : (light ? 'rgba(5, 150, 105, 0.85)' : 'rgba(45, 212, 160, 0.85)');
          ctx.lineWidth = activePreset === 'planet' && !selectedShard ? 0.75 : 1.25;
        } else {
          ctx.fillStyle = light ? 'rgba(15, 23, 42, 0.015)' : 'rgba(148, 163, 184, 0.015)';
          ctx.strokeStyle = light ? 'rgba(15, 23, 42, 0.12)' : 'rgba(148, 163, 184, 0.11)';
          ctx.lineWidth = 0.5;
        }
        ctx.fill();
        ctx.stroke();
      });

      ctx.restore();
    }

    function hitTest(clientX, clientY) {
      const rect = canvas.getBoundingClientRect();
      const x = ((clientX - rect.left) / rect.width) * W;
      const y = ((clientY - rect.top) / rect.height) * H;
      let best = null;
      for (const s of projectedShards) {
        if (x < s.x0 || x > s.x1 || y < s.y0 || y > s.y1) continue;
        if (pointInPoly(x, y, s.pts) && (!best || s.area < best.area)) {
          best = s;
        }
      }
      return { best, relX: clientX - rect.left, relY: clientY - rect.top, rectW: rect.width };
    }

    canvas.addEventListener('mousemove', (e) => {
      const { best, relX, relY, rectW } = hitTest(e.clientX, e.clientY);
      if (best !== hoveredShard) {
        hoveredShard = best;
        render();
      }
      if (best && tooltip) {
        const mb = shardTxgMb(best);
        const sizeLabel = mb >= 1000 ? `${(mb / 1000).toFixed(2)} GB .txg` : `${Math.round(mb)} MB .txg`;
        tooltip.style.display = 'block';
        tooltip.style.left = `${Math.min(rectW - 255, Math.max(10, relX + 12))}px`;
        tooltip.style.top = `${Math.max(10, relY - 10)}px`;
        tooltip.innerHTML = `
          <div style="color:var(--accent);font-weight:600;margin-bottom:2px;">${escapeHtml(best.id)} &middot; ${escapeHtml(best.name)}</div>
          <div>${best.entities.toLocaleString()} entities &middot; ${sizeLabel}</div>
          <div style="color:var(--muted);font-size:10.5px;">click to select</div>
        `;
      } else if (tooltip) {
        tooltip.style.display = 'none';
      }
    });

    canvas.addEventListener('mouseleave', () => {
      hoveredShard = null;
      if (tooltip) tooltip.style.display = 'none';
      render();
    });

    canvas.addEventListener('click', (e) => {
      const { best } = hitTest(e.clientX, e.clientY);
      if (best) {
        selectedShard = (selectedShard && selectedShard.id === best.id) ? null : best;
        document.querySelectorAll('.preset-pill').forEach((p) => p.classList.remove('active'));
        if (!selectedShard) {
          document.querySelector(`.preset-pill[data-preset="${activePreset}"]`)?.classList.add('active');
        }
        updateSummary();
        render();
      }
    });

    document.querySelectorAll('.preset-pill').forEach((pill) => {
      pill.addEventListener('click', () => {
        document.querySelectorAll('.preset-pill').forEach((p) => p.classList.remove('active'));
        pill.classList.add('active');
        activePreset = pill.getAttribute('data-preset') || 'planet';
        selectedShard = null;
        updateSummary();
        render();
      });
    });

    window.addEventListener('texspace:themechange', () => render());
    updateSummary();
    render();
  }

  function initCodeTabs() {
    document.querySelectorAll('.code-shell').forEach((shell) => {
      const tabs = shell.querySelectorAll('.code-tab');
      const panes = shell.querySelectorAll('.code-pane');
      tabs.forEach((tab) => {
        tab.addEventListener('click', () => {
          const id = tab.getAttribute('data-tab');
          tabs.forEach((t) => t.classList.remove('active'));
          panes.forEach((p) => p.classList.remove('active'));
          tab.classList.add('active');
          shell.querySelector(`#pane-${id}`)?.classList.add('active');
        });
      });
    });
  }

  document.addEventListener('DOMContentLoaded', () => {
    wireCopyButtons();
    checkHealth();
    initWorkbench();
    initPlanetaryAtlas();
    initCodeTabs();
  });
})();
