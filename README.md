# texspace

**Spatial-first global geocoding from static `.txg` files.**

Forward search, reverse geocoding, autocomplete, address verification, offline IANA timezones, and custom point-in-polygon joins across **450.7M global rooftops** and **77.2M entities** — queried directly from S3/R2 over HTTP `206 Range` requests (`434 KiB` brotli WASM) or memory-mapped on local disk (`10.7 ms` p50 Deflate / `7.9 ms` LZ4, `544 QPS`, **`96.4%` Top-1**, **`78.4%` GH6 MESSY STREETS**, **`58.3%` Nearby Recall@15**). MIT license, `$0` per request, no Postgres, no Elasticsearch, no `libpostal`.

- **Site & Docs:** [texspace.dev](https://texspace.dev) · [texspace.dev/docs](https://texspace.dev/docs) · In-repo: [`docs/README.md`](docs/README.md)
- **Live Browser Prototypes (0 servers):** [Checkout UI](https://texspace.dev/checkout) · [Store Locator](https://texspace.dev/locator) · [MapLibre](https://nside.github.io/texspace/) · [Territory Enrich](https://texspace.dev/enrich) · [Private Batch CSV](https://texspace.dev/batch) · [AI Agents / MCP](https://texspace.dev/agents) · [100% Offline](https://texspace.dev/offline)
- **Packages:** [`npm install texspace`](https://www.npmjs.com/package/texspace) · [`cargo install texspace`](https://crates.io/crates/texspace) · [GitHub Releases](https://github.com/nside/texspace/releases)

### Why Spatial-First (TEXSPACE) Beats Parse-First

Traditional open-source geocoders (`libpostal` / Pelias / Nominatim) run an NLP parser to guess `{housenumber, street, city, postcode}` before checking geography — so a wrong city, swapped field, or scraped web string misroutes the lookup. `texspace` implements **TEXSPACE** (*Robust Location Search from Text Queries*, Sengar et al., ACMGIS '07): **intersect S2 spatial footprints first, verify physical containment, then rank**.

- **Pack-time aliasing & collinear corridors:** Route codes, transit synonyms, directional/ordinal aliases, and collinear corridors are pre-indexed into `.txg` v3 `ATTR` postings once at pack time — zero language-specific query-time word lists.
- **Explicit conflict proofs:** Querying `4865 Mission St 94112 Oakland` intersects `Mission St` ∩ `94112` on San Francisco parcel `6272-015B` and explicitly returns `conflicting_tokens: ["oakland"]`.
- **Unified Section 5.5 focus-scoped expansion:** When exact spatial intersections narrow a query to a compact focus, one language-agnostic Hilbert scan recovers surname-only streets (`Via Mattei` → `Via Enrico Mattei`), initials, typos, and local POIs without trigram servers.

| | Verified Fact |
|---|---|
| **Accuracy (440-query 9-country civic holdout)** | **96.4%** Top-1 / **96.8%** Top-3 (`14.0 m` med, `96.7 m` P90, `177.1 m` P95, ECE `0.023`) vs. ArcGIS `95.0%`, Google `93.6%` (`p = 0.0118*`), HERE `90.9%`, Mapbox `87.5%`, Pelias `76.6%` |
| **Messy Web Addresses (MESSY STREETS Gold)** | **78.4% ±3.1** GH6 / **96.2%** GH4 (`33.1 m` med) — **#1 open-source** ahead of `open-geocode` (`78.0%` / `93.9%`), OpenCage (`68.2%`), Pelias (`67.8%`), Photon (`62.8%`), Nominatim (`55.6%`) |
| **Footprint & Speed** | 128 static `.txg` v3 shards (`14.6 GB` Deflate with 1-RTT Hilbert `RGEO` reverse & `POIS` blocks, `~$0.22/mo` on R2; `9.2 GB` in v2); **`10.7 ms`** p50 local mmap (`7.9 ms` / `544 QPS` LZ4); `434 KiB` brotli WASM |
| **Data Rights & Privacy** | **MIT** code + **OSMF Geocoding Guideline** (permanent coordinate storage allowed); in browser `.txg` mode, queries stay in local WASM RAM (only anonymous HTTP 206 byte ranges leave the client) |
| **Honest Limits** | Long-tail commercial storefronts (`na_commercial_venues`: `15.8%` vs. Google `57.9%`) and heavily corrupted web crawls (`MESSY STREETS`: `78.4%` vs. Google `88.3%`) still favor commercial Places/web corpora |

---

## Benchmarks

Every number below is reproducible locally from [`eval/`](eval/) (`python3 scripts/eval_scorecard.py`). Full methodology, per-country slices, and statistical tests live in [`eval/COMPETITOR_SCORECARD.md`](eval/COMPETITOR_SCORECARD.md).

### Blind Global Civic Addresses (440 queries, 9 countries, 5 continents)

Sourced strictly from independent municipal and national open-data portals (`eval/third_party_global_holdout.json`) — zero records sampled from Overture, OSM, or OpenAddresses, and zero country bias.

| Engine | Cost / 1M | Top-1 | Top-3 | Median err | ≤10 m | ECE (↓) | p50 latency |
|---|---:|---:|---:|---:|---:|---:|---:|
| **`texspace` (`.txg` v3)** | **$0** | **96.4%** | **96.8%** | **14.0 m** | **44.8%** | **0.023** | **`10.7 ms`** *(local mmap)* |
| ArcGIS World | $40–$500 | 95.0% | 96.8% | 12.0 m | 47.7% | 0.040 | `269.2 ms` |
| Google Maps | $5,000 | 93.6% | 93.9% | 20.9 m | 30.0% | 0.078 | `170.7 ms` |
| HERE v7 | $830 | 90.9% | 91.1% | 14.6 m | 43.0% | 0.050 | `173.3 ms` |
| Mapbox v6 | $750–$5,000 | 87.5% | 90.0% | 19.6 m | 37.5% | 0.262 | `206.0 ms` |
| Pelias / Geocode Earth | $500–$1,000 | 76.6% | 77.0% | 23.4 m | 35.0% | 0.143 | `258.2 ms` |
| Photon (OSM) | Self-hosted | 63.2% | 66.6% | 27.1 m | 22.5% | — | `813.5 ms` |

*Exact McNemar tests vs. `texspace` (`.txg` v3): ArcGIS `p = 0.21` (`11` vs `5`), Google `p = 0.0118 *` (`16` vs `4`, statistically significant), HERE `p = 1.9e-5` (`28` vs `4`), Mapbox `p = 8.7e-10` (`42` vs `3`), Pelias `p = 2.7e-23` (`90` vs `3`), Photon `p = 2.0e-39` (`150` vs `4`). Over HTTP Range, TXG v3 cuts traffic by `-37%` p50 / `-52%` p95 bytes vs. v2 and resolves reverse lookups in `1` RTT / `25.5 KB` p50 (`3.1 m` median across 120 global points).*

### Full 8-Suite Summary

| Suite | `texspace` (`.txg` v3) | Google | ArcGIS | HERE v7 | Mapbox v6 | Pelias |
|---|---:|---:|---:|---:|---:|---:|
| **Global Blind Holdout** (440 mixed, Top-1 / FPR ↓) | **97.5%** / `0.0%` | 92.5% / `0.0%` | 91.6% / `30.0%` | 84.3% / `0.0%` | 85.9% / `6.7%` | — |
| **MESSY STREETS Gold** (1,000 web, GH6 ±0.6 km) | **78.4%** *(96.2% GH4)* | 88.3% | 85.3% | 85.1% | 81.0% | 67.8% |
| **Non-Address Holdout** (319, Top-1 / ECE ↓) | **77.7%** / `0.091` | 85.3% / `0.273` | 77.4% / `0.199` | 66.8% / `0.214` | 33.2% / `0.199` | 60.2% / `0.308` |
| **Global Reverse** (120 pts, ≤150 m / med ↓) | **99.2%** / `3.1 m` | 100.0% / `10.0 m` | 100.0% / `4.7 m` | 100.0% / `4.6 m` | 99.2% / `10.3 m` | 99.2% / `2.6 m` |
| **Focused Autocomplete** (8c / 12c, Top-5) | **93.0%** / **96.5%** | — | 21.1% / 57.9% | 91.2% / 96.5% | 73.7% / 68.4% | 91.2% / 93.0% |
| **Unfocused Autocomplete** (12c, Top-5) | **59.6%** | — | 33.3% | 57.9% | 40.4% | 52.6% |
| **Viewport-Focused Local** (84 cases, Top-1) | **94.0%** | 63.1% | 95.2% | 86.9% | 60.7% | — |
| **Nearby Search** (18 cases, Radius / Cat / R@15) | `100%` / `94.1%` / **`58.3%`** | — | `100%` / `100%` / `24.5%` | `100%` / `98.8%` / `27.9%` | `95.8%` / `100%` / `2.9%` | `84.3%` / `100%` / `33.3%` |

Private `TXGO` overlay fusion hits **100.0% recall (40/40)** with `0` radius violations and `0` distance-order violations. Offline timezone (`tz.txg`) and spatial `enrich` achieve **100.0%** parity (`114/114`), **100.0%** `zoneinfo` winter+summer DST match (`228/228`), and **100.0%** `world_countries` (`109/109`) / `us_states` (`27/27`) / ocean (`5/5`) PIP accuracy.

### Where `texspace` does not win

- **Long-tail commercial venues & business directories:** On the `na_commercial_venues` slice, `texspace` scores `15.8%` vs. Google `57.9%` and HERE `47.4%`. Open datasets do not include user ratings, phone numbers, photos, or real-time restaurant hours. If you need a consumer business directory, keep a commercial Places API for that slice and use `texspace` for addresses, territories, and private site overlays.
- **Unstructured scraped web addresses (`MESSY STREETS`):** At `78.4%` GH6 / `96.2%` GH4 on Paper Table 4 (`78.1%` GH6 across all 10,000 Gold queries), `texspace` leads all open-source geocoders (`open-geocode` `78.0%` / `93.9%`, OpenCage `68.2%`, Pelias `67.8%`, Photon `62.8%`, Nominatim `55.6%`), while commercial APIs with proprietary messy-web corpora still lead (`81.0%–88.3%`).
- **Sparse open-data regions & unannotated Japanese Kanji:** All 128 shards include rooftop points (`450.7M` total), but regions with sparser upstream OSM/Overture/OpenAddresses coverage fall back to curved street interpolation. Japanese Kanji without Kana or upstream `name:en` aliases still depend on upstream transliterations.

---

## Cost, Storage Rights & Privacy

| Dimension | `texspace` (Static `.txg` v3) | `texspace` (Local `mmap`) | Google Maps | HERE v7 | Mapbox v6 | Nominatim / Pelias |
|---|---|---|---|---|---|---|
| **1M lookups / mo** | **~$0.21** *(R2 storage, $0 egress)* | **~$30** *(1 VPS)* | $5,000 | $830 | $750–$5,000 | $150–$400 *(64–128 GB box)* |
| **10M lookups / mo** | **~$0.21–$14** *(R2 storage + Class B)* | **~$30–$60** | $50,000 | $8,300 | $7,500–$50,000 | $300–$1,200 |
| **Store coordinates permanently?** | **Yes** *(MIT + OSMF Guideline)* | **Yes** *(MIT + OSMF Guideline)* | Restricted (§3.2.3(a)) | Enterprise tier | Permanent tier only | Yes |
| **Customer PII sent to 3rd party** | **None** *(anonymous byte ranges)* | **None** *(your VPC)* | Logged per request | Logged per request | Logged per request | None |
| **Time to running planet** | **0 sec** *(point to URL)* | **~5 min** *(sync `.txg` shards)* | API key + billing | API key + billing | API key + billing | 18–72 hrs indexing |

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

Self-hosting shards on Cloudflare R2? Deploy the included per-range edge caching Worker in [`deploy/cf-shards-worker/`](deploy/cf-shards-worker/README.md) so Cloudflare caches individual `206` byte ranges directly (avoiding R2 custom-domain whole-file cache stalls and the `512 MB` edge object limit).

### 2. CLI, Local HTTP Server, Bulk CSV & MCP

Install from crates.io or grab a binary from [GitHub Releases](https://github.com/nside/texspace/releases):

```bash
cargo install texspace
```

Query remote `.txg` v3 archives immediately with zero download, or point `serve`, `batch`, and `mcp` at a local `.txg` v3 directory (`mmap`, `11.0 ms` p50 Deflate / `7.9 ms` LZ4, `544 QPS`):

```bash
# Query global static archive over HTTP Range (zero download)
texspace txg --txg https://shards.texspace.dev/txg/v3 "4865 Mision St, San Francisco, CA 94112"

# Pack custom polygon layers (TXGL) or private site overlays (TXGO) into static files
texspace pack-layer -i zones.geojson --name delivery_zones -o delivery_zones.txg
texspace pack-overlay -i stores.csv --name stores -o stores.txg

# Serve Pelias-compatible HTTP API, bulk CSV, or 9-tool stdio MCP from local mmap .txg v3
texspace serve --db data/txg_planet_v3 --port 4000
texspace batch --db data/txg_planet_v3 --input addresses.csv --output geocoded.csv --threads 0
texspace mcp --db data/txg_planet_v3

# Lossless LZ4 repack for maximum local NVMe mmap throughput (~7.9 ms p50 / 544 QPS)
texspace repack-txg -i data/txg_planet_v3 -o data/txg_planet_v3_lz4 --codec lz4

# Pull compact offline mobile city packs (51 packs: world_base + 50 global metros)
texspace pull --mobile world_base,sf_city --out data/mobile
```

Example compact output (`texspace txg --txg data/txg_planet_v3 "4865 Mission St Apt 4B, San Francisco, CA 94112"`):

```json
{
  "label": "4865 Mission Street, San Francisco, 94112, California",
  "lat": 37.72047,
  "lon": -122.43765,
  "match_level": "parcel",
  "housenumber": "4865",
  "unit": "Apt 4B",
  "confidence": 0.96,
  "conflicting_tokens": [],
  "ms": 3.1
}
```

### 3. Rust, Python, DuckDB SQL, Mobile & Docker

```rust
use texspace_txg::{TxgLocalEngine, TxgQueryOptions};

let engine = TxgLocalEngine::open("data/txg_planet_v3")?;
let resp = engine.search("10 Downing Street, London, SW1A 2AA", &TxgQueryOptions::default())?;
let rev  = engine.reverse(51.503396, -0.127640, 3)?;
let tz   = engine.timezone(37.7749, -122.4194, None)?;
```

```python
from texspace import TexspaceEngine

with TexspaceEngine("data/txg_planet_v3") as geo:
    print(geo.search("10 Downing Street, London, SW1A 2AA"))
    print(geo.reverse(-33.25232, 151.48382))
    print(geo.timezone(37.7749, -122.4194))
```

```sql
LOAD 'texspace.duckdb_extension';

SELECT id, g.label, g.lat, g.lon, g.match_level, g.confidence, g.apn
FROM (SELECT id, texspace_geocode('data/txg_planet_v3', address) AS g FROM my_addresses);
```

```bash
# Auto-pick the nearest offline mobile pack (iOS Swift & Android Kotlin)
texspace pull --mobile --near 37.7749,-122.4194 --out data/mobile

# Docker (multi-arch ghcr.io/nside/texspace)
docker run -p 4000:4000 -v texspace_data:/data ghcr.io/nside/texspace serve --db /data/txg_planet_v3 --port 4000
```

See [`duckdb/README.md`](duckdb/README.md) for all 6 vectorized SQL functions and [`mobile/README.md`](mobile/README.md) for iOS `XCFramework` and Android JNI setup.

---

## How It Works

Parse-first geocoders (`libpostal` / Pelias / Nominatim) guess `{housenumber, street, city, postcode}` roles before checking geography, so swapped fields, omitted commas, or a wrong city misroute the lookup. `texspace` implements TEXSPACE (*Robust Location Search from Text Queries*, Sengar et al., ACMGIS '07) by intersecting spatial footprints first:

```text
query
  -> normalize text, extract sub-premise/PO box, fast-path coords, DMS, S2, H3, Plus Codes
  -> router (router.txg TXR3): boot-resident postal prefixes + top admins + RoaringBitmap shard postings
  -> contiguous subsequence mapping + in-RAM S2 CellUnion DFS intersection (pack-time aliases, routes & collinear corridors)
  -> unified language-agnostic Section 5.5 focus-scoped Hilbert expansion (surname-only streets, typos & local POIs)
  -> pooled rooftop/parcel lookup -> curved polyline interpolation with setback & locality containment
  -> depth-3 GBDT ranker + Platt confidence calibration + explicit conflicting_tokens
```

All deployments run the same static **`.txg` v3 (`TXR3` / `TXS3`)** archive format ([`TXG_SPEC.md`](TXG_SPEC.md)): Hilbert-clustered immutable columnar files (`router.txg` + 128 `shards/*.txg` + `tz.txg` + `layers/*.txg`) with boot-resident router tables, pack-time alias/corridor enrichment, bucketed `POST` pages, SoA entity/address blocks, 1-RTT Hilbert `RGEO` reverse tiles, dedicated `POIS` spatial blocks, and Deflate (CDN) or lossless LZ4 (local NVMe `mmap`) block compression.

### Measured Footprint & Throughput

Measured across all 128 planet shards (`450.7M` rooftops, `77.2M` entities) on Apple Silicon / 8-vCPU NVMe hardware:

| Deployment | Storage | Server RAM | Latency / Throughput |
|---|---:|---:|---|
| **Browser / Edge WASM + CDN `.txg` v3** | `14.6 GB` on R2/S3 (`434 KiB` br WASM) | `0 MB` | HTTP 206 Range (`-37%` p50 / `-52%` p95 bytes vs. v2; `1` RTT / `25.5 KB` reverse; `58.3%` Nearby R@15) |
| **Local `mmap` `.txg` v3 (Deflate)** | `14.6 GB` | `~128 MB–4 GB` | `10.7 ms` p50 search · `3.1 m` reverse median · zero DB servers |
| **Local `mmap` `.txg` v3 (LZ4 repack)** | `~17.5 GB` | `~128 MB–4 GB` | `7.9 ms` p50 search · `544 QPS` batch · `2.1 ms` warm reverse |
| **Single Region `.txg` v3 (e.g. `us_ca`)** | `~290 MB` | `~64 MB` | `<5 ms` search on a laptop or small VPS |
| **Offline Mobile (`world_base` + metro)** | `16–236 MB` (`4–58 MB` zstd) | `~25 MB` RSS | 51 pre-built metro packs (iOS Swift / Android Kotlin) |

`texspace serve` exposes Pelias-compatible GeoJSON (`/v1/search`, `/v1/search/structured`, `/v1/verify`, `/v1/reverse`, `/v1/autocomplete`, `/v1/nearby`, `/v1/batch`, `/v1/timezone`), `?format=compact`, OpenAPI 3.1 (`/openapi.json`), `/llms.txt`, an embedded MapLibre demo at `/`, and `SIGHUP` + file-watch zero-downtime reloads.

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
| [`crates/txg`](crates/txg) | Static `.txg` v3 (`TXR3`/`TXS3`) archive writer, Deflate + pure-Rust LZ4 codec & lossless repacker, Sans-I/O HTTP-Range + local `mmap` `TxgLocalEngine`, `TXGL` polygon layers, `TXGO` overlays, `tz.txg` |
| [`crates/wasm`](crates/wasm) | Pure-Rust WebAssembly engine (`TxgClient` HTTP-Range + optional `TexspaceWasm` offline `.txw.zst` bundles) |
| [`crates/ingest`](crates/ingest) | Offline data-pipeline importers for Overture Maps, OSM PBF, WOF, OpenAddresses, GeoNames, Wikidata, parcels, and custom overlays |
| [`crates/cli`](crates/cli) | `texspace` CLI, Axum HTTP server (`serve`), parallel `batch`, stdio `mcp` server, `pull`/`update`, TXG/layer/overlay packers |
| [`crates/ffi`](crates/ffi) | C ABI (`cdylib` + `staticlib`), Rayon batch helpers, Python ctypes bindings ([`python/texspace`](python/texspace)) |
| [`js/`](js) · [`duckdb/`](duckdb) · [`mobile/`](mobile) | Zero-dep npm package (`texspace`), native DuckDB SQL extension (6 functions), iOS Swift & Android Kotlin SDKs |
| [`deploy/cf-shards-worker/`](deploy/cf-shards-worker) | Cloudflare R2 per-range edge caching Worker for fast `HTTP 206` static `.txg` hosting |

## Running Tests & Evaluations

```bash
# Offline unit, integration & property-fuzz tests across the workspace
cargo test --workspace --offline

# JS/WASM SDK integration suite (22 checks over HTTP 206 Range + offline TXW)
cd js && node test.mjs

# Regenerate the unified 8-suite scorecard (external competitor responses are locally cached)
python3 scripts/eval_scorecard.py
```

See [`ROADMAP.md`](ROADMAP.md) for completed milestones and upcoming work (72.9M commercial places `TXGP` sidecar, messy-web improvements, incremental `TXGD` CDN deltas, and sub-linear R-tree `TXGL v2`).

## License & Data Attribution

- **Source code:** [MIT License](LICENSE).
- **Pre-built archives & shards:** Compiled from open geospatial, cadastral, and timezone datasets — Overture Maps Foundation (CDLA-Permissive-2.0 / ODbL-1.0), OpenStreetMap contributors (ODbL-1.0), Wikidata (CC0), US National Address Database (Public Domain), Who's On First (CC0), Cadastre de France / Etalab (Licence Ouverte 2.0), TxGIO StratMap, NYC MapPLUTO, Open Data DC, City of Vancouver Open Data (OGL-Vancouver), timezone-boundary-builder (ODbL-1.0), and IANA TZDB (Public Domain). See [`ATTRIBUTION.md`](ATTRIBUTION.md).
