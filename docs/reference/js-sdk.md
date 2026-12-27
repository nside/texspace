---
title: JavaScript & TypeScript SDK Reference
description: Complete API reference for the texspace npm package — Texspace, TexspaceOffline, transports, React components, Web Component, and MapLibre control.
eyebrow: Technical Reference · JavaScript & TypeScript
section: reference
order: 1
---

# JavaScript & TypeScript SDK Reference

Package: **`texspace`** (MIT, zero runtime dependencies, ESM + TypeScript `.d.ts` definitions included). Runs in Browsers, Cloudflare Workers, Node.js 18+, Deno, and Bun.

## Package Entrypoints

| Import Path | Contents |
|---|---|
| `texspace` | `Texspace`, `TexspaceOffline`, `createRangeTransport`, `httpRangeTransport`, `cachedRangeTransport`, `r2BucketTransport` |
| `texspace/element` | `<texspace-address-input>` (`TexspaceAddressInputElement`), `defineTexspaceAddressInput`, `extractAddressDetail`, `autofillFormFields`, `resolveGeoipFocus`, `DEFAULT_TXG_URL`, `DEFAULT_GEOIP_URL` |
| `texspace/react` | `<TexspaceAddressInput />`, `useTexspace()` hook (SSR-safe, optional `react` peer dep) |
| `texspace/maplibre` | `TexspaceControl` drop-in MapLibre GL JS `IControl` |
| `texspace/wasm/texspace_wasm_bg.wasm` | Direct `.wasm` binary asset (useful for Cloudflare Workers static module imports) |

---

## `Texspace` (Serverless HTTP-Range Client)

### Factory Methods

#### `Texspace.open(baseUrl, options?)`
Opens a routed multi-shard planet archive anchored at `router.txg`. A URL ending in `.txg` before its query string opens a single shard.

The public CDN client reads `manifest.json` on its first archive request. A `release` of 64 lowercase hex characters pins the client to the same-origin `releases/<release>/` directory for its lifetime. A missing manifest (404) or a legacy manifest without `release` uses the original archive URL. Invalid releases fail the request. Direct spatial decoding and custom transports skip this lookup. On a custom routed origin, set `releaseManifest: true` to enable it.

The shared cache skips custom headers, custom fetch functions, URLs with query strings, and responses marked private, no-store, no-cache, or varying by request header. Use `cache: false` to disable transport caching. Hosts must expose `Content-Range` to browser clients and return exactly the requested bytes, except for initial probes that reach the end of a file.

```ts
const geo = await Texspace.open("https://shards.texspace.dev/txg/v4", {
  routerPath: "router.txg",     // default
  cache: "auto",                // "auto" | false | custom Cache API namespace
  overlays: [],                 // static TXGO archive paths or absolute https:// URLs
  headers: {},                  // extra headers on archive-origin requests
  fetch: globalThis.fetch,      // custom fetch implementation
  maxConcurrent: 16,            // cap simultaneous outbound HTTP 206 fetches
  transport: undefined,         // custom RangeTransport (overrides fetch)
  wasm: undefined,              // WebAssembly.Module | URL | Uint8Array | ArrayBuffer
  cf: undefined,                // optional Cloudflare Workers `fetch(..., { cf })`
});
```

#### `Texspace.openShard(shardUrl, options?)`
Opens a standalone single `.txg` regional shard directly (e.g. `"https://shards.texspace.dev/txg/v4/shards/us_ca.txg"`), bypassing `router.txg`. Accepts the same `OpenOptions`.

---

### Core Geocoding Methods

#### `geo.search(query, options?) -> Promise<TxgSearchResponse>`
Forward geocoding across streets, rooftops, parcels, intersections (`Market St & 4th St, San Francisco`), postcodes, POIs, landmarks, IATA codes (`SFO`, `LHR`), direct spatial strings (`s2:`, `h3:`, Plus Codes, DMS, WKT, `geo:`, map URLs), fuzzy typos (`4865 Mision St`, `Califronia`, `Lnodon`), and mounted private overlays.

- `options.limit?: number` (default `5`)
- `options.focus?: [number, number]` — soft proximity bias `[lat, lon]`

```json
{
  "query": "4865 Mision St, San Francisco, CA 94112",
  "count": 2,
  "elapsed_ms": 87.01,
  "results": [
    {
      "label": "4865 Mission Street, San Francisco, 94112, California",
      "name": "4865 Mission Street",
      "lat": 37.72047,
      "lon": -122.43765,
      "layer": "parcel",
      "match_level": "parcel",
      "confidence": 0.99,
      "score": 11.42,
      "shard_id": "us_ca",
      "housenumber": "4865",
      "apn": "6272-015B",
      "postcode": "94112",
      "components": {
        "housenumber": "4865",
        "street": "Mission Street",
        "locality": "San Francisco",
        "county": "San Francisco",
        "region": "California",
        "postcode": "94112",
        "country": "United States",
        "country_code": "US"
      }
    }
  ],
  "range_stats": { "rtt_rounds": 5, "range_requests": 14, "cache_hits": 112, "bytes_fetched": 261120 }
}
```

#### `geo.verify(query, options?) -> Promise<TxgVerifyResponse>`
Verifies and standardizes an address, returning deliverability grade, unit extraction, formatted postal lines, machine-readable `corrections`, and `conflicting_tokens`.

- `options.focus?: [number, number]`
- `status`: `"verified_parcel"` | `"verified_rooftop"` | `"verified_interpolated"` | `"street_only"` | `"postcode_only"` | `"locality_only"` | `"unverified"`
- `deliverable: boolean` — `true` for parcel, rooftop, and interpolated house-number hits.

#### `geo.autocomplete(prefix, options?) -> Promise<TxgSearchResponse>`
Fast typeahead autocomplete returning UTF-8 character-offset `highlights: [start, end][]` and structured `components`. Global city/region prefixes resolve in 1 RTT via `router.txg` admin blocks; address prefixes route directly to the focused or matched metro shard.

- `options.limit?: number` (default `5`)
- `options.focus?: [number, number]`

#### `geo.reverse(lat, lon, options?) -> Promise<TxgReverseResponse>`
Boundary-respecting reverse geocoding (`Parcel -> Rooftop -> Overlay -> POI -> Street -> Admin`) with exact `distance_m` and `components`.

- `options.limit?: number` (default `5`)

#### `geo.structured(query, options?) -> Promise<TxgStructuredResponse>`
Field-level structured geocoding with per-field concordance scoring, `field_matches: string[]`, and `field_conflicts: string[]`.

```ts
const res = await geo.structured(
  {
    housenumber: "2750",
    street: "Middlefield Rd",
    locality: "Palo Alto",
    region: "CA",
    postcode: "94306",
  },
  { limit: 3 }
);
```

---

### Timezone, Spatial Joins (`TXGL`) & Parallel Enrichment

#### `geo.timezone(lat, lon, options?) -> Promise<TxgTimezoneResponse>`
Serverless IANA timezone + DST + local time lookup against static `tz.txg` (1–2 RTTs cold, 0–1 warm).

- `options.tzPath?: string` (default `"tz.txg"`)
- `options.timestamp?: number` — Unix epoch seconds (default `Math.floor(Date.now() / 1000)`)

Returns `{ tzid, abbreviation, utc_offset_secs, raw_offset_secs, dst_offset_secs, utc_offset, is_dst, local_time, timestamp, lat, lon, range_stats }`.

#### `geo.lookupLayer(layerPath, lat, lon, options?) -> Promise<TxgLayerResponse>`
Exact point-in-polygon lookup (exterior rings + interior holes) against any static `TXGL` archive (relative path or cross-origin `https://` URL).

- `options.includeGeometry?: boolean` (default `false`) — return compact MapLibre-ready GeoJSON geometry
- `options.maxMatches?: number` / `options.limit?: number` (default `16`)

Returns `{ layer, description, lat, lon, count, matches: TxgLayerMatch[], range_stats }` where each `TxgLayerMatch` has `{ id, properties, bbox: [min_lat, min_lon, max_lat, max_lon], geometry? }`.

#### `geo.enrich(lat, lon, options?) -> Promise<TxgEnrichResponse>`
Parallel multi-source spatial enrichment coalescing reverse geocoding, `tz.txg`, spatial grid IDs, and arbitrary `TXGL` layers into shared `Promise.all` RTT batches:

```ts
interface EnrichOptions {
  reverse?: boolean;         // default: true
  timezone?: boolean;        // default: true
  spatial?: boolean;         // default: false
  tzPath?: string;           // default: "tz.txg"
  timestamp?: number;        // Unix epoch seconds
  layers?: string[];         // relative paths or absolute https:// URLs
  includeGeometry?: boolean; // default: false
}
```

Returns `{ lat, lon, reverse?, timezone?, spatial?, layers?: Record<string, TxgLayerMatch[]>, range_stats, elapsed_ms }`.

---

### Private Overlays (`TXGO` + In-Memory) & Nearby Search

#### `geo.mountGeoJSON(name, geojson) -> number`
Mounts a GeoJSON `FeatureCollection`, single `Feature`, or `.geojsonl` (object or string) directly into WASM RAM. Returns mounted site count. Replaces any previous overlay with the same `name`.

#### `geo.mountOverlay(name, sites) -> number`
Mounts an array of `{ id?, name, category?, address?, lat, lon, properties? }` site objects directly into WASM RAM. Returns mounted site count.

#### `geo.addOverlay(overlayPath) -> void` / `geo.clearOverlays() -> void`
Registers or clears static HTTP-Range `TXGO` archive paths or cross-origin `https://` URLs.

#### `geo.unmountOverlay(name) -> boolean`
Unmounts an in-memory overlay by name or removes a matching static `TXGO` path.

#### `geo.nearby(queryOrOpts, options?) -> Promise<TxgNearbyResponse>`
Serverless S2 Hilbert proximity & relational search across planet shards and mounted overlays.

Accepts either a natural-language relational string (`"stations within 2km of 10 Downing Street, London"`) or an explicit options object:

```ts
interface NearbyOptions {
  query?: string;
  category?: string;
  lat?: number;
  lon?: number;
  radius_m?: number;         // default: 2000 (clamped 50..50000); aliases: radiusM, radius
  limit?: number;            // default: 10
  includePlanet?: boolean;   // default: true
  includeOverlays?: boolean; // default: true
  focus?: [number, number];  // optional focus for resolving textual anchor
}
```

Returns `{ anchor_lat, anchor_lon, anchor_label?, radius_m, filter?, count, results: TxgNearbyHit[], range_stats }` where each `TxgNearbyHit` has `{ label, name, lat, lon, layer, category?, distance_m, bearing_deg, shard_id, id?, properties? }`.

---

### Zero-Network Spatial Helpers, Batching & Cache Control

#### `geo.encodeSpatial(lat, lon)` & `Texspace.encodeSpatial(lat, lon)`
Zero-network encoding into `{ s2_l10, s2_l13, s2_l16, s2_l13_hex, s2_l13_u64, h3_r5, h3_r7, h3_r9, geohash_6, geohash_8, plus_code, tile_z12, tile_z14, tile_z16, quadkey_12, dms, wkt, geo_uri }`.

#### `geo.parseDirect(query)` & `Texspace.parseDirect(query)`
Zero-network parser returning `{ lat, lon, kind, label, bbox?, polygon?, zoom? } | null` for decimal coords, DMS/DDM, WKT, `geo:` URIs, OpenStreetMap/Google map URLs, `s2:`, `h3:`, `z/x/y`, `qk:`, `gh:`, and Plus Codes.

#### `geo.batch(queries, options?) -> Promise<BatchResponse>`
Client-side deduplicated batch geocoding (zero rows uploaded to any server; shares warm TXG block cache).
- `options.limit?`, `options.focus?`, `options.includeSpatial?`, `options.includeTimezone?`, `options.tzPath?`, `options.signal?: AbortSignal`, `options.onProgress?(progress)`

#### `geo.prefetch(lat?, lon?) -> Promise<TxgPrefetchResponse>`
Pre-warms `router.txg` root — and, when `(lat, lon)` are provided, the enclosing regional shard root and macro admin polygon block.

#### `geo.warm(items, options?) -> Promise<WarmResponse>`
Non-blocking background pre-warmer using a short-lived sibling `TxgClient` sharing the transport cache. Automatically yields to interactive user queries and respects `navigator.connection.saveData`.
- `items`: array of query strings or `{ type: "search" | "verify" | "autocomplete" | "reverse" | "timezone" | "layer" | "enrich" | "nearby" | "prefetch", ... }`
- `options`: `{ signal?: AbortSignal, delayMs?: number, respectSaveData?: boolean }`

#### `geo.cacheStats() -> CacheStats` / `geo.free() -> void`
Returns `{ cached_blocks, total_bytes_fetched, total_range_requests, total_cache_hits }`. Always call `geo.free()` when permanently disposing of an instance to release WASM linear memory.

---

## Transports

- **`createRangeTransport(baseUrl, options?)`** — Builds the same cached transport with release selection used by `Texspace.open`.
- **`httpRangeTransport(baseUrl, options?)`** — Standard `fetch()` HTTP `206 Partial Content` transport (automatically routes absolute `http(s)://` paths directly for cross-origin layers/overlays).
- **`cachedRangeTransport(baseUrl, inner, cacheName?)`** — Wraps any transport with in-flight request coalescing, a 512-entry / 24 MB LRU RAM cache, and Web `Cache API` persistence.
- **`r2BucketTransport(bucket, prefix?)`** — Zero-egress Cloudflare Workers R2 binding transport. The default `txg/v4` prefix resolves the release from the bucket manifest once. Other prefixes are used directly.

---

## `TexspaceOffline` (100% Offline `.txw.zst` City Packs)

For air-gapped or zero-network browser apps (e.g. `sf_city.txw.zst`, `949 KB`):

```ts
import { TexspaceOffline } from "texspace";

const sf = await TexspaceOffline.fromZstdUrl("https://texspace.dev/wasm/sf_city.txw.zst");
// or TexspaceOffline.fromZstdBytes(uint8Array)

sf.search("4865 Mission St Apt 4B, San Francisco 94112", 5);
sf.autocomplete("4865 Miss", 5);
sf.reverse(37.72047, -122.43765, 3);
sf.verify("4865 Mission St 94112");
sf.stats();
sf.free();
```
