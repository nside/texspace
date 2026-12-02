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
} from "./wasm/texspace_wasm.js";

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

/**
 * Create an HTTP `206 Partial Content` byte-range transport rooted at `baseUrl`.
 */
export function httpRangeTransport(baseUrl, options = {}) {
  const cleanBase = String(baseUrl || "").replace(/\/+$/, "");
  const isSingleFile = cleanBase.endsWith(".txg");
  const fetchImpl = options.fetch || globalThis.fetch;
  if (typeof fetchImpl !== "function") {
    throw new Error("No `fetch` implementation available; pass `options.fetch` or `options.transport`.");
  }
  const extraHeaders = options.headers || {};

  return async (req) => {
    const url = isSingleFile ? cleanBase : `${cleanBase}/${req.path}`;
    const end = req.offset + req.len - 1;
    const init = {
      headers: {
        ...extraHeaders,
        Range: `bytes=${req.offset}-${end}`,
      },
    };
    if (options.cf) {
      init.cf = options.cf;
    }
    for (let attempt = 0; attempt < 2; attempt++) {
      try {
        const resp = await fetchImpl(url, init);
        if (resp.status !== 206 && resp.status !== 200) {
          throw new Error(`TXG Range request failed: HTTP ${resp.status} for ${url} (bytes=${req.offset}-${end})`);
        }
        return new Uint8Array(await resp.arrayBuffer());
      } catch (err) {
        if (attempt === 1) throw err;
      }
    }
  };
}

/**
 * Wrap any `RangeTransport` with persistent browser / Edge Cache API storage (`caches.open`).
 * Because immutable `.txg` byte ranges never change for a given release URL, returning visitors
 * get 0-RTT router boot and instant sub-100ms repeat queries across page reloads.
 * Silently falls back to `inner` in Node.js or restricted private browsing contexts.
 */
export function cachedRangeTransport(baseUrl, inner, cacheName = "texspace-txg-v2") {
  const cleanBase = String(baseUrl || "").replace(/\/+$/, "");
  const isSingleFile = cleanBase.endsWith(".txg");
  let cachePromise = null;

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
    const cache = await getCache();
    const url = isSingleFile ? cleanBase : `${cleanBase}/${req.path}`;
    const end = req.offset + req.len - 1;
    const cacheKey = `${url}${url.includes("?") ? "&" : "?"}txg_range=${req.offset}-${end}`;

    if (cache) {
      try {
        const hit = await cache.match(cacheKey);
        if (hit) {
          return new Uint8Array(await hit.arrayBuffer());
        }
      } catch {
        // Ignore Cache API read errors (e.g. private mode / quota).
      }
    }

    const bytes = await inner(req);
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
  };
}

function buildTransport(baseUrl, options) {
  if (options.transport) {
    return options.transport;
  }
  const raw = httpRangeTransport(baseUrl, options);
  const cacheOpt = options.cache ?? "auto";
  if (cacheOpt === false) {
    return raw;
  }
  const name = typeof cacheOpt === "string" && cacheOpt !== "auto" ? cacheOpt : "texspace-txg-v2";
  return cachedRangeTransport(baseUrl, raw, name);
}

/**
 * Create a zero-egress Cloudflare Workers R2 bucket transport (`env.TXG_BUCKET`).
 */
export function r2BucketTransport(bucket, prefix = "txg/v2") {
  const cleanPrefix = String(prefix || "").replace(/^\/+|\/+$/g, "");
  return async (req) => {
    const key = cleanPrefix ? `${cleanPrefix}/${req.path}` : req.path;
    const obj = await bucket.get(key, {
      range: { offset: req.offset, length: req.len },
    });
    if (!obj) {
      throw new Error(`Missing TXG object in R2 bucket: ${key}`);
    }
    return new Uint8Array(await obj.arrayBuffer());
  };
}

function nowMs() {
  return typeof performance !== "undefined" && typeof performance.now === "function"
    ? performance.now()
    : Date.now();
}

export class Texspace {
  #client;
  #transport;
  #queue;

  constructor(client, transport) {
    this.#client = client;
    this.#transport = transport;
    // Serialize calls against the single WASM `TxgClient` instance (shares in-memory block cache safely).
    this.#queue = Promise.resolve();
  }

  /**
   * Open a routed multi-shard archive (e.g. `"https://shards.texspace.dev/txg/v2"`).
   */
  static async open(baseUrl, options = {}) {
    await ensureWasmInitialized(options.wasm);
    const transport = buildTransport(baseUrl, options);
    const routerPath = options.routerPath || "router.txg";
    const client = TxgClient.routed(routerPath);
    return new Texspace(client, transport);
  }

  /**
   * Open a standalone single `.txg` shard (e.g. `"https://shards.texspace.dev/txg/v2/shards/us_ca.txg"`).
   */
  static async openShard(shardUrl, options = {}) {
    await ensureWasmInitialized(options.wasm);
    const transport = buildTransport(shardUrl, options);
    const fileName = String(shardUrl).split("/").pop() || "shard.txg";
    const client = TxgClient.singleShard(fileName);
    return new Texspace(client, transport);
  }

  async #run(stepFn) {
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
    return next;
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
