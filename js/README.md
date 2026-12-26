# `texspace` — JavaScript / TypeScript SDK

Open-source global geocoding from **18 GB** of static TXG v4 files (`541 KiB` brotli WASM): fuzzy typo-tolerant search across **529.8M rooftops** and **102.8M entities**, address verification, autocomplete, reverse geocoding, IANA timezones, **custom polygon spatial joins (`TXGL`)**, **private overlays (`TXGO` / `mountGeoJSON`)**, and **relational nearby search** in **Browsers, Cloudflare Workers, Node.js 18+, Deno, and Bun** — with **zero runtime dependencies and zero backend servers**.

Powered by pure-Rust WebAssembly (`texspace-wasm`) querying immutable `.txg` archives (`router.txg` + 128 Hilbert-clustered `shards/*.txg` + `tz.txg` + custom `TXGL`/`TXGO` files) via HTTP `206 Partial Content` Range requests.

- Full Developer Documentation & Live Interactive Sandboxes: **[texspace.dev/docs](https://texspace.dev/docs)**
- Use-Case Guides: **[Checkout](https://texspace.dev/docs/checkout-autocomplete)** · **[Store Locators](https://texspace.dev/docs/store-locators)** · **[Interactive Maps](https://texspace.dev/docs/interactive-maps)** · **[Territory Enrichment](https://texspace.dev/docs/territory-enrichment)**
- Complete JS/TS API Reference: **[texspace.dev/docs/reference/js-sdk](https://texspace.dev/docs/reference/js-sdk)** · **[docs/reference/js-sdk.md](https://github.com/nside/texspace/blob/main/docs/reference/js-sdk.md)**
- Live Playgrounds: **[texspace.dev/checkout](https://texspace.dev/checkout)** · **[texspace.dev/batch](https://texspace.dev/batch)** · **[nside.github.io/texspace](https://nside.github.io/texspace/)**

## Install

```bash
npm install texspace
```

## Quickstart (Serverless Planet via HTTP Range)

```ts
import { Texspace } from "texspace";

// Zero servers — fetches only the compressed blocks needed via HTTP 206 Range
const geo = await Texspace.open("https://shards.texspace.dev/txg/v4");

// Forward search (with pure-Rust bounded Damerau-Levenshtein typo tolerance)
const hits = await geo.search("4865 Mision St, San Francisco, CA 94112");
console.log(hits.results[0].label, hits.results[0].apn, hits.range_stats);

// Address verification & deliverability grading
const ver = await geo.verify("4865 Mission St Apt 4B 94112 Sacramento");
console.log(ver.status, ver.formatted_lines, ver.corrections, ver.conflicting_tokens);

// Checkout autocomplete with UTF-8 highlight spans
const ac = await geo.autocomplete("2750 Mid", { focus: [37.4419, -122.1430], limit: 5 });
console.log(ac.results[0].label, ac.results[0].highlights);

// Reverse geocoding + IANA timezone + spatial cells + custom polygon layers in parallel!
const enriched = await geo.enrich(37.72047, -122.43765, {
  reverse: true,
  timezone: true,
  spatial: true,
  layers: ["layers/us_states.txg", "layers/world_countries.txg"],
});
console.log(enriched.timezone?.tzid, enriched.layers?.us_states?.[0]?.id, enriched.spatial?.h3_r9);
```

## Territory & Boundary Enrichment (`lookupLayer` & `enrich`)

Pack any GeoJSON polygon file (`texspace pack-layer -i zones.geojson --name zones -o zones.txg`) — delivery zones, sales territories, flood maps, Census tracts — and run exact point-in-polygon joins directly from S3/R2/CDN without running PostGIS:

```ts
// Supports relative paths or cross-origin https:// URLs
const res = await geo.lookupLayer("layers/world_countries.txg", 51.50334, -0.12740, {
  includeGeometry: true,
});
console.log(res.matches[0].id, res.matches[0].properties); // "United Kingdom"
```

## Private Overlays (`mountGeoJSON` / `TXGO`) & Relational `nearby()`

Fuse your own stores, warehouses, or EV chargers directly into planet `search()`, `autocomplete()`, `reverse()`, and `nearby()` — either zero-CLI in browser RAM (`mountGeoJSON`) or as static HTTP-Range `TXGO` archives (`overlays: ["https://cdn.example.com/stores.txg"]`):

```ts
geo.mountGeoJSON("acme", {
  type: "FeatureCollection",
  features: [
    {
      type: "Feature",
      id: "WH-01",
      properties: { name: "Acme Mission Warehouse", category: "warehouse", dock_doors: 12 },
      geometry: { type: "Point", coordinates: [-122.4371, 37.7209] },
    },
  ],
});

// Relational natural-language nearby across planet shards + mounted overlays
const warehouses = await geo.nearby("warehouses within 2km of 4865 Mission St, San Francisco, CA 94112");
const stations   = await geo.nearby("stations within 2km of 10 Downing Street, London", { limit: 5 });

// Coordinate-anchored radius scan (overlay-only skips planet reads entirely!)
const nearby = await geo.nearby({
  lat: 37.72047,
  lon: -122.43765,
  radius_m: 1500,
  category: "warehouse",
  includePlanet: false,
});
```

### Prefetching, Background `warm()` & Persistent Browser Cache

On the public CDN the first range request resolves `manifest.json` and pins the client to one immutable release if available. Set `releaseManifest: true` on custom routed origins with the same directory layout. On custom origins, return HTTP 206 and expose `Content-Range` via CORS. Signed shard URLs are supported. Relative sidecars use sibling URLs without the shard's query parameters.

Requests with custom HTTP headers or fetch implementations, and URLs with query strings, bypass shared storage. Private, no-store, no-cache and varying responses skip the transport cache.

In browsers and Cloudflare Workers, `Texspace.open()` automatically caches immutable `.txg` byte ranges with in-flight coalescing, an in-memory 24 MB LRU cache, and the Web `Cache API` (`caches.open("texspace-txg-v4")`) so returning visitors get 0-RTT router boot across page reloads (pass `{ cache: false }` to opt out).

```ts
await geo.prefetch(37.7749, -122.4194); // warms router.txg + us_ca.txg root & macro polygons

// Non-blocking background pre-warmer (yields to interactive user queries; respects Save-Data)
geo.warm(["10 Downing Street, London, SW1A 2AA", { type: "timezone", lat: 37.7749, lon: -122.4194 }]);
```

## Checkout Address Autocomplete Web Component (`texspace/element`)

The component fills `autocomplete="country"` with the ISO code when available and `autocomplete="country-name"` with the localized name. GeoIP is off by default. Set `geoip="auto"` or the React prop `geoip={true}` to opt in, or supply your own endpoint.

Zero-dependency `<texspace-address-input>` Custom Element — drop-in replacement for Google Places Autocomplete ($0/mo, 0 API keys, 0 customer PII uploaded). Automatically fills sibling `<input autocomplete="address-level2" | "address-level1" | "postal-code" | "country-name">` fields in any `<form>`:

```html
<script type="module" src="https://cdn.jsdelivr.net/npm/texspace/element.js"></script>

<form>
  <texspace-address-input name="street" verify placeholder="Start typing your address..."></texspace-address-input>
  <input name="apt" autocomplete="address-line2" placeholder="Apt / Suite" />
  <input name="city" autocomplete="address-level2" placeholder="City" />
  <input name="state" autocomplete="address-level1" placeholder="State / Region" />
  <input name="zip" autocomplete="postal-code" placeholder="Postal code" />
  <input name="country" autocomplete="country-name" placeholder="Country" />
</form>

<script>
  document.querySelector("texspace-address-input").addEventListener("texspace:select", (e) => {
    console.log(e.detail); // { addressLine1, addressLine2, city, region, postcode, country, lat, lon, deliverable, apn }
  });
</script>
```

## React / Next.js Component & Hook (`texspace/react`)

SSR-safe typed wrapper around `<texspace-address-input>` + `useTexspace()` hook (optional `react` peer dep, zero runtime overhead):

```tsx
import { TexspaceAddressInput, type TexspaceAddressDetail } from "texspace/react";

export function ShippingForm() {
  const handleSelect = (addr: TexspaceAddressDetail) => {
    console.log(addr.addressLine1, addr.city, addr.postcode, addr.deliverable, addr.lat, addr.lon);
  };

  return (
    <form>
      <TexspaceAddressInput verify onSelect={handleSelect} placeholder="Shipping address..." />
      <input name="city" autoComplete="address-level2" />
      <input name="state" autoComplete="address-level1" />
      <input name="zip" autoComplete="postal-code" />
      <input name="country" autoComplete="country-name" />
    </form>
  );
}
```

## MapLibre GL + PMTiles Drop-in Control (`texspace/maplibre`)

100% serverless global vector map + 529.8M-rooftop geocoder in 3 lines (zero API keys, zero backend servers, zero external CSS):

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
  new TexspaceControl("https://shards.texspace.dev/txg/v4", {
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
    const geo = await Texspace.open("https://shards.texspace.dev/txg/v4", {
      wasm: wasmModule,
      transport: r2BucketTransport(env.TXG_BUCKET, "txg/v4"),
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
