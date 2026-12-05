# texspace

**Open-source geocoding from 9.2 GB of static files.**

Forward search, reverse geocoding, autocomplete, address verification, offline IANA timezones, and custom point-in-polygon joins across **450.7M global rooftops** and **77.2M entities** — directly from S3/R2 over HTTP Range requests (`394 KiB` brotli WASM), memory-mapped on local disk (`8.1 ms` p50, `510 QPS`), or over full SQLite shards (`95.7%` Top-1, `3.54B` buildings, `20.3M` parcel polygons). MIT license, `$0` per request, no Postgres, no Elasticsearch, no `libpostal`.

- **Site & Docs:** [texspace.dev](https://texspace.dev) · [texspace.dev/docs](https://texspace.dev/docs) · In-repo: [`docs/README.md`](docs/README.md)
- **Live Browser Prototypes (0 servers):** [Checkout UI](https://texspace.dev/checkout) · [Store Locator](https://texspace.dev/locator) · [MapLibre](https://nside.github.io/texspace/) · [Territory Enrich](https://texspace.dev/enrich) · [Private Batch CSV](https://texspace.dev/batch) · [AI Agents / MCP](https://texspace.dev/agents) · [100% Offline](https://texspace.dev/offline)
- **Packages:** [`npm install texspace`](https://www.npmjs.com/package/texspace) · [`cargo install texspace`](https://crates.io/crates/texspace) · [GitHub Releases](https://github.com/nside/texspace/releases)

| | Verified Fact |
|---|---|
| **Accuracy (440-query 9-country civic holdout)** | **95.7%** SQLite / **94.5%** `.txg` Top-1 (`13.4 m` / `15.6 m` med, ECE `0.018`) vs. ArcGIS `95.0%`, Google `93.6%`, HERE `90.9%`, Mapbox `87.5%`, Pelias `76.6%` |
| **Footprint & Speed** | `9.17 GB` whole-planet static `.txg` (`~$0.14/mo` on R2); **`8.1 ms`** p50 / **`510 QPS`** local mmap (TXG v3 LZ4 preview: **`7.9 ms`** / **`544 QPS`**, **`2.1 ms`** warm reverse); `394 KiB` brotli WASM |
| **Data Rights & Privacy** | **MIT** code + **OSMF Geocoding Guideline** (permanent coordinate storage allowed); in browser `.txg` mode, queries stay in local WASM RAM (only anonymous HTTP 206 byte ranges leave the client) |
| **Honest Limits** | Commercial business directories (`na_commercial_venues`: `10.5%`–`15.8%` vs. Google `57.9%`) and noisy scraped web strings (`MESSY STREETS`: `76.5%` / `74.1%` vs. Google `88.3%`) still favor commercial Places/web corpora |

---

## Benchmarks

Every number below is reproducible locally from [`eval/`](eval/) (`python3 scripts/eval_scorecard.py`). Full methodology, per-country slices, and statistical tests live in [`eval/COMPETITOR_SCORECARD.md`](eval/COMPETITOR_SCORECARD.md).

### Blind Global Civic Addresses (440 queries, 9 countries, 5 continents)

Sourced strictly from independent municipal and national open-data portals (`eval/third_party_global_holdout.json`) — zero records sampled from Overture, OSM, or OpenAddresses, and zero country bias.

| Engine | Cost / 1M | Top-1 | Top-3 | Median err | ≤10 m | ECE (↓) | p50 latency |
|---|---:|---:|---:|---:|---:|---:|---:|
| **`texspace` (SQLite, local)** | **$0** | **95.7%** | **96.6%** | **13.4 m** | **45.5%** | **0.018** | `18.4 ms` |
| ArcGIS World | $40–$500 | 95.0% | 96.8% | 12.0 m | 47.7% | 0.040 | `269.2 ms` |
| **`texspace` (`.txg` v2, 9.2 GB)** | **$0** | **94.5%** | **95.9%** | **15.6 m** | **43.6%** | **0.038** | **`8.1 ms`** *(local mmap)* |
| Google Maps | $5,000 | 93.6% | 93.9% | 20.9 m | 30.0% | 0.078 | `170.7 ms` |
| HERE v7 | $830 | 90.9% | 91.1% | 14.6 m | 43.0% | 0.050 | `173.3 ms` |
| Mapbox v6 | $750–$5,000 | 87.5% | 90.0% | 19.6 m | 37.5% | 0.262 | `206.0 ms` |
| Pelias / Geocode Earth | $500–$1,000 | 76.6% | 77.0% | 23.4 m | 35.0% | 0.143 | `258.2 ms` |
| Photon (OSM) | Self-hosted | 63.2% | 66.6% | 27.1 m | 22.5% | — | `813.5 ms` |

*Exact McNemar tests vs. `texspace` (SQLite): ArcGIS `p = 0.65` (`11` vs `8`, statistical tie), Google `p = 0.078` (`15` vs `6`), HERE `p = 5.1e-4` (`28` vs `7`), Mapbox `p = 1.7e-8` (`40` vs `4`), Pelias `p = 5.9e-21` (`89` vs `5`), Photon `p = 8.0e-37` (`149` vs `6`). On the 17-shard holdout subset covering all 440 queries, `.txg` v3 matches `94.5%` Top-1 while cutting median error to `14.5 m`, reducing HTTP Range bytes by `-37%` p50 / `-52%` p95 (and `1` RTT / `25.5 KB` p50 on reverse), and running at `7.9 ms` p50 / `544 QPS` (`2.1 ms` warm reverse) on local LZ4 `mmap`.*

### Full 8-Suite Summary

| Suite | `texspace` (SQLite) | `texspace` (TXG v2) | Google | ArcGIS | HERE v7 | Mapbox v6 | Pelias |
|---|---:|---:|---:|---:|---:|---:|---:|
| **Global Blind Holdout** (440 mixed, Top-1 / FPR ↓) | **98.2%** / `0.0%` | **97.0%** / `0.0%` | 92.5% / `0.0%` | 91.6% / `30.0%` | 84.3% / `0.0%` | 85.9% / `6.7%` | — |
| **MESSY STREETS Gold** (1,000 web, GH6 ±0.6 km) | **76.5%** | **74.1%** | 88.3% | 85.3% | 85.1% | 81.0% | 67.8% |
| **Non-Address Holdout** (319, Top-1 / FPR ↓) | **79.6%** / `10.0%` | **77.1%** / `12.5%` | 85.3% / `0.0%` | 77.4% / `62.5%` | 66.8% / `27.5%` | 33.2% / `22.5%` | 60.2% / `47.5%` |
| **Global Reverse** (120 pts, ≤150 m / med ↓) | **100.0%** / `3.3 m` | **99.2%** / `8.5 m` | 100.0% / `10.0 m` | 100.0% / `4.7 m` | 100.0% / `4.6 m` | 99.2% / `10.3 m` | 99.2% / `2.6 m` |
| **Focused Autocomplete** (8c / 12c, Top-5) | **93.0%** / **94.7%** | **89.5%** / **96.5%** | — | 21.1% / 57.9% | 91.2% / 96.5% | 73.7% / 68.4% | 91.2% / 93.0% |
| **Unfocused Autocomplete** (12c, Top-5) | **54.4%** | **57.9%** | — | 33.3% | 57.9% | 40.4% | 52.6% |
| **Viewport-Focused Local** (84 cases, Top-1) | **94.0%** | **91.7%** | 63.1% | 95.2% | 86.9% | 60.7% | — |
| **Nearby Search** (18 cases, Radius / Cat / R@15) | `100%` / `93.3%` / **39.7%** | `100%` / `89.3%` / `27.0%` | — | `100%` / `100%` / `24.5%` | `100%` / `98.8%` / `27.9%` | `95.8%` / `100%` / `2.9%` | `84.3%` / `100%` / `33.3%` |

Private `TXGO` overlay fusion hits **100.0% recall (40/40)** with `0` radius violations and `0` distance-order violations. Offline timezone and spatial `enrich` achieve **100.0%** parity (`114/114`), **100.0%** `zoneinfo` winter/summer DST match (`228/228`), and **100.0%** `world_countries` (`109/109`) / `us_states` (`27/27`) / ocean (`5/5`) PIP accuracy.

### Where `texspace` does not win

- **Long-tail commercial venues & business directories:** On the `na_commercial_venues` slice, `texspace` scores `10.5%` (SQLite) / `15.8%` (TXG) vs. Google `57.9%` and HERE `47.4%`. Open datasets do not include user ratings, phone numbers, photos, or real-time restaurant hours. If you need a consumer business directory, keep a commercial Places API for that slice and use `texspace` for addresses, territories, and private site overlays.
- **Unstructured scraped web addresses (`MESSY STREETS`):** At `76.5%` (SQLite) / `74.1%` (TXG) GH6 on Paper Table 4 (1,000 verbatim web addresses), `texspace` leads open-source baselines (OpenCage `68.2%`, Pelias `67.8%`, Photon `62.8%`, Nominatim `55.6%`), while commercial APIs with proprietary messy-web corpora still lead (`81.0%–88.3%`).
- **Sparse open-data regions & unannotated Japanese Kanji:** All 128 shards include rooftop points (`450.7M` total), but regions with sparser upstream OSM/Overture/OpenAddresses coverage fall back to building-snapped or curved interpolation. Japanese Kanji without Kana or upstream `name:en` aliases still depend on upstream transliterations.

---

## Cost, Storage Rights & Privacy

| Dimension | `texspace` (Static `.txg`) | `texspace` (Self-Hosted) | Google Maps | HERE v7 | Mapbox v6 | Nominatim / Pelias |
|---|---|---|---|---|---|---|
| **1M lookups / mo** | **~$0.14** *(R2 storage, $0 egress)* | **~$30** *(1 VPS)* | $5,000 | $830 | $750–$5,000 | $150–$400 *(64–128 GB box)* |
| **10M lookups / mo** | **~$0.14–$14** *(R2 storage + Class B)* | **~$30–$60** | $50,000 | $8,300 | $7,500–$50,000 | $300–$1,200 |
| **Store coordinates permanently?** | **Yes** *(MIT + OSMF Guideline)* | **Yes** *(MIT + OSMF Guideline)* | Restricted (§3.2.3(a)) | Enterprise tier | Permanent tier only | Yes |
| **Customer PII sent to 3rd party** | **None** *(anonymous byte ranges)* | **None** *(your VPC)* | Logged per request | Logged per request | Logged per request | None |
| **Time to running planet** | **0 sec** *(point to URL)* | **~15 min** (`texspace pull`) | API key + billing | API key + billing | API key + billing | 18–72 hrs indexing |

*Under the official OpenStreetMap Foundation Geocoding Guideline, storing geocoded coordinates linked to your own records is a Collective Database / Produced Work and does not trigger ODbL share-alike obligations on your customer data. Standard attribution is required ([`ATTRIBUTION.md`](ATTRIBUTION.md)).*

---

## Quickstart

### 1. Browser, Edge Workers & Node.js (Zero Servers)

```bash
npm install texspace
```

```js
import { Texspace } from "texspace";

// Queries 450M global rooftops over HTTP 206 Partial Content Range requests (no backend server)
const geo = await Texspace.open("https://shards.texspace.dev/txg/v3");

const uk   = await geo.search("10 Dwoning Street, London"); // typo-tolerant
const ver  = await geo.verify("4865 Mission St Apt 4B 94112 Oakland");
const ac   = await geo.autocomplete("2750 Mid", { focus: [37.4419, -122.1430] });
const near = await geo.nearby("stations within 2km of 10 Downing Street, London");

// Parallel reverse + IANA timezone + spatial grids + custom polygon layers (TXGL)
const enr  = await geo.enrich(37.72047, -122.43765, {
  reverse: true,
  timezone: true,
  spatial: true,
  layers: ["layers/us_states.txg", "layers/world_countries.txg"],
});
```

Drop-in checkout form autofill (`<texspace-address-input>` / `<TexspaceAddressInput />`) or MapLibre GL JS control:

```html
<!-- Plain HTML / Shopify / Rails (auto-fills sibling <form> fields) -->
<script type="module" src="https://cdn.jsdelivr.net/npm/texspace/element.js"></script>
<texspace-address-input name="street" verify placeholder="Start typing your address..."></texspace-address-input>
```

```js
// MapLibre GL JS drop-in geocoder (see examples/maplibre-pmtiles/)
import { TexspaceControl } from "texspace/maplibre";
map.addControl(new TexspaceControl("https://shards.texspace.dev/txg/v3", { reverseOnClick: true }), "top-left");
```

### 2. CLI, Local HTTP Server, Bulk CSV & MCP

Install from crates.io or grab a binary from [GitHub Releases](https://github.com/nside/texspace/releases):

```bash
cargo install texspace
```

Query remote `.txg` archives immediately, or point `serve`, `batch`, and `mcp` at either a **9.2 GB local `.txg` directory** (`mmap`, `8.1 ms` p50, `510 QPS`) or **SQLite shards** (adds `3.54B` building footprints, `20.3M` parcels, GeoIP, and minutely OSM sync):

```bash
# Query global static archive over HTTP Range (zero download)
texspace txg --txg https://shards.texspace.dev/txg/v3 "4865 Mision St, San Francisco, CA 94112"

# Pack custom polygon layers (TXGL) or private site overlays (TXGO) into static files
texspace pack-layer -i zones.geojson --name delivery_zones -o delivery_zones.txg
texspace pack-overlay -i stores.csv --name stores -o stores.txg

# Serve Pelias-compatible HTTP API, bulk CSV, or 9-tool stdio MCP from local mmap .txg OR SQLite
texspace serve --db data/txg_planet --port 4000
texspace batch --db data/txg_planet --input addresses.csv --output geocoded.csv --threads 0
texspace mcp --db data/txg_planet

# Pull regional or full SQLite shards + sidecars, or compact offline mobile city packs
texspace pull --mobile world_base,sf_city --out data/mobile
texspace pull us_ca --with-buildings --with-parcels --with-geoip --with-tz --out data/us_ca
texspace pull planet --with-all --out data/planet
texspace update --db data/planet --check

# Pack SQLite shards into TXG v3 (Deflate for CDN, or lossless LZ4 repack for local NVMe mmap)
texspace pack-txg --from data/global -o data/txg_v3 --format v3 --codec deflate
texspace repack-txg -i data/txg_v3 -o data/txg_v3_lz4 --codec lz4
```

Example compact output (`texspace query --db data/us_ca "4865 Mission St Apt 4B, San Francisco, CA 94112" --compact`):

```json
{
  "label": "4865 Mission Street, San Francisco, 94112, California",
  "lat": 37.72047,
  "lon": -122.43765,
  "match_level": "rooftop",
  "housenumber": "4865",
  "unit": "Apt 4B",
  "confidence": 0.96,
  "conflicting_tokens": [],
  "ms": 3.15
}
```

### 3. Rust, Python, DuckDB SQL, Mobile & Docker

```rust
use texspace_engine::{QueryOptions, TexspaceEngine};

let engine = TexspaceEngine::open("data/global")?;
let resp = engine.query("10 Downing Street, London, SW1A 2AA", &QueryOptions::default())?;
let ip = engine.geoip("8.8.8.8")?;
let tz = engine.timezone(37.7749, -122.4194, None)?;
```

```python
from texspace import TexspaceEngine

with TexspaceEngine("data/global") as geo:  # accepts SQLite shard dirs or local .txg dirs
    print(geo.search("10 Downing Street, London, SW1A 2AA"))
    print(geo.reverse(-33.25232, 151.48382))
    print(geo.geoip("8.8.8.8"))
    print(geo.timezone(37.7749, -122.4194))
```

```sql
LOAD 'texspace.duckdb_extension';

SELECT id, g.label, g.lat, g.lon, g.match_level, g.confidence, g.apn
FROM (SELECT id, texspace_geocode('data/global', address) AS g FROM my_addresses);
```

```bash
# Auto-pick the nearest offline mobile pack (51 packs: world_base + 50 metros, iOS Swift & Android Kotlin)
texspace pull --mobile --near 37.7749,-122.4194 --out data/mobile

# Docker (multi-arch ghcr.io/nside/texspace)
docker run -p 4000:4000 -v texspace_data:/data -e TEXSPACE_PULL_PRESET=us_ca ghcr.io/nside/texspace
```

See [`duckdb/README.md`](duckdb/README.md) for all 6 vectorized SQL functions and [`mobile/README.md`](mobile/README.md) for iOS `XCFramework` and Android JNI setup.

---

## How It Works

Parse-first geocoders (`libpostal` / Pelias / Nominatim) guess `{housenumber, street, city, postcode}` roles before checking geography, so swapped fields, omitted commas, or a wrong city misroute the lookup. `texspace` implements TEXSPACE (*Robust Location Search from Text Queries*, Sengar et al., ACMGIS '07) by intersecting spatial footprints first:

```text
query
  -> normalize text, extract sub-premise/PO box, fast-path coords, DMS, S2, H3, Plus Codes
  -> router (router.txg / router.db): RoaringBitmap shard postings + global admin/landmark trigrams
  -> contiguous subsequence mapping + in-RAM S2 CellUnion DFS intersection
  -> focus-scoped lazy rescue (typos, phonetics, omitted suffixes, automatic non-Latin romanization)
  -> 4-tier address lookup: parcel polygon -> rooftop -> building-snapped -> curved interpolation
  -> depth-3 GBDT ranker + Platt confidence calibration
```

Two storage formats share the same query semantics and ranking model:

1. **Static `.txg` archives (`crates/txg`, [`TXG_SPEC.md`](TXG_SPEC.md)):** Hilbert-clustered immutable files (`router.txg` + 128 `shards/*.txg`, `9.17 GB` total in v2; `TXG v3` adds boot-resident router tables, bucketed `POST` pages, SoA columnar blocks, Hilbert `RGEO` 1-RTT reverse tiles, and optional LZ4 compression). Queried identically over **HTTP 206 Range** in browser/edge WASM (`394 KiB` brotli; `358 KiB` TXG-only) or over **local `mmap`** with a 16-shard lock-free `SharedBlockCache` (`8.1 ms` p50 / `510 QPS` on v2; `7.9 ms` p50 / `544 QPS` on v3 LZ4).
2. **Partitioned SQLite shards (`crates/index`, `crates/engine`):** 128 read-only mmap SQLite shards behind `router.db` (`38.6M` attributes), with optional `buildings.db` (`3.54B` footprints across `128/128` shards), `parcels.db` (`20.27M` cadastral polygons across `14` shards: `ca_bc`, 6 French Etalab shards, `us_az`, `us_ca`, `us_dc`, `us_hi`, `us_ny`, `us_pa`, `us_tx`), `geoip.db` (offline IPv4/IPv6 + ASN + optional origin-IP focus), `tz.db` (444 IANA polygons + TZif v2/v3 DST), and live hot-reloading `osm_delta.db` (`--osm-sync minute|hour|day`).

### Measured Footprint & Throughput

Measured across all 128 planet shards (`450.7M` rooftops, `77.2M` entities) and Apple Silicon / 8-vCPU NVMe hardware:

| Deployment | Disk (raw / compressed) | Min RAM | Latency / Throughput |
|---|---:|---:|---|
| **Browser / Edge WASM + CDN `.txg` v2** | `9.17 GB` on R2/S3 (`394 KiB` br WASM) | `0 MB` server | HTTP 206 Range (`v3`: `-37%` p50 / `-52%` p95 bytes; `1` RTT / `25.5 KB` reverse) |
| **Local `mmap` `.txg` (planet)** | `9.17 GB` (Deflate) / `~11.8 GB` (LZ4) | `~128 MB–4 GB` | `8.1 ms` p50 · `510 QPS` (`v3` LZ4: `7.9 ms` · `544 QPS` · `2.1 ms` warm reverse) |
| **Offline Mobile (`world_base` + city)** | `16–236 MB` / `4–58 MB` zstd | `~25 MB` RSS | 51 pre-built metro packs (iOS Swift / Android Kotlin) |
| **Single State / Metro SQLite (`us_ca`)** | `0.2–1.0 GB` | `256 MB` | `<5 ms` search on a laptop or small VPS |
| **Full Planet SQLite (core + router)** | `66.5 GB` / `23.1 GB` zstd | `4 GB` (`16 GB` rec.) | `~65 MB` idle heap · `18.4 ms` p50 search · `5.0 ms` p50 reverse (`3.3 m` med) |
| **Full Planet SQLite (`--with-all`)** | `291.4 GB` / `86.4 GB` zstd | `4 GB` (`16 GB` rec.) | `+3.54B` buildings, `20.27M` parcels, GeoIP (`0.015 ms`), TZ (`0.05 ms`) |

`texspace serve` exposes Pelias-compatible GeoJSON (`/v1/search`, `/v1/search/structured`, `/v1/verify`, `/v1/reverse`, `/v1/autocomplete`, `/v1/nearby`, `/v1/batch`, `/v1/geoip`, `/v1/timezone`), `?format=compact`, OpenAPI 3.1 (`/openapi.json`), `/llms.txt`, an embedded MapLibre demo at `/`, and `SIGHUP` + file-watch zero-downtime reloads.

---

## Documentation

Full guides and reference live at **[texspace.dev/docs](https://texspace.dev/docs)** (built from [`docs/`](docs/README.md)):

| Guide | Covers |
|---|---|
| **[5-Minute Quickstart](docs/quickstart.md)** | First browser, CLI, and self-hosted queries |
| **[Checkout & Address Verification](docs/use-cases/checkout-autocomplete.md)** | `<texspace-address-input>`, React wrapper, form autofill & deliverability |
| **[Store Locators & Nearby Search](docs/use-cases/store-locators.md)** | `mountGeoJSON`, `pack-overlay` (`TXGO`) & `"within Xkm of"` search |
| **[Interactive Maps](docs/use-cases/interactive-maps.md)** | `TexspaceControl` for MapLibre GL JS + click-to-reverse + PMTiles |
| **[Territory & Data Enrichment](docs/use-cases/territory-enrichment.md)** | `pack-layer` (`TXGL`) + parallel reverse, timezone & PIP joins |
| **[Batch CSV & Warehouse SQL](docs/use-cases/batch-and-analytics.md)** | Browser CSV, DuckDB SQL extension, Python & parallel CLI bulk geocoding |
| **[AI Agents & MCP](docs/use-cases/ai-agents-mcp.md)** | 9-tool pure-Rust stdio MCP server, `/llms.txt` & `?format=compact` |
| **[Offline Mobile & Air-Gapped](docs/use-cases/offline-mobile.md)** | 51 metro packs for iOS Swift, Android Kotlin & `.txw.zst` browser bundles |
| **[Migration, Comparisons & Trust](docs/guides/migrating-and-trust.md)** | Switching from Google/Mapbox/Pelias/Nominatim, ODbL/MIT legal FAQ & PII proof |
| **[Reference & Internals](docs/README.md)** | [JS/TS SDK](docs/reference/js-sdk.md) · [CLI](docs/reference/cli.md) · [HTTP API](docs/reference/http-api.md) · [Embedded SDKs](docs/reference/embedded-sdks.md) · [Architecture](docs/architecture.md) · [`TXG_SPEC.md`](TXG_SPEC.md) |

---

## Workspace Layout

| Crate / Dir | Role |
|---|---|
| [`crates/spatial`](crates/spatial) | S2 `CellUnion` footprints, galloping intersection, Hilbert key encoding, WKB/WKT codecs |
| [`crates/text`](crates/text) | Normalization, compact deterministic transliterator, non-Latin romanization, CJK/German tokenization, sub-premise/PO box parsing, Plus Codes, Double Metaphone, GBDT ranker |
| [`crates/txg`](crates/txg) | Static `.txg` v2/v3 (`TXR3`/`TXS3`) archive writer, Deflate + pure-Rust LZ4 codec & lossless repacker, Sans-I/O HTTP-Range + local `mmap` `TxgLocalEngine`, `TXGL` polygon layers, `TXGO` overlays, `tz.txg` |
| [`crates/wasm`](crates/wasm) | Pure-Rust WebAssembly engine (`TxgClient` HTTP-Range + optional `TexspaceWasm` offline `.txw.zst` bundles) |
| [`crates/ingest`](crates/ingest) | Importers for Overture Maps, OSM PBF, WOF, OpenAddresses, GeoNames, Wikidata, parcels, live OSM `.osc.gz` diff sync, and custom overlays |
| [`crates/index`](crates/index) | Partitioned SQLite builder, reader, `router.db`, `geoip.db`, `tz.db`, mobile pack extractor, TXG exporter, integrity audit |
| [`crates/engine`](crates/engine) | Thread-local mmap SQLite pool, TEXSPACE DFS, focus-scoped rescue, 4-tier address lookup, reverse/autocomplete/nearby/verify |
| [`crates/cli`](crates/cli) | `texspace` CLI, Axum HTTP server (`serve`), parallel `batch`, stdio `mcp` server, `pull`/`update`, TXG/layer/overlay packers |
| [`crates/ffi`](crates/ffi) | C ABI (`cdylib` + `staticlib`, SQLite + local `.txg`), Rayon batch helpers, Python ctypes bindings ([`python/texspace`](python/texspace)) |
| [`js/`](js) · [`duckdb/`](duckdb) · [`mobile/`](mobile) | Zero-dep npm package (`texspace`), native DuckDB SQL extension (6 functions), iOS Swift & Android Kotlin SDKs |

## Running Tests & Evaluations

```bash
# Offline unit, integration & property-fuzz tests across the workspace
cargo test --workspace --offline

# Verify local shard integrity
texspace audit --db data/global --check

# Regenerate the unified 8-suite scorecard (external competitor responses are locally cached)
python3 scripts/eval_scorecard.py
```

See [`ROADMAP.md`](ROADMAP.md) for completed milestones and upcoming work (72.9M commercial places `TXGP` sidecar, messy-web improvements, incremental `TXGD` CDN deltas, and sub-linear R-tree `TXGL v2`).

## License & Data Attribution

- **Source code:** [MIT License](LICENSE).
- **Pre-built archives & shards:** Compiled from open geospatial, cadastral, timezone, and IP datasets — Overture Maps Foundation (CDLA-Permissive-2.0 / ODbL-1.0), OpenStreetMap contributors (ODbL-1.0), Wikidata (CC0), US National Address Database (Public Domain), Who's On First (CC0), Cadastre de France / Etalab (Licence Ouverte 2.0), TxGIO StratMap, NYC MapPLUTO, Open Data DC, City of Vancouver Open Data (OGL-Vancouver), DB-IP City Lite (CC-BY-4.0), IPtoASN (PDDL-1.0), timezone-boundary-builder (ODbL-1.0), and IANA TZDB (Public Domain). See [`ATTRIBUTION.md`](ATTRIBUTION.md).
