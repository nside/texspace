import { Texspace, r2BucketTransport } from "../../js/index.js";

const DEFAULT_ARCHIVE = "https://shards.texspace.dev/txg/v4";

function jsonResponse(data, status = 200) {
  return new Response(JSON.stringify(data), {
    status,
    headers: {
      "Content-Type": "application/json; charset=utf-8",
      "Access-Control-Allow-Origin": "*",
      "Cache-Control": status === 200 ? "public, max-age=300" : "no-store",
    },
  });
}

export async function handleRequest(request, env, wasm) {
  if (request.method === "OPTIONS") {
    return new Response(null, {
      headers: {
        "Access-Control-Allow-Origin": "*",
        "Access-Control-Allow-Methods": "GET, OPTIONS",
        "Access-Control-Allow-Headers": "Content-Type",
      },
    });
  }

  // Keep the compiled WASM module shared. Each request owns its query state,
  // range transport and release pin, even when another request is in flight.
  let client;
  try {
    client = await Texspace.open(env.TXG_BASE_URL || DEFAULT_ARCHIVE, {
      wasm,
      queryRange: false,
      transport: env.TXG_BUCKET ? r2BucketTransport(env.TXG_BUCKET) : undefined,
    });
    const url = new URL(request.url);
    const p = url.searchParams;
    const limit = Math.min(Math.max(parseInt(p.get("size") || "5", 10) || 5, 1), 20);
    const focus = [parseFloat(p.get("focus.point.lat")), parseFloat(p.get("focus.point.lon"))];
    const text = p.get("text") || "";

    switch (url.pathname) {
      case "/v1/search":
        return jsonResponse(await client.search(text, { limit, focus }));
      case "/v1/verify":
        return jsonResponse(await client.verify(text, { focus }));
      case "/v1/autocomplete":
        return jsonResponse(await client.autocomplete(text, { limit, focus }));
      case "/v1/reverse": {
        const lat = parseFloat(p.get("point.lat"));
        const lon = parseFloat(p.get("point.lon"));
        if (!Number.isFinite(lat) || !Number.isFinite(lon)) {
          return jsonResponse({ error: "point.lat and point.lon are required" }, 400);
        }
        return jsonResponse(await client.reverse(lat, lon, { limit }));
      }
      default:
        return jsonResponse({
          engine: "texspace-txg-worker",
          endpoints: ["/v1/search", "/v1/verify", "/v1/autocomplete", "/v1/reverse"],
          cache: client.cacheStats(),
        });
    }
  } catch (err) {
    return jsonResponse({ error: String(err?.message || err) }, 500);
  } finally {
    client?.free();
  }
}
