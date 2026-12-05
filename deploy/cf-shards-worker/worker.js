/**
 * Cloudflare Worker: Per-Byte-Range Edge Cache in front of Cloudflare R2 for `.txg` archives.
 *
 * Why this exists:
 * Cloudflare's default R2 Public Custom Domain caches whole files, NOT byte ranges:
 *   1. For shards < 512 MB, a cold Range request triggers a full-object sequential download
 *      from byte 0..EOF (~30-70 MB/s), blocking end-of-file Range requests for 1.2s-15.6s.
 *   2. For shards > 512 MB (e.g. `br_se.txg` 807 MB, `br_other.txg` 547 MB), Cloudflare
 *      bypasses cache and returns `HTTP 200` with the entire file instead of `206`.
 *
 * This Worker fixes both by calling `env.SHARDS_BUCKET.get(key, { range })` directly on R2
 * (reading ONLY the requested 16-64 KB slice) and caching each slice individually in
 * `caches.default` (stored as HTTP 200 because Cloudflare Cache API rejects 206, then
 * re-emitted as standard RFC 9110 `206 Partial Content` with `Content-Range`).
 */

const MAX_CACHEABLE_SLICE_BYTES = 8 * 1024 * 1024; // 8 MiB per cached range slice
const IMMUTABLE_CACHE_CONTROL = "public, max-age=31536000, immutable";
const MANIFEST_CACHE_CONTROL = "public, max-age=300";

const CORS_HEADERS = {
  "Access-Control-Allow-Origin": "*",
  "Access-Control-Allow-Methods": "GET, HEAD, OPTIONS",
  "Access-Control-Allow-Headers": "Range, If-None-Match, If-Modified-Since",
  "Access-Control-Expose-Headers":
    "Content-Length, Content-Range, Accept-Ranges, ETag, Last-Modified, X-Txg-Cache",
  "Access-Control-Max-Age": "86400",
};

function withCors(headers) {
  const h = new Headers(headers);
  for (const [k, v] of Object.entries(CORS_HEADERS)) {
    h.set(k, v);
  }
  return h;
}

/**
 * Parse a single RFC 9110 byte range (`bytes=start-end`, `bytes=start-`, `bytes=-suffix`)
 * or CORS-simple query range (`start-end`).
 * Returns `{ kind: 'range', start, end }` (end may be null for open-ended),
 * `{ kind: 'suffix', suffix }`, or `null` if invalid.
 */
export function parseByteRange(spec) {
  if (!spec || typeof spec !== "string") return null;
  const trimmed = spec.trim();
  const body = trimmed.toLowerCase().startsWith("bytes=")
    ? trimmed.slice(6).trim()
    : trimmed;
  // Multi-range requests are not used by TXG; reject cleanly.
  if (!body || body.includes(",")) return null;

  const dash = body.indexOf("-");
  if (dash === -1) return null;
  const left = body.slice(0, dash).trim();
  const right = body.slice(dash + 1).trim();

  if (left === "" && right !== "") {
    if (!/^\d+$/.test(right)) return null;
    const suffix = Number(right);
    if (!Number.isSafeInteger(suffix) || suffix <= 0) return null;
    return { kind: "suffix", suffix };
  }
  if (!/^\d+$/.test(left)) return null;
  const start = Number(left);
  if (!Number.isSafeInteger(start) || start < 0) return null;

  if (right === "") {
    return { kind: "range", start, end: null };
  }
  if (!/^\d+$/.test(right)) return null;
  const end = Number(right);
  if (!Number.isSafeInteger(end) || end < start) return null;
  return { kind: "range", start, end };
}

function contentTypeForKey(key, r2Meta) {
  if (r2Meta?.contentType) return r2Meta.contentType;
  if (key.endsWith(".json")) return "application/json; charset=utf-8";
  if (key.endsWith(".txg")) return "application/octet-stream";
  return "application/octet-stream";
}

function cacheControlForKey(key) {
  if (key.endsWith(".json")) return MANIFEST_CACHE_CONTROL;
  return IMMUTABLE_CACHE_CONTROL;
}

function getEdgeCache() {
  if (typeof caches !== "undefined" && caches && caches.default) {
    return caches.default;
  }
  return null;
}

export async function handleRequest(request, env, ctx, edgeCacheOverride) {
  const method = request.method.toUpperCase();
  if (method === "OPTIONS") {
    return new Response(null, { status: 204, headers: withCors() });
  }
  if (method !== "GET" && method !== "HEAD") {
    return new Response("Method Not Allowed", {
      status: 405,
      headers: withCors({ Allow: "GET, HEAD, OPTIONS" }),
    });
  }

  const url = new URL(request.url);
  let key;
  try {
    key = decodeURIComponent(url.pathname.replace(/^\/+/, ""));
  } catch {
    return new Response("Bad Request", { status: 400, headers: withCors() });
  }
  if (!key || key.includes("..")) {
    return new Response("Bad Request", { status: 400, headers: withCors() });
  }

  const bucket = env?.SHARDS_BUCKET;
  if (!bucket) {
    return new Response("Missing R2 binding SHARDS_BUCKET", {
      status: 500,
      headers: withCors(),
    });
  }

  if (method === "HEAD") {
    const head = await bucket.head(key);
    if (!head) {
      return new Response("Not Found", { status: 404, headers: withCors() });
    }
    const headers = withCors({
      "Content-Type": contentTypeForKey(key, head.httpMetadata),
      "Content-Length": String(head.size),
      "Accept-Ranges": "bytes",
      "Cache-Control": cacheControlForKey(key),
    });
    if (head.httpEtag) headers.set("ETag", head.httpEtag);
    if (head.uploaded) headers.set("Last-Modified", head.uploaded.toUTCString());
    return new Response(null, { status: 200, headers });
  }

  const rangeHeader = request.headers.get("Range");
  const queryRange = !rangeHeader ? url.searchParams.get("r") : null;
  const rawRange = rangeHeader || queryRange;
  const cache = edgeCacheOverride !== undefined ? edgeCacheOverride : getEdgeCache();

  // Case 1: Byte-range GET (`Range: bytes=start-end` -> 206, or CORS-simple `?r=start-end` -> 200)
  if (rawRange) {
    const parsed = parseByteRange(rawRange);
    if (!parsed) {
      return new Response("Invalid Range", { status: 416, headers: withCors() });
    }

    const emitStatus = rangeHeader ? 206 : 200;
    const isBoundedRange = parsed.kind === "range" && parsed.end !== null;
    const cacheKey =
      cache && isBoundedRange
        ? new Request(`${url.origin}${url.pathname}?__txg_r=${parsed.start}-${parsed.end}`, {
            method: "GET",
          })
        : null;

    // 1a. Check Cloudflare Edge POP cache for this exact byte slice (~15-25 ms HIT!)
    if (cacheKey) {
      const hit = await cache.match(cacheKey);
      if (hit) {
        const outHeaders = withCors(hit.headers);
        const cr = hit.headers.get("X-Txg-Content-Range");
        if (cr) {
          outHeaders.set("Content-Range", cr);
          outHeaders.delete("X-Txg-Content-Range");
        }
        outHeaders.set("Accept-Ranges", "bytes");
        outHeaders.set("X-Txg-Cache", "HIT");
        return new Response(hit.body, { status: emitStatus, headers: outHeaders });
      }
    }

    // 1b. Read ONLY the requested byte slice directly from R2 (zero whole-file download!)
    let r2Range;
    if (parsed.kind === "suffix") {
      r2Range = { suffix: parsed.suffix };
    } else if (parsed.end === null) {
      r2Range = { offset: parsed.start };
    } else {
      r2Range = { offset: parsed.start, length: parsed.end - parsed.start + 1 };
    }

    let obj;
    try {
      obj = await bucket.get(key, { range: r2Range });
    } catch {
      // R2 throws on unsatisfiable range; fetch head to return RFC 9110 `416` with total size.
      const head = await bucket.head(key);
      if (!head) {
        return new Response("Not Found", { status: 404, headers: withCors() });
      }
      return new Response("Range Not Satisfiable", {
        status: 416,
        headers: withCors({ "Content-Range": `bytes */${head.size}` }),
      });
    }

    if (!obj) {
      return new Response("Not Found", { status: 404, headers: withCors() });
    }

    const totalSize = obj.size;
    let actualStart;
    let actualLength;
    if (parsed.kind === "suffix") {
      actualLength = Math.min(parsed.suffix, totalSize);
      actualStart = totalSize - actualLength;
    } else {
      if (parsed.start >= totalSize) {
        return new Response("Range Not Satisfiable", {
          status: 416,
          headers: withCors({ "Content-Range": `bytes */${totalSize}` }),
        });
      }
      actualStart = parsed.start;
      const requestedEnd = parsed.end === null ? totalSize - 1 : parsed.end;
      const actualEnd = Math.min(requestedEnd, totalSize - 1);
      actualLength = actualEnd - actualStart + 1;
    }
    const actualEnd = actualStart + actualLength - 1;
    const contentRange = `bytes ${actualStart}-${actualEnd}/${totalSize}`;
    const cc = cacheControlForKey(key);
    const ct = contentTypeForKey(key, obj.httpMetadata);

    const baseHeaders = {
      "Content-Type": ct,
      "Content-Length": String(actualLength),
      "Accept-Ranges": "bytes",
      "Cache-Control": cc,
    };
    if (obj.httpEtag) baseHeaders["ETag"] = obj.httpEtag;
    if (obj.uploaded) baseHeaders["Last-Modified"] = obj.uploaded.toUTCString();

    // Cache bounded slices <= 8 MiB in Cloudflare POP cache as HTTP 200 (Cache API requires 200).
    if (cacheKey && actualLength > 0 && actualLength <= MAX_CACHEABLE_SLICE_BYTES) {
      const buf = await obj.arrayBuffer();
      const cacheHeaders = new Headers(baseHeaders);
      cacheHeaders.set("Content-Length", String(buf.byteLength));
      cacheHeaders.set("X-Txg-Content-Range", contentRange);
      const cacheResp = new Response(buf, { status: 200, headers: cacheHeaders });
      const putPromise = cache.put(cacheKey, cacheResp).catch(() => {});
      if (ctx && typeof ctx.waitUntil === "function") {
        ctx.waitUntil(putPromise);
      } else {
        await putPromise;
      }

      const outHeaders = withCors(baseHeaders);
      outHeaders.set("Content-Length", String(buf.byteLength));
      outHeaders.set("Content-Range", contentRange);
      outHeaders.set("X-Txg-Cache", "MISS");
      return new Response(buf, { status: emitStatus, headers: outHeaders });
    }

    // Stream large/open-ended ranges directly without buffering in Worker memory.
    const outHeaders = withCors(baseHeaders);
    outHeaders.set("Content-Range", contentRange);
    outHeaders.set("X-Txg-Cache", "BYPASS");
    return new Response(obj.body, { status: emitStatus, headers: outHeaders });
  }

  // Case 2: Non-range GET (e.g. `manifest.json` or small files)
  const fullCacheKey = cache ? new Request(`${url.origin}${url.pathname}`, { method: "GET" }) : null;
  if (fullCacheKey) {
    const hit = await cache.match(fullCacheKey);
    if (hit) {
      const outHeaders = withCors(hit.headers);
      outHeaders.set("X-Txg-Cache", "HIT");
      return new Response(hit.body, { status: 200, headers: outHeaders });
    }
  }

  const obj = await bucket.get(key);
  if (!obj) {
    return new Response("Not Found", { status: 404, headers: withCors() });
  }
  const headers = withCors({
    "Content-Type": contentTypeForKey(key, obj.httpMetadata),
    "Content-Length": String(obj.size),
    "Accept-Ranges": "bytes",
    "Cache-Control": cacheControlForKey(key),
    "X-Txg-Cache": "MISS",
  });
  if (obj.httpEtag) headers.set("ETag", obj.httpEtag);
  if (obj.uploaded) headers.set("Last-Modified", obj.uploaded.toUTCString());

  if (fullCacheKey && obj.size <= MAX_CACHEABLE_SLICE_BYTES) {
    const buf = await obj.arrayBuffer();
    const cacheHeaders = new Headers(headers);
    cacheHeaders.delete("X-Txg-Cache");
    const putPromise = cache.put(fullCacheKey, new Response(buf, { status: 200, headers: cacheHeaders })).catch(() => {});
    if (ctx && typeof ctx.waitUntil === "function") {
      ctx.waitUntil(putPromise);
    } else {
      await putPromise;
    }
    return new Response(buf, { status: 200, headers });
  }

  return new Response(obj.body, { status: 200, headers });
}

export default {
  async fetch(request, env, ctx) {
    return handleRequest(request, env, ctx);
  },
};
