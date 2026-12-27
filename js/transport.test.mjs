import test from "node:test";
import assert from "node:assert/strict";
import { createRangeTransport, httpRangeTransport, r2BucketTransport } from "./index.js";
import {
  DEFAULT_GEOIP_URL,
  TexspaceAddressInputElement,
  autofillFormFields,
  extractAddressDetail,
} from "./element.js";

const cdn = "https://shards.texspace.dev/txg/v4";
const local = "https://test.example/data";
const req = { path: "router.txg", offset: 3, len: 2, clamp_eof: false };

function slice(status = 206, range = "bytes 3-4/10", bytes = [3, 4], headers = {}) {
  return new Response(new Uint8Array(bytes), {
    status,
    headers: { "Content-Range": range, ...headers },
  });
}

test("standard Range responses require matching offsets, lengths and status", async () => {
  for (const invalid of [
    () => slice(200),
    () => slice(206, "bytes 2-3/10"),
    () => slice(206, "bytes 3-4/4"),
    () => slice(206, "bytes 3-4/10", [3]),
    () => slice(206, "bytes 3-5/10", [3, 4, 5]),
    () => slice(206, "bytes 3-3/4", [3]),
    () => slice(206, "bytes 3-4/10", [3, 4], { "Content-Length": "20" }),
    () => new Response(new Uint8Array(6), { status: 200 }),
    () => new Response(new Uint8Array(2), { status: 206 }),
  ]) {
    const read = httpRangeTransport(local, { fetch: invalid });
    await assert.rejects(read(req), /Invalid TXG Range/);
  }
  const probe = { ...req, clamp_eof: true };
  const short = httpRangeTransport(local, { fetch: () => slice(206, "bytes 3-3/10", [3]) });
  await assert.rejects(short(probe), /Invalid TXG Range/);
  const eof = httpRangeTransport(local, { fetch: () => slice(206, "bytes 3-3/4", [3]) });
  assert.deepEqual(await eof(probe), new Uint8Array([3]));
});

test("query slices are chosen by resolved URL, preserving external overlays' Range header", async () => {
  const calls = [];
  const read = httpRangeTransport(cdn, {
    fetch: (url, init) => {
      calls.push([url, init.headers.Range]);
      return slice(init.headers.Range ? 206 : 200);
    },
  });
  await read(req);
  await read({ ...req, path: local + "/sites.txg" });
  assert.deepEqual(calls, [
    [cdn + "/router.txg?r=3-4", undefined],
    [local + "/sites.txg", "bytes=3-4"],
  ]);
});

test("signed single shard uses its own URL, with distinct sibling sidecars", async () => {
  const urls = [];
  const signed = local + "/x.txg?signature=abc/def";
  const read = createRangeTransport(signed, {
    fetch: (url) => { urls.push(url); return slice(); },
  });
  for (const path of ["x.txg", "tz.txg", "layers/zones.txg"]) {
    await read({ ...req, path });
  }
  assert.deepEqual(urls, [signed, local + "/tz.txg", local + "/layers/zones.txg"]);
});

test("custom headers remain on the configured archive origin", async () => {
  const headers = [];
  const read = createRangeTransport(local, {
    headers: { "X-Catalog": "sample" },
    fetch: (url, init) => { headers.push(init.headers); return slice(); },
  });
  await read(req);
  await read({ ...req, path: "https://layers.example/test.txg" });
  assert.deepEqual(headers, [
    { Range: "bytes=3-4", "X-Catalog": "sample" },
    { Range: "bytes=3-4" },
  ]);
});

test("one manifest pins all requests including sidecars, new clients can advance", async () => {
  const urls = [];
  let release = "a".repeat(64);
  const fetch = (url) => {
    urls.push(url);
    return url.endsWith("/manifest.json")
      ? Response.json({ release, base_url: "https://ignored.example" })
      : slice(200);
  };
  const read = createRangeTransport(cdn + "/", { fetch });
  assert.equal(urls.length, 0);
  await Promise.all([read(req), read(req)]);
  const old = cdn + "/releases/" + release;
  release = "b".repeat(64);
  await read({ ...req, path: "shards/x.txg" });
  const next = createRangeTransport(cdn + "/shards/x.txg", { fetch });
  await next({ ...req, path: "x.txg" });
  await next({ ...req, path: "tz.txg" });
  const current = cdn + "/releases/" + release;
  assert.deepEqual(urls, [
    cdn + "/manifest.json",
    old + "/router.txg?r=3-4",
    old + "/shards/x.txg?r=3-4",
    cdn + "/manifest.json",
    current + "/shards/x.txg?r=3-4",
    current + "/tz.txg?r=3-4",
  ]);
});

test("legacy manifests, missing manifests and custom transports preserve static operation", async () => {
  for (const manifest of [Response.json({ prefix: "txg/v4" }), new Response(null, { status: 404 })]) {
    const read = createRangeTransport(cdn, {
      fetch: (url) => {
        if (url === cdn + "/manifest.json") return manifest;
        assert.equal(url, cdn + "/router.txg?r=3-4");
        return slice(200);
      },
    });
    await read(req);
  }
  const custom = () => new Uint8Array([0, 1]);
  assert.equal(createRangeTransport(cdn, { transport: custom }), custom);
  const invalid = createRangeTransport(local, {
    releaseManifest: true,
    fetch: () => Response.json({ release: "../invalid" }),
  });
  await assert.rejects(invalid(req), /Invalid TXG manifest release/);
});

test("R2 binding pins a release once and rejects incomplete blocks", async () => {
  const calls = [];
  const release = "c".repeat(64);
  const read = r2BucketTransport({
    async get(key, opts) {
      calls.push(key);
      const data = !opts
        ? new TextEncoder().encode(JSON.stringify({ release }))
        : new Uint8Array([3, 4]);
      return { size: 10, arrayBuffer: async () => data.buffer };
    },
  });
  assert.deepEqual(await read(req), new Uint8Array([3, 4]));
  await assert.rejects(read({ ...req, len: 3 }), /Invalid R2 TXG Range/);
  await assert.rejects(read({ ...req, len: 3, clamp_eof: true }), /Invalid R2 TXG Range/);
  assert.deepEqual(calls, [
    "txg/v4/manifest.json",
    ...Array(3).fill("txg/v4/releases/" + release + "/router.txg"),
  ]);
});

test("shared storage keeps public immutable slices separate from private catalog reads", async () => {
  const entries = new Map();
  const { caches, fetch } = globalThis;
  let calls = 0;
  try {
    globalThis.caches = {
      open: async () => ({
        match: async (key) => entries.get(key)?.clone(),
        put: async (key, response) => entries.set(key, response),
      }),
    };
    globalThis.fetch = async (url, { headers }) => {
      calls++;
      const catalog = Number(headers["X-Catalog"] ?? 0);
      return slice(206, "bytes 3-4/10", [catalog, 4], {
        "Cache-Control": url.endsWith("private.txg") ? "no-store" : "public, immutable",
      });
    };
    for (const catalog of [0, 1, 2, 0]) {
      const headers = catalog ? { "X-Catalog": catalog } : {};
      const read = createRangeTransport(local, { headers });
      assert.equal((await read(req))[0], catalog);
    }
    assert.equal(calls, 3);
    assert.equal(entries.size, 1);
    const read = createRangeTransport(local);
    await read({ ...req, path: "private.txg" });
    await read({ ...req, path: "private.txg" });
    assert.equal(calls, 5);
    assert.equal(entries.size, 1);

    const custom = createRangeTransport(local, { fetch: () => slice(206, "bytes 3-4/10", [8, 9]) });
    assert.equal((await custom(req))[0], 8);
  } finally {
    if (caches === undefined) delete globalThis.caches;
    else globalThis.caches = caches;
    globalThis.fetch = fetch;
  }
});

test("checkout uses ISO values for country, localized names for country-name and counts matches", () => {
  const detail = extractAddressDetail({ components: { country: "Deutschland", country_code: "DE" } });
  const select = {
    tagName: "SELECT", value: "CA",
    options: [{ value: "CA", text: "Canada" }, { value: "DE", text: "Germany" }],
    getAttribute: (k) => k === "autocomplete" ? "shipping country" : null,
    dispatchEvent() {},
  };
  const text = { ...select, tagName: "INPUT", getAttribute: () => "country-name" };
  const miss = { ...select, options: [] };
  assert.equal(detail.countryCode, "DE");
  assert.equal(autofillFormFields({ querySelectorAll: () => [select, text, miss] }, detail), 2);
  assert.equal(select.value, "DE");
  assert.equal(text.value, "Deutschland");
  assert.equal(miss.value, "CA");
  const verified = extractAddressDetail(detail.hit, { components: { country: "Canada", country_code: "CA" } });
  assert.equal(verified.countryCode, "CA");
});

test("GeoIP is disabled unless the caller opts in", () => {
  const getter = Object.getOwnPropertyDescriptor(TexspaceAddressInputElement.prototype, "geoip").get;
  assert.equal(getter.call({ hasAttribute: () => false }), false);
  assert.equal(getter.call({ hasAttribute: () => true, getAttribute: () => "auto" }), DEFAULT_GEOIP_URL);
});

test("httpRangeTransport enforces maxConcurrent limit across parallel reads", async () => {
  let active = 0;
  let peak = 0;
  const read = httpRangeTransport(local, {
    maxConcurrent: 3,
    fetch: async () => {
      active += 1;
      peak = Math.max(peak, active);
      await new Promise((r) => setTimeout(r, 15));
      active -= 1;
      return slice(206, "bytes 3-4/10", [3, 4]);
    },
  });
  const results = await Promise.all(
    Array.from({ length: 10 }, (_, i) => read({ ...req, path: `shards/s${i}.txg` }))
  );
  assert.equal(results.length, 10);
  for (const buf of results) {
    assert.deepEqual(buf, new Uint8Array([3, 4]));
  }
  assert.ok(peak <= 3, `expected peak concurrency <= 3, got ${peak}`);
  assert.equal(peak, 3);
});
