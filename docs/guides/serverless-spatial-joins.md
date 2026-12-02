# Serverless Spatial Joins (`TXGL` & `enrich()`)

**`TXGL` is PMTiles for Point-in-Polygon.** Pack any GeoJSON `FeatureCollection` or newline-delimited `.geojsonl` of `Polygon` / `MultiPolygon` features — Census tracts & FIPS codes, FEMA flood zones, congressional or school districts, sales territories, delivery geofences, tax jurisdictions — into a single immutable static `.txg` file.

Host that file on Cloudflare R2, AWS S3, GCS, or GitHub Pages. Any browser, Cloudflare Worker, or Node process resolves exact point-in-polygon joins (including interior holes!) in **1–2 HTTP `206 Partial Content` RTTs** with **zero PostGIS servers**.

---

## How `TXGL` Works

1. **Compact bbox directory at offset `0`:** A single 64 KB initial probe loads the file header and compressed feature bbox table (sorted smallest-area first so nested enclaves match ahead of enclosing zones).
   - For layers `< 64 KB` total, the initial probe fetches the entire archive in **1 single RTT** (header + root + feature blocks all served from RAM!).
2. **Bundled feature blocks:** Only the `1–3` candidate features whose bounding boxes cover `(lat, lon)` are fetched in one parallel HTTP 206 round. Each block bundles **both** delta-E7 quantized polygons (exterior rings + interior holes) **and** arbitrary JSON `properties`.
3. **Exact verification in WASM/Rust:** Exact `geo::Contains` testing eliminates bbox false positives and properly excludes polygon holes.

---

## Step 1: Pack Any GeoJSON Polygon Dataset

Install the CLI (`cargo install texspace`) and run `texspace pack-layer`:

```bash
texspace pack-layer \
  --input delivery_zones.geojson \
  --name delivery_zones \
  --description "Bay Area express delivery zones" \
  --id-prop zone_id \
  --simplify 0.0005 \
  --out delivery_zones.txg
```

### Packer Flags

| Flag | Required | Description |
|---|---:|---|
| `-i, --input <PATH>` | Yes | GeoJSON `FeatureCollection`, single `Feature`, or newline-delimited `.geojsonl` / `.ndjson` of `Polygon`/`MultiPolygon` features. |
| `--name <STRING>` | Yes | Layer identifier stored in the archive root (used as the key inside `enrich().layers`). |
| `--description <STRING>` | No | Human-readable metadata string returned on `lookupLayer()`. |
| `--id-prop <KEY>` | No | Property name to extract as each feature's `id` (defaults to GeoJSON `feature.id`, then `properties.id` / `GEOID` / `geoid` / `code` / `name` / `NAME`). |
| `--simplify <DEGREES>` | No | Optional Douglas-Peucker tolerance in decimal degrees (e.g. `0.001` ≈ 110 m, `0.0005` ≈ 55 m). Omit for full raw geometry precision. |
| `-o, --out <PATH>` | Yes | Output `.txg` archive path. |

### Real-World Compression Benchmarks

| Dataset | Input GeoJSON | Packed `TXGL` | Root Directory | Cold Lookup |
|---|---:|---:|---:|---|
| US States + DC + PR (52 features, 6,290 polygons) | `1.13 MB` | **`283 KB`** | `1.7 KB` | 2 RTTs, ~3 ms |
| World Countries (172 features, 67,813 polygons, `--simplify 0.001`) | `10.93 MB` | **`2.74 MB`** | `5.9 KB` | 2 RTTs, ~3 ms |

---

## Step 2: Host on Static Object Storage

Upload the `.txg` file to Cloudflare R2, S3, GCS, or any static CDN with `Cache-Control: public, max-age=31536000, immutable` and standard Range CORS headers (`Access-Control-Allow-Origin: *`, `Access-Control-Allow-Headers: Range`, `Access-Control-Expose-Headers: Content-Range, Content-Length, Accept-Ranges`).

See the [Deployment & Self-Hosting Guide](deployment-and-self-hosting.md#cors-and-range-headers-for-r2--s3--cdn) for exact copy-paste R2/S3 CORS JSON.

---

## Step 3: Query a Single Layer (`lookupLayer`)

You can pass either a **relative path** (resolved against the `baseUrl` passed to `Texspace.open()`) **or an absolute cross-origin `https://` URL** hosted on your own bucket:

```ts
import { Texspace } from "texspace";

const geo = await Texspace.open("https://shards.texspace.dev/txg/v2");

// 1. Query a hosted relative layer
const country = await geo.lookupLayer("layers/world_countries.txg", 51.50334, -0.12740);
console.log(country.matches[0]);
// {
//   id: "United Kingdom",
//   properties: { name: "United Kingdom", layer: "country", ... },
//   bbox: [49.86, -8.65, 60.86, 1.77]
// }

// 2. Query your own cross-origin TXGL archive and request compact GeoJSON geometry for MapLibre
const zone = await geo.lookupLayer(
  "https://cdn.example.com/layers/delivery_zones.txg",
  37.72047,
  -122.43765,
  { includeGeometry: true, maxMatches: 4 }
);
console.log(zone.matches[0].properties); // arbitrary JSON properties preserved verbatim
console.log(zone.matches[0].geometry);   // ready for map.getSource("zone").setData(...)
```

### CLI Equivalent

```bash
texspace txg \
  --txg https://shards.texspace.dev/txg/v2 \
  --mode layer \
  --lat 51.50334 --lon -0.12740 \
  --layers layers/world_countries.txg \
  --geometry
```

---

## Step 4: Unified Parallel Enrichment (`enrich()`)

Instead of awaiting reverse geocoding, timezone lookup, and multiple custom polygon layers sequentially, call `geo.enrich(lat, lon, options)`. The Sans-I/O state machine **coalesces all missing byte ranges across `router.txg`, the enclosing regional shard, `tz.txg`, and every requested `TXGL` layer into parallel `Promise.all` RTT rounds**:

```ts
const enriched = await geo.enrich(37.72047, -122.43765, {
  reverse: true,
  timezone: true,
  spatial: true,
  includeGeometry: false,
  layers: [
    "layers/us_states.txg",
    "layers/world_countries.txg",
    "https://cdn.example.com/layers/fema_flood.txg",
  ],
});

console.log({
  address:  enriched.reverse?.label,
  tz:       enriched.timezone?.tzid,              // "America/Los_Angeles"
  utcOff:   enriched.timezone?.utc_offset,        // "-08:00"
  h3:       enriched.spatial?.h3_r9,              // "89283082a73ffff"
  state:    enriched.layers?.us_states?.[0]?.id,  // "California"
  country:  enriched.layers?.world_countries?.[0]?.id, // "United States"
  flood:    enriched.layers?.fema_flood?.[0]?.properties,
  stats:    enriched.range_stats,                 // { rtt_rounds: 4, ... }
});
```

### CLI Equivalent

```bash
texspace txg \
  --txg https://shards.texspace.dev/txg/v2 \
  --mode enrich \
  --lat 37.72047 --lon -122.43765 \
  --spatial \
  --layers layers/us_states.txg,layers/world_countries.txg \
  --json
```

Use `--no-reverse` or `--no-timezone` when you only want custom polygon layers + spatial cell IDs.

---

## Public Live Demo Layers

Try these immediately against `https://shards.texspace.dev/txg/v2`:

| Path | Features | Polygons | Size | Description |
|---|---:|---:|---:|---|
| `layers/us_states.txg` | 52 | 6,290 | `283 KB` | All 50 US states, District of Columbia, and Puerto Rico |
| `layers/world_countries.txg` | 172 | 67,813 | `2.74 MB` | Global country boundaries (`--simplify 0.001`) |

For the binary wire format of `TXGL`, see [TXG_SPEC.md §6](../../TXG_SPEC.md#6-archive-type-4-polygon-spatial-join-layer-txg-magic-txgl).
