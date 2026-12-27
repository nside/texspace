/**
 * `texspace` — Serverless planet-scale geocoding SDK for Browsers, Cloudflare Workers, Node, Deno, and Bun.
 *
 * Zero runtime npm dependencies. Powered by pure-Rust WebAssembly (`texspace_wasm_bg.wasm`)
 * querying static `.txg` archives over HTTP `206 Partial Content` Range requests (or offline `.txw.zst` packs).
 */

import initWasm, {
  TexspaceWasm,
  TxgClient,
  encodeSpatialJson,
  parseDirectLocationJson,
} from "./wasm/texspace_wasm.js?v=40";

let wasmInitPromise = null;

async function ensureWasmInitialized(wasmSource) {
  if (!wasmInitPromise) {
    wasmInitPromise = (async () => {
      if (wasmSource !== undefined) {
        await initWasm({ module_or_path: wasmSource });
        return;
      }
      // In Node.js, `fetch(file://...)` is not supported for local `.wasm` files; load via `fs` cleanly.
      if (typeof process !== "undefined" && process.versions?.node && typeof window === "undefined") {
        const [{ readFileSync }, { fileURLToPath }] = await Promise.all([
          import("node:fs"),
          import("node:url"),
        ]);
        const wasmPath = fileURLToPath(new URL("./wasm/texspace_wasm_bg.wasm", import.meta.url));
        await initWasm({ module_or_path: readFileSync(wasmPath) });
        return;
      }
      await initWasm();
    })();
  }
  return wasmInitPromise;
}

const PUBLIC_V4 = "https://shards.texspace.dev/txg/v4";
const privateTransports = new WeakSet();
const uncachedRanges = new WeakSet();

function archivePath(url) {
  return String(url || "").split(/[?#]/, 1)[0].replace(/\/+$/, "");
}

// Resolve the main shard separately from sibling sidecars. Never copy a shard's
// signed query string onto a layer, overlay or timezone URL.
function rangeResolver(baseUrl) {
  const base = String(baseUrl || "").split("#", 1)[0];
  const path = archivePath(base);
  const file = path.endsWith(".txg") ? path.slice(path.lastIndexOf("/") + 1) : null;
  let dir = file ? path.slice(0, -file.length) : `${path}/`;
  if (file && dir.startsWith(PUBLIC_V4 + "/") && dir.endsWith("/shards/")) {
    dir = dir.slice(0, -"shards/".length);
  }
  return (reqPath) => {
    if (/^https?:\/\//i.test(reqPath)) return reqPath.split("#", 1)[0];
    if (file && reqPath === file) return base;
    return `${dir}${reqPath}`;
  };
}

function validLength(req, length) {
  return length === req.len || (req.clamp_eof && length > 0 && length < req.len);
}

function expectedRangeLength(resp, req, useQueryRange) {
  // Only the explicit ?r= slice protocol responds with 200. Reject a whole
  // archive before attempting to buffer it when an origin ignores Range.
  const cr = resp.headers.get("Content-Range");
  const match = /^bytes (\d+)-(\d+)\/(\d+|\*)$/i.exec(cr);
  const start = Number(match?.[1]);
  const end = Number(match?.[2]);
  const total = match?.[3] === "*" ? Infinity : Number(match?.[3]);
  const length = end - start + 1;
  const contentLength = resp.headers.get("Content-Length");
  if ((resp.status !== 206 && !(useQueryRange && resp.status === 200)) ||
      start !== req.offset || end >= total || !validLength(req, length) ||
      (length !== req.len && end + 1 !== total) ||
      (contentLength !== null && Number(contentLength) !== length)) {
    resp.body?.cancel().catch(() => {});
    throw new Error(`Invalid TXG Range response: HTTP ${resp.status}, Content-Range ${cr}, expected bytes=${req.offset}-${req.offset + req.len - 1}`);
  }
  return length;
}

/**
 * Create an HTTP `206 Partial Content` byte-range transport rooted at `baseUrl`.
 */
export function httpRangeTransport(baseUrl, options = {}) {
  const resolve = rangeResolver(baseUrl);
  const fetchImpl = options.fetch || globalThis.fetch;
  if (typeof fetchImpl !== "function") {
    throw new Error("No `fetch` implementation available; pass `options.fetch` or `options.transport`.");
  }
  const extraHeaders = options.headers || {};
  const hasExtraHeaders = Object.keys(extraHeaders).length > 0;
  const baseOrigin = hasExtraHeaders
    ? new URL(baseUrl, globalThis.location?.href || "file:///").origin
    : null;
  const rawMax = options.maxConcurrent ?? 16;
  const maxConcurrent =
    rawMax === Infinity ? Infinity : Math.max(1, Math.floor(Number(rawMax) || 16));
  let activeFetches = 0;
  const waitQueue = [];
  const withConcurrencyLimit = async (fn) => {
    if (activeFetches >= maxConcurrent) {
      await new Promise((resolve) => waitQueue.push(resolve));
    }
    activeFetches += 1;
    try {
      return await fn();
    } finally {
      activeFetches -= 1;
      if (waitQueue.length > 0) waitQueue.shift()();
    }
  };
  const transport = async (req) => {
    const url = resolve(req.path);
    const external = /^https?:\/\//i.test(req.path) && hasExtraHeaders && new URL(url).origin !== baseOrigin;
    const useQueryRange = options.queryRange ??
      (!hasExtraHeaders && !url.includes("?") && /^https:\/\/shards\.texspace\.dev\/txg\//i.test(url));
    const end = req.offset + req.len - 1;
    const reqUrl = useQueryRange
      ? `${url}${url.includes("?") ? "&" : "?"}r=${req.offset}-${end}`
      : url;
    const init = { headers: external ? {} : { ...extraHeaders } };
    if (!useQueryRange) init.headers.Range = `bytes=${req.offset}-${end}`;
    if (options.cf) {
      init.cf = options.cf;
    }
    return withConcurrencyLimit(async () => {
      for (let attempt = 0; attempt < 2; attempt++) {
        try {
          const resp = await fetchImpl(reqUrl, init);
          const expected = expectedRangeLength(resp, req, useQueryRange);
          const bytes = new Uint8Array(await resp.arrayBuffer());
          if (bytes.length !== expected) {
            throw new Error(`Invalid TXG Range size: received ${bytes.length}, expected ${expected}`);
          }
          if (/\b(no-store|no-cache|private)\b/i.test(resp.headers.get("Cache-Control")) ||
              resp.headers.has("Vary")) {
            uncachedRanges.add(bytes);
          }
          return bytes;
        } catch (err) {
          if (attempt === 1) throw err;
        }
      }
    });
  };
  // A custom fetch function may attach credentials or select a private catalog.
  if (hasExtraHeaders || (options.fetch && options.fetch !== globalThis.fetch)) {
    privateTransports.add(transport);
  }
  return transport;
}

/**
 * Wrap any `RangeTransport` with:
 *   1. In-flight request coalescing (concurrent queries / background warmers share one HTTP 206 fetch)
 *   2. Bounded in-memory LRU byte-range cache (works even in Safari Private Mode / non-HTTPS / Node)
 *   3. Persistent browser / Edge Cache API storage (`caches.open`) across page reloads
 *
 * Because immutable `.txg` byte ranges never change for a given release URL, returning visitors
 * get 0-RTT router boot and instant sub-50ms repeat or pre-warmed queries.
 */
export function cachedRangeTransport(baseUrl, inner, cacheName = "texspace-txg-v4") {
  const resolve = rangeResolver(baseUrl);
  const MAX_MEM_ENTRIES = 512;
  const MAX_MEM_BYTES = 24 * 1024 * 1024;
  const memCache = new Map();
  let memBytes = 0;
  const inflight = new Map();
  let cachePromise = null;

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

  function getCache() {
    if (cachePromise !== null) return cachePromise;
    if (typeof globalThis.caches === "undefined" || typeof Response === "undefined") {
      cachePromise = Promise.resolve(null);
      return cachePromise;
    }
    try {
      cachePromise =
        typeof globalThis.caches.open === "function"
          ? globalThis.caches.open(cacheName).catch(() => null)
          : Promise.resolve(globalThis.caches.default || null);
    } catch {
      cachePromise = Promise.resolve(null);
    }
    return cachePromise;
  }

  return async (req) => {
    const url = resolve(req.path);
    const end = req.offset + req.len - 1;
    const cacheKey = `${url}${url.includes("?") ? "&" : "?"}txg_range_v2=${req.offset}-${end}${req.clamp_eof ? "-probe" : ""}`;

    const memHit = memGet(cacheKey);
    if (memHit) {
      return memHit;
    }

    const pending = inflight.get(cacheKey);
    if (pending) {
      return pending;
    }

    const promise = (async () => {
      const cache = privateTransports.has(inner) || url.includes("?") ? null : await getCache();
      if (cache) {
        try {
          const hit = await cache.match(cacheKey);
          if (hit) {
            const buf = new Uint8Array(await hit.arrayBuffer());
            if (validLength(req, buf.byteLength)) {
              memSet(cacheKey, buf);
              return buf;
            }
          }
        } catch {
          // Ignore Cache API read errors (e.g. private mode / quota).
        }
      }

      const bytes = await inner(req);
      if (!validLength(req, bytes.byteLength)) {
        throw new Error(`Invalid TXG Range size: received ${bytes.byteLength}, expected ${req.len}`);
      }
      if (uncachedRanges.has(bytes)) return bytes;
      memSet(cacheKey, bytes);
      if (cache && bytes.byteLength > 0) {
        try {
          const resp = new Response(bytes.slice().buffer, {
            status: 200,
            headers: {
              "Content-Type": "application/octet-stream",
              "Cache-Control": "public, max-age=31536000, immutable",
            },
          });
          cache.put(cacheKey, resp).catch(() => {});
        } catch {
          // Ignore Cache API write errors.
        }
      }
      return bytes;
    })();

    inflight.set(cacheKey, promise);
    try {
      return await promise;
    } finally {
      inflight.delete(cacheKey);
    }
  };
}

function buildTransport(baseUrl, options) {
  const raw = httpRangeTransport(baseUrl, options);
  const cacheOpt = options.cache ?? "auto";
  if (cacheOpt === false) {
    return raw;
  }
  const name = typeof cacheOpt === "string" && cacheOpt !== "auto" ? cacheOpt : "texspace-txg-v4";
  return cachedRangeTransport(baseUrl, raw, name);
}

function releaseRoot(root, manifest) {
  if (!Object.hasOwn(manifest, "release")) return root;
  if (typeof manifest.release !== "string" || !/^[0-9a-f]{64}$/.test(manifest.release)) {
    throw new Error("Invalid TXG manifest release");
  }
  // Never follow an arbitrary origin or prefix supplied by the manifest.
  return `${root}/releases/${manifest.release}`;
}

function lazyRangeTransport(openRelease) {
  let pending;
  return async (req) => {
    pending ??= openRelease().catch((error) => {
      pending = null;
      throw error;
    });
    const transport = await pending;
    return transport(req);
  };
}

/** Pin each HTTP client to a single immutable release on its first archive read. */
export function createRangeTransport(baseUrl, options = {}) {
  if (options.transport) return options.transport;
  const base = String(baseUrl || "");
  const path = archivePath(base);
  const publicShard = path.startsWith(PUBLIC_V4 + "/shards/") && path.endsWith(".txg");
  const pin = options.releaseManifest ?? (path === PUBLIC_V4 || publicShard);
  if (!pin || base.includes("?") || (path.endsWith(".txg") && !publicShard)) {
    return buildTransport(base, options);
  }
  return lazyRangeTransport(async () => {
    const root = publicShard ? PUBLIC_V4 : path;
    const fetchImpl = options.fetch || globalThis.fetch;
    const resp = await fetchImpl(`${root}/manifest.json`, { headers: options.headers, cache: "no-store" });
    if (resp.status === 404) return buildTransport(base, options);
    if (!resp.ok) throw new Error(`TXG manifest request failed: HTTP ${resp.status}`);
    const pinned = releaseRoot(root, await resp.json());
    return buildTransport(pinned + path.slice(root.length), options);
  });
}

/**
 * Create a zero-egress Cloudflare Workers R2 bucket transport (`env.TXG_BUCKET`).
 */
export function r2BucketTransport(bucket, prefix = "txg/v4") {
  return lazyRangeTransport(async () => {
    let root = String(prefix || "").replace(/^\/+|\/+$/g, "");
    if (root === "txg/v4") {
      const manifest = await bucket.get(`${root}/manifest.json`);
      if (manifest) {
        const json = new TextDecoder().decode(await manifest.arrayBuffer());
        root = releaseRoot(root, JSON.parse(json));
      }
    }
    return async (req) => {
      const key = root ? `${root}/${req.path}` : req.path;
      const obj = await bucket.get(key, {
        range: { offset: req.offset, length: req.len },
      });
      if (!obj) throw new Error(`Missing TXG object in R2 bucket: ${key}`);
      const bytes = new Uint8Array(await obj.arrayBuffer());
      if (!validLength(req, bytes.length) ||
          (bytes.length < req.len && obj.size !== undefined && req.offset + bytes.length !== obj.size)) {
        throw new Error(`Invalid R2 TXG Range size for ${key}`);
      }
      return bytes;
    };
  });
}

function nowMs() {
  return typeof performance !== "undefined" && typeof performance.now === "function"
    ? performance.now()
    : Date.now();
}

function isSaveDataConnection() {
  const conn = typeof navigator !== "undefined" ? navigator.connection : null;
  if (!conn) return false;
  if (conn.saveData) return true;
  return conn.effectiveType === "slow-2g" || conn.effectiveType === "2g";
}

function normalizeWarmItem(item) {
  if (typeof item === "string") {
    const q = item.trim();
    return q ? { type: "search", query: q, limit: 3 } : null;
  }
  if (!item || typeof item !== "object") return null;
  const type = item.type || "search";
  if (type === "search" || type === "verify" || type === "autocomplete") {
    const q = String(item.query || "").trim();
    return q ? { type, query: q, limit: item.limit ?? (type === "autocomplete" ? 5 : 3), focus: item.focus } : null;
  }
  if (type === "reverse") {
    const lat = Number(item.lat);
    const lon = Number(item.lon);
    return Number.isFinite(lat) && Number.isFinite(lon)
      ? { type: "reverse", lat, lon, limit: item.limit ?? 1 }
      : null;
  }
  if (type === "timezone") {
    const lat = Number(item.lat);
    const lon = Number(item.lon);
    return Number.isFinite(lat) && Number.isFinite(lon)
      ? { type: "timezone", lat, lon, tzPath: item.tzPath || "tz.txg", timestamp: item.timestamp }
      : null;
  }
  if (type === "layer") {
    const layerPath = String(item.layerPath || item.layer || "").trim();
    const lat = Number(item.lat);
    const lon = Number(item.lon);
    return layerPath && Number.isFinite(lat) && Number.isFinite(lon)
      ? {
          type: "layer",
          layerPath,
          lat,
          lon,
          includeGeometry: Boolean(item.includeGeometry ?? item.geometry ?? false),
          maxMatches: item.maxMatches ?? item.limit ?? 16,
        }
      : null;
  }
  if (type === "enrich") {
    const lat = Number(item.lat);
    const lon = Number(item.lon);
    return Number.isFinite(lat) && Number.isFinite(lon)
      ? {
          type: "enrich",
          lat,
          lon,
          reverse: item.reverse ?? true,
          timezone: item.timezone ?? true,
          spatial: item.spatial ?? false,
          tzPath: item.tzPath || item.tz_path || null,
          timestamp: item.timestamp,
          layers: Array.isArray(item.layers) ? item.layers.map(String) : [],
          includeGeometry: Boolean(item.includeGeometry ?? item.include_geometry ?? false),
        }
      : null;
  }
  if (type === "nearby") {
    const q = item.query != null ? String(item.query).trim() : null;
    const lat = item.lat !== undefined && item.lat !== null ? Number(item.lat) : null;
    const lon = item.lon !== undefined && item.lon !== null ? Number(item.lon) : null;
    if (!q && (!Number.isFinite(lat) || !Number.isFinite(lon))) return null;
    const [fla, flo] = Array.isArray(item.focus) ? item.focus : [item.focus_lat, item.focus_lon];
    return {
      type: "nearby",
      query: q || null,
      category: item.category ?? null,
      lat: Number.isFinite(lat) ? lat : null,
      lon: Number.isFinite(lon) ? lon : null,
      radius_m: Number(item.radius_m ?? item.radiusM ?? item.radius ?? 2000),
      limit: Number(item.limit ?? 10),
      include_planet: item.include_planet ?? item.includePlanet ?? true,
      include_overlays: item.include_overlays ?? item.includeOverlays ?? true,
      focus_lat: Number.isFinite(fla) ? Number(fla) : null,
      focus_lon: Number.isFinite(flo) ? Number(flo) : null,
    };
  }
  if (type === "prefetch") {
    return {
      type: "prefetch",
      lat: item.lat !== undefined && item.lat !== null ? Number(item.lat) : NaN,
      lon: item.lon !== undefined && item.lon !== null ? Number(item.lon) : NaN,
    };
  }
  return null;
}

function warmItemKey(norm) {
  if (norm.type === "search" || norm.type === "verify" || norm.type === "autocomplete") {
    const f = Array.isArray(norm.focus) ? `@${norm.focus[0].toFixed(2)},${norm.focus[1].toFixed(2)}` : "";
    return `${norm.type}:${norm.query.toLowerCase()}${f}`;
  }
  if (norm.type === "reverse") {
    return `r:${norm.lat.toFixed(4)},${norm.lon.toFixed(4)}`;
  }
  if (norm.type === "timezone") {
    return `tz:${norm.tzPath}:${norm.lat.toFixed(2)},${norm.lon.toFixed(2)}`;
  }
  if (norm.type === "layer") {
    return `ly:${norm.layerPath}:${norm.lat.toFixed(4)},${norm.lon.toFixed(4)}:${norm.includeGeometry ? 1 : 0}`;
  }
  if (norm.type === "enrich") {
    return `enr:${norm.lat.toFixed(4)},${norm.lon.toFixed(4)}:${norm.layers.join(",")}:${norm.includeGeometry ? 1 : 0}`;
  }
  if (norm.type === "nearby") {
    const loc = norm.query ? norm.query.toLowerCase() : `${norm.lat?.toFixed(4)},${norm.lon?.toFixed(4)}`;
    return `nb:${loc}:${norm.category || ""}:${norm.radius_m}:${norm.include_planet ? 1 : 0}`;
  }
  return `pf:${Number.isFinite(norm.lat) ? norm.lat.toFixed(2) : ""},${Number.isFinite(norm.lon) ? norm.lon.toFixed(2) : ""}`;
}

export class Texspace {
  #client;
  #transport;
  #initInfo;
  #queue;
  #activeQueries;
  #idleWaiters;
  #warmedKeys;
  #warmingKeys;

  constructor(client, transport, initInfo = { kind: "routed", path: "router.txg" }) {
    this.#client = client;
    this.#transport = transport;
    this.#initInfo = initInfo;
    // Serialize calls against the single WASM `TxgClient` instance (shares in-memory block cache safely).
    this.#queue = Promise.resolve();
    this.#activeQueries = 0;
    this.#idleWaiters = [];
    this.#warmedKeys = new Set();
    this.#warmingKeys = new Set();
  }

  /**
   * Open a routed multi-shard archive (e.g. `"https://shards.texspace.dev/txg/v4"`).
   */
  static async open(baseUrl, options = {}) {
    if (archivePath(baseUrl).endsWith(".txg")) return Texspace.openShard(baseUrl, options);
    await ensureWasmInitialized(options.wasm);
    const transport = createRangeTransport(baseUrl, options);
    const routerPath = options.routerPath || "router.txg";
    const client = TxgClient.routed(routerPath);
    if (Array.isArray(options.overlays)) {
      for (const ov of options.overlays) {
        if (typeof ov === "string" && ov.trim()) {
          client.addOverlayPath(ov.trim());
        }
      }
    }
    return new Texspace(client, transport, { kind: "routed", path: routerPath });
  }

  /**
   * Open a standalone single `.txg` shard (e.g. `"https://shards.texspace.dev/txg/v4/shards/us_ca.txg"`).
   */
  static async openShard(shardUrl, options = {}) {
    await ensureWasmInitialized(options.wasm);
    const transport = createRangeTransport(shardUrl, options);
    const fileName = archivePath(shardUrl).split("/").pop() || "shard.txg";
    const client = TxgClient.singleShard(fileName);
    if (Array.isArray(options.overlays)) {
      for (const ov of options.overlays) {
        if (typeof ov === "string" && ov.trim()) {
          client.addOverlayPath(ov.trim());
        }
      }
    }
    return new Texspace(client, transport, { kind: "single", path: fileName });
  }

  #notifyIdleIfDone() {
    if (this.#activeQueries === 0 && this.#idleWaiters.length > 0) {
      const waiters = this.#idleWaiters.splice(0, this.#idleWaiters.length);
      for (const fn of waiters) fn();
    }
  }

  #waitUntilIdle(signal) {
    if (this.#activeQueries === 0 || signal?.aborted) {
      return Promise.resolve();
    }
    return new Promise((resolve) => {
      const done = () => {
        if (signal) signal.removeEventListener("abort", onAbort);
        resolve();
      };
      const onAbort = () => {
        const idx = this.#idleWaiters.indexOf(done);
        if (idx >= 0) this.#idleWaiters.splice(idx, 1);
        resolve();
      };
      this.#idleWaiters.push(done);
      if (signal) signal.addEventListener("abort", onAbort, { once: true });
    });
  }

  async #run(stepFn) {
    this.#activeQueries += 1;
    const exec = async () => {
      const t0 = nowMs();
      this.#client.beginQuery();
      for (let round = 0; round < 16; round++) {
        const step = JSON.parse(stepFn(this.#client));
        if (step.error) {
          throw new Error(step.error);
        }
        if (step.done) {
          const result = step.result;
          result.elapsed_ms = Math.round((nowMs() - t0) * 100) / 100;
          return result;
        }
        const fetched = await Promise.all(
          step.ranges.map(async (r) => [r, await this.#transport(r)])
        );
        for (const [r, buf] of fetched) {
          this.#client.provideRange(r.path, r.offset, r.len, r.clamp_eof, buf);
        }
        this.#client.finishRound();
      }
      throw new Error("TXG query exceeded maximum Sans-I/O range rounds (16)");
    };
    const next = this.#queue.then(exec, exec);
    this.#queue = next.catch(() => {});
    try {
      return await next;
    } finally {
      this.#activeQueries = Math.max(0, this.#activeQueries - 1);
      this.#notifyIdleIfDone();
    }
  }

  async search(query, options = {}) {
    const limit = options.limit ?? 5;
    const [fla, flo] = options.focus ?? [NaN, NaN];
    return this.#run((c) => c.stepSearchJson(String(query || ""), limit, fla, flo));
  }

  async verify(query, options = {}) {
    const [fla, flo] = options.focus ?? [NaN, NaN];
    return this.#run((c) => c.stepVerifyJson(String(query || ""), fla, flo));
  }

  async autocomplete(prefix, options = {}) {
    const limit = options.limit ?? 5;
    const [fla, flo] = options.focus ?? [NaN, NaN];
    return this.#run((c) => c.stepAutocompleteJson(String(prefix || ""), limit, fla, flo));
  }

  async reverse(lat, lon, options = {}) {
    const limit = options.limit ?? 5;
    return this.#run((c) => c.stepReverseJson(Number(lat), Number(lon), limit));
  }

  /**
   * Structured field geocoding (`{ housenumber, street, unit, neighbourhood, locality, county, region, postcode, country }`)
   * with per-field concordance scoring and explicit `field_matches` / `field_conflicts`.
   */
  async structured(query, options = {}) {
    const limit = options.limit ?? 5;
    const [fla, flo] = options.focus ?? [NaN, NaN];
    const payload = JSON.stringify(query || {});
    return this.#run((c) => c.stepStructuredJson(payload, limit, fla, flo));
  }

  /**
   * Serverless IANA timezone lookup against static `tz.txg` (1–2 HTTP 206 Range requests, 0 API calls).
   */
  async timezone(lat, lon, options = {}) {
    const tzPath = options.tzPath || "tz.txg";
    const ts =
      options.timestamp !== undefined && options.timestamp !== null
        ? Number(options.timestamp)
        : Math.floor(Date.now() / 1000);
    return this.#run((c) => c.stepTimezoneJson(tzPath, Number(lat), Number(lon), ts));
  }

  /**
   * Serverless point-in-polygon lookup against any static `TXGL` polygon archive ("PMTiles for PIP")
   * in 1–2 HTTP 206 Range requests with zero backend servers.
   */
  async lookupLayer(layerPath, lat, lon, options = {}) {
    const includeGeometry = Boolean(options.includeGeometry ?? options.geometry ?? false);
    const maxMatches = options.maxMatches ?? options.limit ?? 16;
    return this.#run((c) =>
      c.stepLayerLookupJson(String(layerPath), Number(lat), Number(lon), includeGeometry, maxMatches)
    );
  }

  /**
   * Unified parallel serverless spatial enrichment: reverse geocode + IANA timezone + spatial grid IDs
   * + arbitrary custom `TXGL` polygon layers (`layers: ["layers/us_states.txg", "https://.../fema.txg"]`).
   */
  async enrich(lat, lon, options = {}) {
    const spec = {
      reverse: options.reverse ?? true,
      timezone: options.timezone ?? true,
      spatial: options.spatial ?? false,
      tz_path: options.tzPath || options.tz_path || null,
      timestamp:
        options.timestamp !== undefined && options.timestamp !== null
          ? Number(options.timestamp)
          : Math.floor(Date.now() / 1000),
      layers: Array.isArray(options.layers) ? options.layers.map(String) : [],
      include_geometry: Boolean(options.includeGeometry ?? options.include_geometry ?? false),
    };
    const payload = JSON.stringify(spec);
    return this.#run((c) => c.stepEnrichJson(Number(lat), Number(lon), payload));
  }

  /**
   * Register a static HTTP-Range `TXGO` private overlay archive path or absolute URL so its sites
   * fuse automatically into `search()`, `autocomplete()`, `reverse()`, and `nearby()`.
   */
  addOverlay(overlayPath) {
    this.#client.addOverlayPath(String(overlayPath));
  }

  /** Clear all registered static `TXGO` overlay paths. */
  clearOverlays() {
    this.#client.clearOverlayPaths();
  }

  /**
   * Mount an ephemeral in-memory array of private site objects (`{ id?, name, category?, address?, lat, lon, properties? }`)
   * directly into WASM RAM (zero CLI steps, zero network RTTs). Returns the count of mounted sites.
   */
  mountOverlay(name, sites) {
    const json = typeof sites === "string" ? sites : JSON.stringify(sites || []);
    return this.#client.mountOverlayJson(String(name), json);
  }

  /**
   * Mount a GeoJSON `FeatureCollection` object or string directly into WASM RAM (zero CLI, zero RTTs).
   * Mounted features participate immediately in `search()`, `autocomplete()`, `reverse()`, and `nearby()`.
   */
  mountGeoJSON(name, geojson) {
    const str = typeof geojson === "string" ? geojson : JSON.stringify(geojson || {});
    return this.#client.mountGeoJson(String(name), str);
  }

  /** Unmount an in-memory overlay or remove a registered static `TXGO` overlay path by name. */
  unmountOverlay(name) {
    return this.#client.unmountOverlay(String(name));
  }

  /**
   * Serverless nearby & relational spatial search across planet shards and mounted private overlays.
   *
   * Accepts either:
   * - A natural-language relational string: `geo.nearby("stations within 2km of 10 Downing Street, London")`
   * - Or an explicit options object: `geo.nearby({ lat: 37.72, lon: -122.44, radius_m: 2000, category: "warehouse" })`
   */
  async nearby(queryOrOpts, options = {}) {
    const raw =
      typeof queryOrOpts === "string"
        ? { ...options, query: queryOrOpts }
        : { ...(queryOrOpts || {}), ...options };
    const [fla, flo] = Array.isArray(raw.focus) ? raw.focus : [raw.focus_lat, raw.focus_lon];
    const req = {
      query: raw.query ?? null,
      category: raw.category ?? null,
      lat: raw.lat !== undefined && raw.lat !== null ? Number(raw.lat) : null,
      lon: raw.lon !== undefined && raw.lon !== null ? Number(raw.lon) : null,
      radius_m: Number(raw.radius_m ?? raw.radiusM ?? raw.radius ?? 2000),
      limit: Number(raw.limit ?? 10),
      include_planet: raw.include_planet ?? raw.includePlanet ?? true,
      include_overlays: raw.include_overlays ?? raw.includeOverlays ?? true,
      focus_lat: Number.isFinite(fla) ? Number(fla) : null,
      focus_lon: Number.isFinite(flo) ? Number(flo) : null,
    };
    const payload = JSON.stringify(req);
    return this.#run((c) => c.stepNearbyJson(payload));
  }

  /**
   * Encode `(lat, lon)` into S2, H3, Geohash, Plus Code, Slippy tiles, Quadkey, DMS, WKT, and `geo:` URI (0 network).
   */
  encodeSpatial(lat, lon) {
    return JSON.parse(encodeSpatialJson(Number(lat), Number(lon)));
  }

  /**
   * Parse any supported direct spatial/GIS input (`s2:`, `h3:`, `z/x/y`, `qk:`, `gh:`, Plus Code, DMS, WKT, `geo:`, map URL) with 0 network.
   */
  parseDirect(query) {
    return JSON.parse(parseDirectLocationJson(String(query || "")));
  }

  static async encodeSpatial(lat, lon, options = {}) {
    await ensureWasmInitialized(options.wasm);
    return JSON.parse(encodeSpatialJson(Number(lat), Number(lon)));
  }

  static async parseDirect(query, options = {}) {
    await ensureWasmInitialized(options.wasm);
    return JSON.parse(parseDirectLocationJson(String(query || "")));
  }

  /**
   * Client-side serverless batch geocoding (zero rows uploaded to any server; shares warm TXG block cache
   * across all rows and deduplicates identical queries).
   */
  async batch(queries, options = {}) {
    const list = Array.isArray(queries) ? queries : [];
    const limit = options.limit ?? 1;
    const focus = options.focus;
    const includeSpatial = options.includeSpatial ?? false;
    const includeTimezone = options.includeTimezone ?? false;
    const tzPath = options.tzPath || "tz.txg";
    const onProgress = typeof options.onProgress === "function" ? options.onProgress : null;
    const signal = options.signal || null;

    const t0 = nowMs();
    const before = this.cacheStats();
    const memo = new Map();
    const results = new Array(list.length);
    let matched = 0;

    for (let i = 0; i < list.length; i++) {
      if (signal?.aborted) {
        break;
      }
      const raw = typeof list[i] === "string" ? list[i] : String(list[i]?.query ?? "");
      const key = raw.trim().toLowerCase();
      let hit = null;
      let resp = null;
      if (key.length > 0) {
        if (memo.has(key)) {
          hit = memo.get(key);
        } else {
          resp = await this.search(raw, { limit, focus });
          hit = resp.results?.[0] || null;
          if (hit) {
            if (includeSpatial) {
              hit = { ...hit, spatial: this.encodeSpatial(hit.lat, hit.lon) };
            }
            if (includeTimezone) {
              try {
                const tz = await this.timezone(hit.lat, hit.lon, { tzPath });
                hit = { ...hit, timezone: tz };
              } catch {
                // Optional enrichment when tz.txg is unavailable
              }
            }
          }
          memo.set(key, hit);
        }
      }
      if (hit) matched += 1;
      const rowResult = { index: i, query: raw, hit };
      results[i] = rowResult;
      if (onProgress) {
        onProgress({
          index: i,
          completed: i + 1,
          total: list.length,
          matched,
          query: raw,
          hit,
          elapsed_ms: Math.round((nowMs() - t0) * 100) / 100,
        });
      }
    }

    const after = this.cacheStats();
    return {
      total: list.length,
      completed: results.filter(Boolean).length,
      matched,
      elapsed_ms: Math.round((nowMs() - t0) * 100) / 100,
      range_stats: {
        range_requests: after.total_range_requests - before.total_range_requests,
        bytes_fetched: after.total_bytes_fetched - before.total_bytes_fetched,
        cache_hits: after.total_cache_hits - before.total_cache_hits,
      },
      results: results.filter(Boolean),
    };
  }

  /**
   * Pre-warm `router.txg` root — and optionally the enclosing regional shard root + macro admin
   * polygons when `(lat, lon)` are supplied (e.g. on map mount or page load) so the first user
   * search runs in fewer RTTs.
   */
  async prefetch(lat, lon) {
    const la = lat !== undefined && lat !== null ? Number(lat) : NaN;
    const lo = lon !== undefined && lon !== null ? Number(lon) : NaN;
    return this.#run((c) => c.stepPrefetchJson(la, lo));
  }

  /**
   * Non-blocking background pre-warmer for sample queries, reverse points, or `tz.txg`.
   * Uses a short-lived sibling `TxgClient` sharing the same transport cache (in-flight coalescing +
   * LRU memory cache + browser `caches.open`), yielding automatically whenever interactive queries run.
   */
  async warm(items, options = {}) {
    const list = Array.isArray(items) ? items : [];
    const signal = options.signal || null;
    const delayMs = options.delayMs ?? 35;
    const respectSaveData = options.respectSaveData ?? true;
    const t0 = nowMs();

    if (list.length === 0 || signal?.aborted || (respectSaveData && isSaveDataConnection())) {
      return { warmed: 0, skipped: list.length, elapsed_ms: 0 };
    }

    const warmClient =
      this.#initInfo.kind === "single"
        ? TxgClient.singleShard(this.#initInfo.path)
        : TxgClient.routed(this.#initInfo.path);

    let warmed = 0;
    let skipped = 0;
    try {
      for (let i = 0; i < list.length; i++) {
        if (signal?.aborted) {
          skipped += list.length - i;
          break;
        }
        const norm = normalizeWarmItem(list[i]);
        if (!norm) {
          skipped += 1;
          continue;
        }
        const key = warmItemKey(norm);
        if (this.#warmedKeys.has(key) || this.#warmingKeys.has(key)) {
          skipped += 1;
          continue;
        }

        await this.#waitUntilIdle(signal);
        if (signal?.aborted) {
          skipped += list.length - i;
          break;
        }
        if (this.#warmedKeys.has(key) || this.#warmingKeys.has(key)) {
          skipped += 1;
          continue;
        }
        this.#warmingKeys.add(key);

        const stepFn = () => {
          if (norm.type === "search") {
            const [fla, flo] = norm.focus ?? [NaN, NaN];
            return warmClient.stepSearchJson(norm.query, norm.limit, fla, flo);
          }
          if (norm.type === "verify") {
            const [fla, flo] = norm.focus ?? [NaN, NaN];
            return warmClient.stepVerifyJson(norm.query, fla, flo);
          }
          if (norm.type === "autocomplete") {
            const [fla, flo] = norm.focus ?? [NaN, NaN];
            return warmClient.stepAutocompleteJson(norm.query, norm.limit, fla, flo);
          }
          if (norm.type === "reverse") {
            return warmClient.stepReverseJson(norm.lat, norm.lon, norm.limit);
          }
          if (norm.type === "timezone") {
            const ts =
              norm.timestamp !== undefined && norm.timestamp !== null
                ? Number(norm.timestamp)
                : Math.floor(Date.now() / 1000);
            return warmClient.stepTimezoneJson(norm.tzPath, norm.lat, norm.lon, ts);
          }
          if (norm.type === "layer") {
            return warmClient.stepLayerLookupJson(
              norm.layerPath,
              norm.lat,
              norm.lon,
              norm.includeGeometry,
              norm.maxMatches
            );
          }
          if (norm.type === "enrich") {
            const payload = JSON.stringify({
              reverse: norm.reverse,
              timezone: norm.timezone,
              spatial: norm.spatial,
              tz_path: norm.tzPath,
              timestamp:
                norm.timestamp !== undefined && norm.timestamp !== null
                  ? Number(norm.timestamp)
                  : Math.floor(Date.now() / 1000),
              layers: norm.layers,
              include_geometry: norm.includeGeometry,
            });
            return warmClient.stepEnrichJson(norm.lat, norm.lon, payload);
          }
          if (norm.type === "nearby") {
            const payload = JSON.stringify({
              query: norm.query,
              category: norm.category,
              lat: norm.lat,
              lon: norm.lon,
              radius_m: norm.radius_m,
              limit: norm.limit,
              include_planet: norm.include_planet,
              include_overlays: norm.include_overlays,
              focus_lat: norm.focus_lat,
              focus_lon: norm.focus_lon,
            });
            return warmClient.stepNearbyJson(payload);
          }
          return warmClient.stepPrefetchJson(norm.lat, norm.lon);
        };

        try {
          warmClient.beginQuery();
          let ok = false;
          for (let round = 0; round < 16; round++) {
            if (signal?.aborted) break;
            await this.#waitUntilIdle(signal);
            if (signal?.aborted) break;
            const step = JSON.parse(stepFn());
            if (step.error) break;
            if (step.done) {
              ok = true;
              break;
            }
            const fetched = await Promise.all(
              step.ranges.map(async (r) => [r, await this.#transport(r)])
            );
            for (const [r, buf] of fetched) {
              warmClient.provideRange(r.path, r.offset, r.len, r.clamp_eof, buf);
            }
            warmClient.finishRound();
          }
          if (ok) {
            this.#warmedKeys.add(key);
            warmed += 1;
          } else {
            skipped += 1;
          }
        } catch {
          skipped += 1;
        } finally {
          this.#warmingKeys.delete(key);
        }

        if (delayMs > 0 && i + 1 < list.length && !signal?.aborted) {
          await new Promise((r) => setTimeout(r, delayMs));
        }
      }
    } finally {
      warmClient.free();
    }

    return {
      warmed,
      skipped,
      elapsed_ms: Math.round((nowMs() - t0) * 100) / 100,
    };
  }

  cacheStats() {
    return JSON.parse(this.#client.cacheStatsJson());
  }

  free() {
    this.#client.free();
  }
}

export class TexspaceOffline {
  #engine;

  constructor(engine) {
    this.#engine = engine;
  }

  static async fromZstdUrl(url, options = {}) {
    await ensureWasmInitialized(options.wasm);
    const fetchImpl = options.fetch || globalThis.fetch;
    const resp = await fetchImpl(url);
    if (!resp.ok) {
      throw new Error(`Failed to fetch TXW pack (${resp.status}): ${url}`);
    }
    const bytes = new Uint8Array(await resp.arrayBuffer());
    return new TexspaceOffline(TexspaceWasm.fromZstdBytes(bytes));
  }

  static async fromZstdBytes(bytes, options = {}) {
    await ensureWasmInitialized(options.wasm);
    return new TexspaceOffline(TexspaceWasm.fromZstdBytes(bytes));
  }

  stats() {
    return JSON.parse(this.#engine.statsJson());
  }

  search(query, limit = 5) {
    return JSON.parse(this.#engine.searchJson(String(query || ""), limit));
  }

  autocomplete(prefix, limit = 5) {
    return JSON.parse(this.#engine.autocompleteJson(String(prefix || ""), limit));
  }

  reverse(lat, lon, limit = 5) {
    return JSON.parse(this.#engine.reverseJson(Number(lat), Number(lon), limit));
  }

  verify(query) {
    return JSON.parse(this.#engine.verifyJson(String(query || "")));
  }

  free() {
    this.#engine.free();
  }
}
