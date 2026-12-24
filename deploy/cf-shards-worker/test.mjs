import assert from "node:assert/strict";
import { handleRequest, parseByteRange } from "./worker.js";

const release = "a".repeat(64);
const releasePrefix = `txg/v4/releases/${release}`;

function assertRangeCors(response) {
  assert.equal(response.headers.get("Access-Control-Allow-Origin"), "*");
  const exposed = response.headers.get("Access-Control-Expose-Headers").toLowerCase().split(/,\s*/);
  for (const name of ["content-range", "content-length", "accept-ranges"]) {
    assert.ok(exposed.includes(name), `Missing CORS exposure for ${name}`);
  }
}

// Mock Cloudflare Cache API (enforces Cloudflare's real rule: status must be 200, NOT 206!)
function makeMockCache() {
  const store = new Map();
  return {
    size: () => store.size,
    async match(req) {
      const key = typeof req === "string" ? req : req.url;
      const entry = store.get(key);
      if (!entry) return undefined;
      return new Response(entry.buf.slice(), { status: entry.status, headers: new Headers(entry.headers) });
    },
    async put(req, resp) {
      if (resp.status !== 200) {
        throw new TypeError(`Cloudflare Cache API rejects status ${resp.status}`);
      }
      const key = typeof req === "string" ? req : req.url;
      const buf = new Uint8Array(await resp.arrayBuffer());
      store.set(key, { status: resp.status, headers: Array.from(resp.headers.entries()), buf });
    },
  };
}

// Mock R2 bucket with both small objects and a virtual 846,275,876-byte `br_se.txg`!
function makeMockBucket() {
  const manifestBytes = new TextEncoder().encode(JSON.stringify({ prefix: releasePrefix, release, shards: 128 }));
  const objects = {
    "txg/v4/manifest.json": { size: manifestBytes.byteLength, contentType: "application/json", data: manifestBytes },
    "txg/v4/shards/br_se.txg": { size: 846_275_876, contentType: "application/octet-stream", virtual: true },
    [`${releasePrefix}/shards/br_se.txg`]: { size: 4096, contentType: "application/octet-stream", virtual: true },
  };
  const calls = [];
  return {
    calls,
    async head(key) {
      calls.push({ op: "head", key });
      const o = objects[key];
      if (!o) return null;
      return {
        size: o.size,
        httpEtag: `"etag-${key}"`,
        uploaded: new Date("2026-12-05T18:20:00Z"),
        httpMetadata: { contentType: o.contentType },
      };
    },
    async get(key, opts = {}) {
      calls.push({ op: "get", key, range: opts.range || null });
      const o = objects[key];
      if (!o) return null;
      let start = 0;
      let len = o.size;
      if (opts.range) {
        if (typeof opts.range.suffix === "number") {
          len = Math.min(opts.range.suffix, o.size);
          start = o.size - len;
        } else {
          start = opts.range.offset ?? 0;
          if (start >= o.size) throw new Error("Range Not Satisfiable");
          const reqLen = opts.range.length ?? o.size - start;
          len = Math.min(reqLen, o.size - start);
        }
      }
      const slice = new Uint8Array(len);
      if (o.virtual) {
        for (let i = 0; i < len; i++) slice[i] = (start + i) & 0xff;
      } else {
        slice.set(o.data.subarray(start, start + len));
      }
      return {
        size: o.size,
        httpEtag: `"etag-${key}"`,
        uploaded: new Date("2026-12-05T18:20:00Z"),
        httpMetadata: { contentType: o.contentType },
        body: slice,
        async arrayBuffer() {
          return slice.buffer.slice(slice.byteOffset, slice.byteOffset + slice.byteLength);
        },
      };
    },
  };
}

// 1. Unit tests for parseByteRange
assert.deepEqual(parseByteRange("bytes=0-65535"), { kind: "range", start: 0, end: 65535 });
assert.deepEqual(parseByteRange("bytes=800000000-800016383"), { kind: "range", start: 800000000, end: 800016383 });
assert.deepEqual(parseByteRange("bytes=100-"), { kind: "range", start: 100, end: null });
assert.deepEqual(parseByteRange("bytes=-512"), { kind: "suffix", suffix: 512 });
assert.deepEqual(parseByteRange("0-65535"), { kind: "range", start: 0, end: 65535 });
assert.equal(parseByteRange("bytes=10-5"), null);
assert.equal(parseByteRange("bytes=0-10, 20-30"), null);

const bucket = makeMockBucket();
const cache = makeMockCache();
const env = { SHARDS_BUCKET: bucket };
const pending = [];
const ctx = { waitUntil: (p) => pending.push(p) };

// 2. OPTIONS CORS preflight (zero R2 calls)
{
  const r = await handleRequest(
    new Request("https://shards.texspace.dev/txg/v4/shards/br_se.txg", { method: "OPTIONS" }),
    env,
    ctx,
    cache
  );
  assert.equal(r.status, 204);
  assert.equal(r.headers.get("Access-Control-Allow-Origin"), "*");
  assert.match(r.headers.get("Access-Control-Allow-Headers"), /Range/);
  assert.equal(bucket.calls.length, 0);
}

// 3. Cold Range request at byte 800,000,000 of an 846 MB shard (br_se.txg!)
{
  const r = await handleRequest(
    new Request("https://shards.texspace.dev/txg/v4/shards/br_se.txg", {
      headers: { Range: "bytes=800000000-800016383" },
    }),
    env,
    ctx,
    cache
  );
  await Promise.all(pending.splice(0));
  assert.equal(r.status, 206);
  assert.equal(r.headers.get("X-Txg-Cache"), "MISS");
  assert.equal(r.headers.get("Content-Range"), "bytes 800000000-800016383/846275876");
  assert.equal(r.headers.get("Access-Control-Allow-Origin"), "*");
  const bytes = new Uint8Array(await r.arrayBuffer());
  assert.equal(bytes.byteLength, 16384);
  assert.equal(bytes[0], 800000000 & 0xff);
  assert.equal(bytes[16383], 800016383 & 0xff);
  assert.equal(bucket.calls.length, 1);
  assert.deepEqual(bucket.calls[0].range, { offset: 800000000, length: 16384 });
}

// 4. Warm repeat Range request -> Edge Cache HIT with ZERO R2 calls!
{
  const beforeCalls = bucket.calls.length;
  const r = await handleRequest(
    new Request("https://shards.texspace.dev/txg/v4/shards/br_se.txg", {
      headers: { Range: "bytes=800000000-800016383" },
    }),
    env,
    ctx,
    cache
  );
  assert.equal(r.status, 206);
  assert.equal(r.headers.get("X-Txg-Cache"), "HIT");
  assert.equal(r.headers.get("Content-Range"), "bytes 800000000-800016383/846275876");
  const bytes = new Uint8Array(await r.arrayBuffer());
  assert.equal(bytes.byteLength, 16384);
  assert.equal(bucket.calls.length, beforeCalls);
}

// 5. CORS-simple `?r=800000000-800016383` shares the EXACT same edge cache entry & emits 200!
{
  const beforeCalls = bucket.calls.length;
  const r = await handleRequest(
    new Request("https://shards.texspace.dev/txg/v4/shards/br_se.txg?r=800000000-800016383"),
    env,
    ctx,
    cache
  );
  assert.equal(r.status, 200);
  assert.equal(r.headers.get("X-Txg-Cache"), "HIT");
  const bytes = new Uint8Array(await r.arrayBuffer());
  assert.equal(bytes.byteLength, 16384);
  assert.equal(bucket.calls.length, beforeCalls);
}

// 6. EOF-clamped Range request (`clamp_eof` behavior)
{
  const r = await handleRequest(
    new Request("https://shards.texspace.dev/txg/v4/shards/br_se.txg", {
      headers: { Range: "bytes=846270000-846300000" },
    }),
    env,
    ctx,
    cache
  );
  await Promise.all(pending.splice(0));
  assert.equal(r.status, 206);
  assert.equal(r.headers.get("Content-Range"), "bytes 846270000-846275875/846275876");
  const bytes = new Uint8Array(await r.arrayBuffer());
  assert.equal(bytes.byteLength, 5876);
}

// 7. Out-of-bounds Range -> 416
{
  const r = await handleRequest(
    new Request("https://shards.texspace.dev/txg/v4/shards/br_se.txg", {
      headers: { Range: "bytes=900000000-900000100" },
    }),
    env,
    ctx,
    cache
  );
  assert.equal(r.status, 416);
  assert.equal(r.headers.get("Content-Range"), "bytes */846275876");
}

// 8. HEAD request + manifest.json non-range GET + 404
{
  const h = await handleRequest(
    new Request("https://shards.texspace.dev/txg/v4/shards/br_se.txg", { method: "HEAD" }),
    env,
    ctx,
    cache
  );
  assert.equal(h.status, 200);
  assert.equal(h.headers.get("Content-Length"), "846275876");
  assert.equal(h.headers.get("Accept-Ranges"), "bytes");

  const m1 = await handleRequest(
    new Request("https://shards.texspace.dev/txg/v4/manifest.json"),
    env,
    ctx,
    cache
  );
  await Promise.all(pending.splice(0));
  assert.equal(m1.status, 200);
  assert.equal(m1.headers.get("X-Txg-Cache"), "MISS");
  assert.equal(m1.headers.get("Cache-Control"), "public, max-age=300");
  assert.equal(m1.headers.get("Access-Control-Allow-Origin"), "*");
  assert.equal((await m1.json()).shards, 128);

  const m2 = await handleRequest(
    new Request("https://shards.texspace.dev/txg/v4/manifest.json"),
    env,
    ctx,
    cache
  );
  assert.equal(m2.status, 200);
  assert.equal(m2.headers.get("X-Txg-Cache"), "HIT");
  assert.equal(m2.headers.get("Cache-Control"), "public, max-age=300");
  assert.equal(m2.headers.get("Access-Control-Allow-Origin"), "*");
  assert.equal((await m2.json()).release, release);

  const nf = await handleRequest(
    new Request("https://shards.texspace.dev/txg/v4/shards/missing.txg", {
      headers: { Range: "bytes=0-1023" },
    }),
    env,
    ctx,
    cache
  );
  assert.equal(nf.status, 404);
}

// 9. Dual-origin R2 + NVMe hedged race & automatic failover
{
  const origFetch = globalThis.fetch;
  try {
    // 9a. Fast NVMe origin wins over slow R2
    const slowBucket = {
      async head(k) { return bucket.head(k); },
      async get(k, opts) {
        await new Promise((res) => setTimeout(res, 60));
        return bucket.get(k, opts);
      },
    };
    globalThis.fetch = async (url) => {
      assert.equal(url, "https://nvme.example/txg/v4/shards/br_se.txg?r=1000-2023");
      const out = new Uint8Array(1024);
      for (let i = 0; i < 1024; i++) out[i] = (1000 + i) & 0xff;
      return new Response(out, {
        status: 200,
        headers: {
          "Content-Type": "application/octet-stream",
          "X-Txg-Content-Range": "bytes 1000-2023/846275876",
          "CF-Cache-Status": "HIT",
        },
      });
    };
    const rFast = await handleRequest(
      new Request("https://shards.texspace.dev/txg/v4/shards/br_se.txg?r=1000-2023"),
      { SHARDS_BUCKET: slowBucket, NVME_ORIGIN: "https://nvme.example" },
      ctx,
      cache
    );
    await Promise.all(pending.splice(0));
    assert.equal(rFast.status, 200);
    assert.equal(rFast.headers.get("X-Txg-Cache"), "MISS");
    assert.equal(rFast.headers.get("X-Txg-Origin"), "nvme-tiered");
    assert.equal((await rFast.arrayBuffer()).byteLength, 1024);

    // 9b. NVMe 503 fails over cleanly to R2
    globalThis.fetch = async () => new Response("Service Unavailable", { status: 503 });
    const rFailover = await handleRequest(
      new Request("https://shards.texspace.dev/txg/v4/shards/br_se.txg?r=2048-3071"),
      { SHARDS_BUCKET: bucket, NVME_ORIGIN: "https://nvme.example" },
      ctx,
      cache
    );
    await Promise.all(pending.splice(0));
    assert.equal(rFailover.status, 200);
    assert.equal(rFailover.headers.get("X-Txg-Origin"), "r2");
    assert.equal((await rFailover.arrayBuffer()).byteLength, 1024);
  } finally {
    globalThis.fetch = origFetch;
  }
}

// 10. Immutable release slices use R2 even when legacy data has an NVMe mirror.
{
  const origFetch = globalThis.fetch;
  let mirrorReads = 0;
  globalThis.fetch = async () => {
    mirrorReads++;
    return new Response("Unverified mirror", { status: 503 });
  };
  try {
    const origin = { SHARDS_BUCKET: bucket, NVME_ORIGIN: "https://nvme.example" };
    const key = `${releasePrefix}/shards/br_se.txg`;
    const url = `https://shards.texspace.dev/${key}`;
    const before = bucket.calls.length;
    // Same byte window as test 9a, but a different release and total length.
    const cold = await handleRequest(new Request(url, {
      headers: { Range: "bytes=1000-2023" },
    }), origin, ctx, cache);
    await Promise.all(pending.splice(0));
    assert.equal(cold.status, 206);
    assert.equal(cold.headers.get("X-Txg-Origin"), "r2");
    assert.equal(cold.headers.get("X-Txg-Cache"), "MISS");
    const warm = await handleRequest(new Request(url + "?r=1000-2023"), origin, ctx, cache);
    assert.equal(warm.status, 200);
    assert.equal(warm.headers.get("X-Txg-Cache"), "HIT");
    for (const response of [cold, warm]) {
      assertRangeCors(response);
      assert.equal(response.headers.get("Cache-Control"), "public, max-age=31536000, immutable");
      assert.equal(response.headers.get("Content-Range"), "bytes 1000-2023/4096");
      assert.equal(response.headers.get("Content-Length"), "1024");
      assert.equal((await response.arrayBuffer()).byteLength, 1024);
    }
    assert.deepEqual(bucket.calls.slice(before), [{ op: "get", key, range: { offset: 1000, length: 1024 } }]);
    assert.equal(mirrorReads, 0);
  } finally {
    globalThis.fetch = origFetch;
  }
}

console.log("ALL 10 Cloudflare R2 Range Worker tests PASSED!");
