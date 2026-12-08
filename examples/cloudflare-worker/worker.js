/**
 * Zero-server global geocoding Cloudflare Worker powered by texspace-txg (HTTP Range + WASM).
 *
 * Queries all 529.8M global rooftops directly from static `.txg` v4 files in Cloudflare R2
 * via HTTP `206 Partial Content` Range requests — $0 idle compute, no Postgres/Elasticsearch.
 *
 * Endpoints:
 *   GET /v1/search?text=10+Downing+Street,+London
 *   GET /v1/verify?text=4865+Mission+St+Apt+4B+94112+Oakland
 *   GET /v1/autocomplete?text=4865+Miss&focus.point.lat=37.72&focus.point.lon=-122.44
 *   GET /v1/reverse?point.lat=37.7485&point.lon=-122.5020
 */

import init, { TxgClient } from "./wasm/texspace_wasm.js";
import wasmModule from "./wasm/texspace_wasm_bg.wasm";

let clientPromise = null;

async function getClient() {
  if (!clientPromise) {
    clientPromise = (async () => {
      await init(wasmModule);
      return TxgClient.routed("router.txg");
    })();
  }
  return clientPromise;
}

async function runTxg(client, env, stepFn) {
  const baseUrl = (env.TXG_BASE_URL || "https://shards.texspace.dev/txg/v4").replace(/\/+$/, "");
  const t0 = Date.now();
  client.beginQuery();
  for (let round = 0; round < 16; round++) {
    const step = JSON.parse(stepFn());
    if (step.error) throw new Error(step.error);
    if (step.done) {
      return { ...step.result, elapsed_ms: Date.now() - t0 };
    }
    const fetched = await Promise.all(
      step.ranges.map(async (r) => {
        // Direct R2 bucket binding (0 egress, lowest latency) or public HTTP Range fallback.
        if (env.TXG_BUCKET) {
          const obj = await env.TXG_BUCKET.get(`txg/v4/${r.path}`, {
            range: { offset: r.offset, length: r.len },
          });
          if (!obj) throw new Error(`Missing R2 object: txg/v4/${r.path}`);
          return [r, new Uint8Array(await obj.arrayBuffer())];
        }
        const end = r.offset + r.len - 1;
        const resp = await fetch(`${baseUrl}/${r.path}`, {
          headers: { Range: `bytes=${r.offset}-${end}` },
          cf: { cacheEverything: true, cacheTtl: 86400 },
        });
        if (resp.status !== 206 && resp.status !== 200) {
          throw new Error(`HTTP ${resp.status} for ${r.path} bytes=${r.offset}-${end}`);
        }
        return [r, new Uint8Array(await resp.arrayBuffer())];
      })
    );
    for (const [r, buf] of fetched) {
      client.provideRange(r.path, r.offset, r.len, r.clamp_eof, buf);
    }
    client.finishRound();
  }
  throw new Error("TXG exceeded maximum range round-trips");
}

function jsonResponse(data, status = 200) {
  return new Response(JSON.stringify(data), {
    status,
    headers: {
      "Content-Type": "application/json; charset=utf-8",
      "Access-Control-Allow-Origin": "*",
      "Cache-Control": "public, max-age=300",
    },
  });
}

export default {
  async fetch(request, env) {
    if (request.method === "OPTIONS") {
      return new Response(null, {
        headers: {
          "Access-Control-Allow-Origin": "*",
          "Access-Control-Allow-Methods": "GET, OPTIONS",
          "Access-Control-Allow-Headers": "Content-Type",
        },
      });
    }
    try {
      const url = new URL(request.url);
      const p = url.searchParams;
      const client = await getClient();
      const limit = Math.min(Math.max(parseInt(p.get("size") || "5", 10) || 5, 1), 20);
      const fla = p.has("focus.point.lat") ? parseFloat(p.get("focus.point.lat")) : NaN;
      const flo = p.has("focus.point.lon") ? parseFloat(p.get("focus.point.lon")) : NaN;

      if (url.pathname === "/v1/search") {
        const q = p.get("text") || "";
        return jsonResponse(
          await runTxg(client, env, () => client.stepSearchJson(q, limit, fla, flo))
        );
      }
      if (url.pathname === "/v1/verify") {
        const q = p.get("text") || "";
        return jsonResponse(
          await runTxg(client, env, () => client.stepVerifyJson(q, fla, flo))
        );
      }
      if (url.pathname === "/v1/autocomplete") {
        const q = p.get("text") || "";
        return jsonResponse(
          await runTxg(client, env, () => client.stepAutocompleteJson(q, limit, fla, flo))
        );
      }
      if (url.pathname === "/v1/reverse") {
        const lat = parseFloat(p.get("point.lat") || "");
        const lon = parseFloat(p.get("point.lon") || "");
        if (!Number.isFinite(lat) || !Number.isFinite(lon)) {
          return jsonResponse({ error: "point.lat and point.lon are required" }, 400);
        }
        return jsonResponse(
          await runTxg(client, env, () => client.stepReverseJson(lat, lon, limit))
        );
      }
      return jsonResponse({
        engine: "texspace-txg-worker",
        endpoints: ["/v1/search", "/v1/verify", "/v1/autocomplete", "/v1/reverse"],
        cache: JSON.parse(client.cacheStatsJson()),
      });
    } catch (err) {
      return jsonResponse({ error: String(err?.message || err) }, 500);
    }
  },
};
