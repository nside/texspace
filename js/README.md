# `texspace` — JavaScript / TypeScript SDK

Serverless planet-scale geocoding, address verification, autocomplete, and reverse geocoding in **Browsers, Cloudflare Workers, Node.js 18+, Deno, and Bun** — with **zero runtime dependencies and zero backend servers**.

Powered by pure-Rust WebAssembly (`texspace-wasm`) querying immutable `.txg` archives (`router.txg` + 128 Hilbert-clustered `shards/*.txg`) via HTTP `206 Partial Content` Range requests.

## Install

```bash
npm install texspace
```

## Quickstart (Serverless Planet via HTTP Range)

```ts
import { Texspace } from "texspace";

// Zero servers — fetches only the 16-32 KB compressed blocks needed via HTTP Range
const geo = await Texspace.open("https://shards.texspace.dev/txg/v1");

const hits = await geo.search("10 Downing Street, London, SW1A 2AA");
console.log(hits.results[0], hits.range_stats);

const ver = await geo.verify("4865 Mission St Apt 4B 94112 Oakland");
console.log(ver.status, ver.formatted_lines, ver.corrections);

const ac = await geo.autocomplete("4865 Miss", { focus: [37.72, -122.44], limit: 5 });
console.log(ac.results[0].label, ac.results[0].highlights);

const rev = await geo.reverse(37.7485, -122.5020);
console.log(rev.results[0].label, rev.range_stats);
```

### Prefetching & Persistent Browser Cache

In browsers and Cloudflare Workers, `Texspace.open()` automatically caches immutable `.txg` byte ranges in the Web `Cache API` (`caches.open("texspace-txg-v1")`) so returning visitors get 0-RTT router boot across page reloads (pass `{ cache: false }` to opt out).

Call `geo.prefetch(lat, lon)` on page load or map mount to pre-warm `router.txg` and the user's regional shard in the background:

```ts
await geo.prefetch(37.7749, -122.4194); // warms router.txg + us_ca.txg root & macro polygons
```

## MapLibre GL + PMTiles Drop-in Control (`texspace/maplibre`)

100% serverless global vector map + 427M-rooftop geocoder in 3 lines (zero API keys, zero backend servers, zero external CSS):

```ts
import maplibregl from "maplibre-gl";
import { TexspaceControl } from "texspace/maplibre";

const map = new maplibregl.Map({
  container: "map",
  style: "https://tiles.openfreemap.org/styles/liberty",
  center: [-122.4194, 37.7749],
  zoom: 12,
});

map.addControl(
  new TexspaceControl("https://shards.texspace.dev/txg/v1", {
    maplibre: maplibregl,
    reverseOnClick: true,
  }),
  "top-left"
);
```

## Single-Shard Mode (Self-Host One State/Metro on S3 or GitHub Pages)

```ts
const ca = await Texspace.openShard("https://my-bucket.example.com/us_ca.txg");
const res = await ca.search("1600 Amphitheatre Pkwy, Mountain View");
```

## Cloudflare Workers (Zero-Egress R2 Binding)

```ts
import { Texspace, r2BucketTransport } from "texspace";
import wasmModule from "texspace/wasm/texspace_wasm_bg.wasm";

export default {
  async fetch(request: Request, env: Env) {
    const geo = await Texspace.open("https://shards.texspace.dev/txg/v1", {
      wasm: wasmModule,
      transport: r2BucketTransport(env.TXG_BUCKET, "txg/v1"),
    });
    const q = new URL(request.url).searchParams.get("text") || "";
    return Response.json(await geo.search(q));
  },
};
```

## 100% Offline City Pack Mode (`.txw.zst`, Zero Network After Load)

```ts
import { TexspaceOffline } from "texspace";

const sf = await TexspaceOffline.fromZstdUrl("https://texspace.dev/wasm/sf_city.txw.zst");
console.log(sf.search("4865 Mission St Apt 4B, San Francisco 94112"));
```

See [TXG_SPEC.md](https://github.com/nside/texspace/blob/main/TXG_SPEC.md) for the binary format specification.
