import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { handleRequest } from "./handler.mjs";

const wasm = new WebAssembly.Module(readFileSync(new URL("../../js/wasm/texspace_wasm_bg.wasm", import.meta.url)));
const release = "a".repeat(64);
const reverse = () => new Request("https://example.test/v1/reverse?point.lat=40&point.lon=-70");

// Minimal uncompressed TXGR v4 fixture: a 64-byte header and an empty catalog.
// The seven counts are zero, with a one-byte encoded top-admin list.
const router = new Uint8Array(72);
router.set(new TextEncoder().encode("TXGR\x04"));
router[16] = 64;
router[24] = router[32] = 8;
router[70] = 1;

test("HTTP resolves the current public release per request and serves a clamped 206 probe", async (t) => {
  const calls = [];
  const releases = [release, "b".repeat(64)];
  t.mock.method(globalThis, "fetch", async (url, init) => {
    calls.push(url);
    if (url.endsWith("/manifest.json")) return Response.json({ release: releases.shift() });
    assert.match(init.headers.Range, /^bytes=0-\d+$/);
    return new Response(router, { status: 206, headers: { "Content-Range": "bytes 0-71/72" } });
  });
  const cdn = "https://shards.texspace.dev/txg/v4";
  for (const id of [release, "b".repeat(64)]) {
    const response = await handleRequest(reverse(), {}, wasm);
    assert.equal(response.status, 200);
    assert.deepEqual((await response.json()).results, []);
    assert.deepEqual(calls.splice(0), [cdn + "/manifest.json", cdn + "/releases/" + id + "/router.txg"]);
  }
});

test("concurrent R2 requests pin their own releases without HTTP requests", async (t) => {
  const fetch = t.mock.method(globalThis, "fetch", () => assert.fail("unexpected HTTP request"));
  await Promise.all([release, "b".repeat(64)].map(async (id) => {
    const keys = [];
    const bucket = {
      async get(key, opts) {
        keys.push(key);
        if (!opts) return Response.json({ release: id });
        assert.equal(opts.range.offset, 0);
        assert.ok(opts.range.length >= router.length);
        return new Response(router);
      },
    };
    const response = await handleRequest(reverse(), { TXG_BUCKET: bucket }, wasm);
    assert.equal(response.status, 200);
    assert.deepEqual((await response.json()).results, []);
    assert.deepEqual(keys, ["txg/v4/manifest.json", "txg/v4/releases/" + id + "/router.txg"]);
  }));
  assert.equal(fetch.mock.callCount(), 0);
});

test("invalid releases fail before any shard read and errors do not cache", async (t) => {
  const fetch = t.mock.method(globalThis, "fetch", async () => Response.json({ release: "invalid" }));
  const response = await handleRequest(reverse(), {}, wasm);
  assert.equal(response.status, 500);
  assert.equal(response.headers.get("Cache-Control"), "no-store");
  assert.match((await response.json()).error, /manifest release/);
  assert.equal(fetch.mock.callCount(), 1);
});

test("direct spatial searches need no network even during simultaneous requests", async (t) => {
  const fetch = t.mock.method(globalThis, "fetch", () => assert.fail("unexpected HTTP request"));
  await Promise.all(["search", "autocomplete"].map(async (method) => {
    const url = "https://example.test/v1/" + method + "?text=geo:37.77,-122.42";
    const response = await handleRequest(new Request(url), {}, wasm);
    assert.equal(response.status, 200);
    assert.equal((await response.json()).results[0].lat, 37.77);
  }));
  assert.equal(fetch.mock.callCount(), 0);
});
