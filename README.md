# texspace

**Serverless planet-scale geocoding.** Query 450M global rooftops directly from **9.2 GB of static files** — in the browser, at the edge (Cloudflare Workers), offline on iOS/Android, or locally in Rust, JavaScript/TypeScript, Python, and DuckDB — with no servers, no Elasticsearch or PostgreSQL, no `libpostal`, and zero per-request fees.

Implements TEXSPACE (*Robust Location Search from Text Queries*, Sengar et al., ACMGIS '07) over Hilbert-clustered `.txg` HTTP Range archives ([`TXG_SPEC.md`](TXG_SPEC.md)) and memory-mapped SQLite shards with S2 cell geometry, built from OpenStreetMap, Overture Maps, OpenAddresses, Wikidata (CC0), and public cadastre parcels.

- **Developer Documentation & Interactive Sandboxes:** [texspace.dev/docs](https://texspace.dev/docs) · In-repo docs: [`docs/README.md`](docs/README.md)
- **Live Working Prototypes (0 servers):** [Checkout UI](https://texspace.dev/checkout) · [Store Locator](https://texspace.dev/locator) · [MapLibre](https://nside.github.io/texspace/) · [Territory Enrich](https://texspace.dev/enrich) · [Private Batch CSV](https://texspace.dev/batch) · [AI Agents / MCP](https://texspace.dev/agents) · [100% Offline](https://texspace.dev/offline)
- **Packages & Releases:** [npmjs.com/package/texspace](https://www.npmjs.com/package/texspace) (`npm install texspace`) · [crates.io/crates/texspace](https://crates.io/crates/texspace) · [GitHub Releases](https://github.com/nside/texspace/releases)

## Quickstart (Serverless — Zero Servers, Zero Download)

```bash
npm install texspace
```

```js
import { Texspace } from "texspace";

// Queries 450M global rooftops over HTTP 206 Partial Content Range requests (no backend server)
const geo = await Texspace.open("https://shards.texspace.dev/txg/v2");

const uk   = await geo.search("10 Dwoning Street, London"); // typo-tolerant!
const ver  = await geo.verify("4865 Mission St Apt 4B 94112 Oakland");
const ac   = await geo.autocomplete("2750 Mid", { focus: [37.4419, -122.1430] });
const near = await geo.nearby("stations within 2km of 10 Downing Street, London");

// Parallel reverse + IANA timezone + custom static polygon layers (TXGL) in one call
const enr  = await geo.enrich(37.72047, -122.43765, {
  reverse: true,
  timezone: true,
  spatial: true,
  layers: ["layers/us_states.txg", "layers/world_countries.txg"],
});
```

Or drop a zero-API-fee checkout input (`<texspace-address-input>` / `<TexspaceAddressInput />`) or **MapLibre GL + PMTiles** control onto any page:

```html
<!-- Plain HTML / Shopify / Rails (auto-fills sibling <form> fields + GeoIP proximity) -->
<script type="module" src="https://cdn.jsdelivr.net/npm/texspace/element.js"></script>
<texspace-address-input name="street" verify placeholder="Start typing your address..."></texspace-address-input>
```

```js
// MapLibre GL JS drop-in geocoder (see examples/maplibre-pmtiles/)
import { TexspaceControl } from "texspace/maplibre";
map.addControl(new TexspaceControl("https://shards.texspace.dev/txg/v2", { reverseOnClick: true }), "top-left");
```

Or query, pack custom polygon layers (`TXGL`), or pack private overlays (`TXGO`) from the Rust CLI:

```bash
texspace txg --txg https://shards.texspace.dev/txg/v2 "4865 Mision St, San Francisco, CA 94112"
texspace pack-layer -i zones.geojson --name delivery_zones -o delivery_zones.txg
texspace pack-overlay -i stores.csv --name stores -o stores.txg
```

> **Verified Serverless Benchmarks (9.2 GB `.txg` v2, 0 servers):** **94.5% Top-1 / 95.9% Top-3** (`15.6 m` median, `0.0%` misses, p50 `255 KB` / `4 RTTs` warm) on the strictly blind 440-query 5-continent third-party civic holdout (vs. Google Maps `93.6%`, HERE v7 `90.9%`, Mapbox `87.5%`, Pelias `76.6%`, Photon `63.2%`), **96.5%** focused / **57.9%** unfocused 12-char autocomplete (tying HERE v7 at `10.6 ms` p50), and **72.3% GH6** on MESSY STREETS Table 4 — see [`eval/COMPETITOR_SCORECARD.md`](eval/COMPETITOR_SCORECARD.md).

## Developer Documentation

Full interactive docs & live sandboxes live at **[texspace.dev/docs](https://texspace.dev/docs)** (built directly from [`docs/`](docs/README.md)):

| Product Use Case / Guide | Covers |
|---|---|
| **[Checkout & Address Verification](docs/use-cases/checkout-autocomplete.md)** | `<texspace-address-input>`, `<TexspaceAddressInput />`, form autofill, GeoIP bias & deliverability checks |
| **[Store Locators & Nearby Search](docs/use-cases/store-locators.md)** | Mount your own locations (`mountGeoJSON`, `pack-overlay`) + natural-language `"within Xkm of"` search |
| **[Interactive Maps & Search](docs/use-cases/interactive-maps.md)** | Drop-in `TexspaceControl` for MapLibre GL JS + click-to-reverse + PMTiles |
| **[Territory & Data Enrichment](docs/use-cases/territory-enrichment.md)** | Pack custom GeoJSON boundaries (`pack-layer`) + parallel reverse, timezone & point-in-polygon joins |
| **[Private Batch CSV & Warehouse SQL](docs/use-cases/batch-and-analytics.md)** | Client-side browser CSV, DuckDB native SQL extension, Python & CLI bulk geocoding |
| **[AI Agents & MCP Tools](docs/use-cases/ai-agents-mcp.md)** | Local pure-Rust MCP server (9 tools for Claude/Cursor), `/llms.txt` & `?format=compact` |
| **[Offline Mobile & Air-Gapped Apps](docs/use-cases/offline-mobile.md)** | 51 global metro packs for iOS Swift, Android Kotlin & `.txw.zst` browser bundles |
| **[5-Minute Quickstart](docs/quickstart.md)** & **[Guides](docs/README.md)** | [Migration, Comparisons & Security/Licensing](docs/guides/migrating-and-trust.md) · [Address Search & Typos](docs/guides/address-search-and-typos.md) · [Coordinates & Spatial Grids](docs/guides/coordinates-and-grids.md) · [Hosting & Self-Hosting](docs/guides/deployment-and-self-hosting.md) |
| **[Technical Reference](docs/README.md)** | [JS/TS SDK](docs/reference/js-sdk.md) · [CLI](docs/reference/cli.md) · [HTTP REST API](docs/reference/http-api.md) · [Embedded SDKs](docs/reference/embedded-sdks.md) |
| **[Architecture](docs/architecture.md) & [`TXG_SPEC.md`](TXG_SPEC.md)** | Spatial-first S2 intersection, fuzzy typo rescue, Hilbert clustering & binary wire formats |

## Quickstart (Self-Hosted & Offline Mobile)

Install the CLI from crates.io (or grab a pre-built binary from [GitHub Releases](https://github.com/nside/texspace/releases)):

```bash
cargo install texspace
```

Pull either compact mobile city packs (`5–44 MB` compressed) or full server shards from `shards.texspace.dev`:

```bash
# Compact offline mobile packs (world base + one city, ~37 MB total)
texspace pull --mobile world_base,sf_city --out data/mobile
texspace query --db data/mobile "4865 Mission St Apt 4B, San Francisco, CA 94112" --compact

# Or pull a regional server shard (e.g. California + buildings + parcels + GeoIP + timezone)
texspace pull us_ca --with-buildings --with-parcels --with-geoip --with-tz --out data/us_ca
texspace query --db data/us_ca "4865 Mission St Apt 4B, San Francisco, CA 94112" --compact

# Or pull the full 128-shard planet with all optional sidecars (buildings, parcels, GeoIP, timezone)
texspace pull planet --with-all --out data/planet

# Incrementally update any existing data directory (SHA-256 diff + atomic swap)
texspace update --db data/planet --check
texspace update --db data/planet --prune-delta
```

Example output:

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

## How it works

Parse-first geocoders (`libpostal` / Pelias / Nominatim) label tokens into `{housenumber, street, city, postcode}` before checking geography, so swapped fields or a wrong city can misroute the lookup. `texspace` intersects spatial footprints first:

```text
query
  -> normalize text, extract sub-premise/PO box, fast-path coords & Plus Codes
  -> router.db: RoaringBitmap shard postings + global admin/landmark trigrams
  -> per-shard subsequence mapping + in-RAM S2 CellUnion DFS intersection
  -> 4-tier address lookup: parcel -> rooftop -> building-snapped -> interpolated
  -> GBDT ranker + Platt confidence calibration
```

1. **Spatial footprints (`crates/spatial`):** Entities and normalized attributes are stored as S2 `CellUnion` coverings in SQLite `WITHOUT ROWID` tables using sign-bit-flipped Hilbert keys for B-tree range scans.
2. **Sharding & routing (`crates/index`, `crates/engine/src/router.rs`):** The global index is split across 128 read-only mmap SQLite shards (`core.db`, optional `parcels.db` and `buildings.db` sidecars) behind a `2.82 GB` `router.db` (`38.5M` attributes, `20.2M` APNs, `3.8M` admin places), plus optional sibling `geoip.db` (offline IPv4/IPv6 + ASN), `tz.db` (offline IANA timezone polygons + embedded TZif v2/v3 DST rules), and live `osm_delta.db` (atomic hot-reloading OSM diffs with tombstone suppression). Mobile packs skip `router.db` and auto-mount loose `*.db` files in `multi_pack` mode.
3. **Subsequence search, romanization & lazy rescue (`crates/text/src/romanize.rs`, `crates/engine/src/subsequence.rs`, `resolve.rs`, `rescue.rs`):** Contiguous query token spans (`u64` bitmasks) are looked up exact-first, intersected via bounded galloping S2 union in RAM, and lazily expanded inside spatial focuses for typos, omitted suffixes/given names, Double Metaphone phonetic variants, and automatic non-Latin romanization (Chinese Pinyin, Japanese Hepburn Kana, Korean Hangul, Cyrillic, Greek, Hebrew, Arabic, Thai).
4. **Address resolution & conflation (`crates/index/src/reader.rs`, `crates/engine/src/router.rs`):** Resolves house numbers in order: parcel polygon, exact rooftop point, building-snapped interpolation (using S2-L16 building footprints), then curved polyline interpolation — with locality-polygon containment guards, coincident alias-street fallback, and deterministic multi-source conflation promoting overlapping rooftop hits to authoritative Tier-1 parcel polygons.

## Resource usage

Measured on a single Hetzner CPX42 (8 vCPU, 16 GB RAM, NVMe) hosting all 128 planet shards (`450.3M` rooftops, `74.8M` entities) + `parcels.db` + `buildings.db` + `geoip.db` + `tz.db`, and on Apple Silicon for mobile packs:

| Scope | Packs / Shards | Min RAM | Disk (raw / zstd) | Notes |
|---|---:|---:|---:|---|
| Mobile (`world_base` + city) | 1–5 packs | ~10 MB dirty (~25 MB RSS) | 16–236 MB / 4–58 MB per metro | iOS Swift & Android Kotlin SDKs (`mobile/`) |
| State / Metro (`us_ca`, `gb_lon`) | 1 shard | 256 MB | 0.2–1.0 GB | Single laptop or small VPS |
| Continent (`us` or `eu`) | 30–52 shards | 2 GB | 25–35 GB | 4 vCPU NVMe VPS |
| Full planet (core + router) | 128 shards + `router.db` | 4 GB (16 GB rec.) | 66.5 GB / 23.1 GB | ~65 MB idle heap; OS page cache handles hot pages |
| Full planet (`--with-all`) | +128 buildings (`3.54B`), 14 parcels, GeoIP, TZ | 4 GB (16 GB rec.) | 291.1 GB / 86.4 GB | 128/128 building sidecars, `20.94M` parcel polygons, GeoIP & IANA TZ |

On the 8-vCPU full-planet box, `/v1/geoip` runs at `~0.02 ms` (15–40 µs), `/v1/timezone` `<0.3 ms`, `/v1/reverse` around `1.3–1.9 ms` p50, `/v1/autocomplete` `3.5–4.9 ms` p50, `/v1/search` `21–24 ms` p50, and parallel `/v1/batch` ~111 queries/sec.

## Interfaces

### CLI & HTTP server

```bash
texspace query --db data/global "10 Downing Street, London, SW1A 2AA"
texspace structured --db data/global --housenumber 4865 --street "Mission St" --postalcode 94112
texspace reverse --db data/global --lat -33.25232 --lon 151.48382
texspace autocomplete --db data/global "4865 Miss" --focus-lat 37.72 --focus-lon -122.44
texspace nearby --db data/global "hospitals within 3km of SFO"
texspace geoip --db data/global 8.8.8.8 2606:4700:4700::1111
texspace timezone --db data/global --lat 37.7749 --lon -122.4194
texspace pull --list
texspace update --db data/global --check
texspace update --db data/global --prune-delta
texspace sync-osm --db data/global --source minute --watch
texspace apply-osc --db data/global local_diff.osc.gz
texspace batch --db data/global --input addresses.csv --output geocoded.csv --threads 0
texspace build-overlay --input depots.csv -o depots.db
texspace build-geoip --city-csv dbip-city-lite.csv --asn-tsv ip2asn-combined.tsv -o data/global/geoip.db
texspace build-tz --tsv tz_polygons.tsv -o data/global/tz.db
texspace serve --db data/global --port 4000 --osm-sync minute
```

`texspace serve` exposes Pelias-compatible GeoJSON endpoints (`/v1/search`, `/v1/search/structured`, `/v1/verify`, `/v1/reverse`, `/v1/autocomplete` with checkout `highlights` & structured `components`, `/v1/nearby`, `/v1/batch`), offline GeoIP endpoints (`/v1/geoip`, `/v1/geoip/batch`, plus default origin-IP proximity sorting when `geoip.db` is loaded — configurable server-wide via `--no-ip-focus` / `--ip-focus false` / `TEXSPACE_IP_FOCUS=false` and per request via `focus.ip=off|auto|<ip>` or `focus.point.lat`/`lon`), offline IANA Timezone endpoints (`/v1/timezone`, `/v1/timezone/batch`, also enriching GeoIP results automatically with `timezone`), a compact JSON mode (`?format=compact`), OpenAPI 3.1 (`/openapi.json`), zero-downtime `SIGHUP` + file-watch hot-reload after `texspace update`, and a MapLibre demo UI at `/`. Passing `--osm-sync minute|hour|day` (or running `texspace sync-osm` externally) atomically swaps `<db>/osm_delta.db` and hot-reloads live traffic with zero downtime. A stdio MCP server with 9 tools (`texspace mcp --db <path>`), a pure-Rust Browser WASM engine (`crates/wasm`, `texspace pack-wasm`), Python wheels (`python/pyproject.toml`), and multi-arch Docker images (`ghcr.io/nside/texspace`) are included.

### Rust, Python, and C ABI

```rust
use texspace_engine::{QueryOptions, TexspaceEngine};

let engine = TexspaceEngine::open("data/global")?;
let resp = engine.query("10 Downing Street, London, SW1A 2AA", &QueryOptions::default())?;
let ip = engine.geoip("8.8.8.8")?;
let tz = engine.timezone(37.7749, -122.4194, None)?;
```

```python
from texspace import TexspaceEngine

with TexspaceEngine("data/global") as geo:
    print(geo.search("10 Downing Street, London, SW1A 2AA"))
    print(geo.reverse(-33.25232, 151.48382))
    print(geo.geoip("8.8.8.8"))
    print(geo.timezone(37.7749, -122.4194))
```

Pre-built `libtexspace_ffi` libraries, `include/texspace.h`, and native DuckDB extensions (`texspace.duckdb_extension`) are attached to each release.

### DuckDB SQL extension

```sql
LOAD 'texspace.duckdb_extension';

SELECT id, g.label, g.lat, g.lon, g.match_level, g.confidence, g.apn
FROM (
  SELECT id, texspace_geocode('data/global', address) AS g
  FROM my_addresses
);
```

See [duckdb/README.md](duckdb/README.md) for all 6 vectorized SQL functions (`texspace_geocode`, `texspace_geocode_json`, `texspace_reverse`, `texspace_geoip`, `texspace_timezone`, `texspace_version`).

### Offline mobile packs (iOS & Android)

51 pre-built packs (`world_base` + 50 metros) are hosted at `https://shards.texspace.dev/mobile/latest.json`, or you can extract a custom bounding box with `texspace pack-mobile`. Both `mobile/ios/` (Swift Package / `XCFramework`) and `mobile/android/` (Kotlin + JNI) include a pure-Rust zstd unpacker inside `libtexspace_ffi` and geo-aware pack selection (`ensureEngine(forLat:lon:)`). See [mobile/README.md](mobile/README.md) for setup details.

```bash
# Auto-pick the local metro pack from GPS coordinates
texspace pull --mobile --near 37.7749,-122.4194 --out data/mobile
```

### Docker

```bash
docker build -t texspace .
docker run -p 4000:4000 -v texspace_data:/data -e TEXSPACE_PULL_PRESET=us_ca texspace
```

## Workspace layout

| Crate | Role |
|---|---|
| [`crates/spatial`](crates/spatial) | S2 `CellUnion` footprints, galloping intersection, Hilbert key encoding, WKB/WKT codecs |
| [`crates/text`](crates/text) | Text normalization, CJK segmentation, German decompounding, sub-premise/PO box parsing, Plus Codes, Double Metaphone, trigrams |
| [`crates/ingest`](crates/ingest) | Importers for Overture Maps, OSM PBF, WOF, OpenAddresses, GeoNames, parcels, and custom CSV overlays |
| [`crates/index`](crates/index) | Partitioned SQLite builder, reader, `router.db`, mobile pack extractor, integrity audit |
| [`crates/engine`](crates/engine) | Thread-local mmap reader pool, TEXSPACE DFS, focus-scoped rescue, 4-tier address lookup, GBDT ranker, reverse/autocomplete/nearby |
| [`crates/cli`](crates/cli) | `texspace` CLI, Axum HTTP server, embedded MapLibre demo UI, stdio MCP server |
| [`crates/ffi`](crates/ffi) | C ABI (`cdylib` + `staticlib`), thread-safe cached-engine Rayon batch helpers, `ruzstd` decompression, Python ctypes bindings ([`python/texspace`](python/texspace)) |
| [`duckdb/`](duckdb) | Native DuckDB C-API loadable extension (`texspace.duckdb_extension`) exposing 6 vectorized SQL functions |

## Live updates, romanization & coverage notes

- **One-command incremental DB updates (`texspace update`):** `texspace pull` records installed presets, shards, optional sidecars, and verified compressed SHA-256 digests in `<db>/.texspace-manifest.json`. Running `texspace update --db <dir>` (or `--check` for a dry-run) diffs local state against `latest.json`, downloads and atomically swaps **only** changed or newly added shards/sidecars (with per-file resumable checkpointing, automatic regional `router.db` rebuild, optional `--prune-delta` to clear stale `osm_delta.db` after monthly upgrades, `file://` local mirror support, and seamless auto-inference for existing pre-v0.3.0 directories).
- **Live incremental OSM diff replication:** `texspace sync-osm` (or `texspace serve --osm-sync minute|hour|day`) streams official OpenStreetMap `.osc.gz` changefiles in pure Rust and atomically hot-reloads `<db>/osm_delta.db` (including `<delete>` tombstones against immutable base shards) with zero server downtime. Offline `.osc` / `.osc.gz` files can also be applied via `texspace apply-osc`.
- **Automatic non-Latin romanization:** `crates/text/src/romanize.rs` deterministically romanizes Chinese Hanzi (Pinyin), Japanese Kana (Hepburn), Korean Hangul, Cyrillic, Greek, Hebrew, Arabic, and Thai at both index build time and focus-scoped query time (so native-only streets like `建国门外大街` in Beijing or `Тверская улица` in Moscow resolve when queried in Latin script even without upstream `name:en`). Japanese Kanji readings without Kana/aliases still depend on upstream `name:en` where available.
- **Global rooftop & cadastral parcel coverage:** All **128 / 128** planet shards carry rooftop address coverage (**416.2M** rooftop points total, zero zero-rooftop shards) combining Overture Maps, OpenAddresses, and Geofabrik OSM PBF extracts (`scripts/enrich_osm_addresses.py` across 44 global regions). Twelve shards also bundle `parcels.db` cadastral polygon sidecars (**18.56M** polygons across Texas StratMap `us_tx`, NYC MapPLUTO `us_ny`, Washington DC `us_dc`, California `us_ca`, Hawaii `us_hi`, Vancouver `ca_bc`, and all 6 French shards via Cadastre Etalab; extensible via `texspace build-parcels` and `scripts/build_parcels.py`). Regions with sparser upstream OSM `addr:*` tagging can be supplemented with custom overlays (`texspace build-overlay`).

## Tests & evaluation

```bash
# Offline unit, integration & property-fuzz tests
cargo test --offline

# Verify shard integrity
texspace audit --db data/global --check
```

Evaluation scripts and query sets live under [`eval/`](eval/) and [`scripts/`](scripts/) (`scripts/bench_global.py`, `scripts/bench_geocoders.py`, `scripts/eval_scorecard.py`). On the strictly untouched 440-query, 9-country, 5-continent third-party civic holdout (`eval/third_party_global_holdout.json`, sourced exclusively from independent municipal/national open-data portals with zero Overture/OSM/OpenAddresses sampling and zero country bias):

- **`texspace` ($0, offline):** `95.5%` Top-1, `96.6%` Top-3, `13.6 m` median error (`45.2%` ≤10 m, `89.1%` ≤100 m, `111.4 m` P90, `221.4 m` P95), ECE `0.017`, Brier `0.039`, `18.6 ms` p50.
- **ArcGIS ($40–$500/1M):** `95.0%` Top-1 (McNemar exact `p = 0.82`, `11` vs `9` tie), `96.8%` Top-3, `12.0 m` median error (`112.0 m` P90, `280.8 m` P95), ECE `0.040`, Brier `0.047`, `269.2 ms` p50.
- **`texspace` TXG v2 ($0, 9.2 GB CDN):** `94.5%` Top-1, `95.9%` Top-3, `15.6 m` median error, ECE `0.038`, `32.3 ms` p50.
- **Google Maps ($5,000/1M):** `93.6%` Top-1 (`texspace` +1.9 pp, `15` vs `7`, `p = 0.13`), `93.9%` Top-3, `20.9 m` median error (`30.0%` ≤10 m), ECE `0.078`, Brier `0.067`, `170.7 ms` p50.
- **HERE v7 ($830/1M):** `90.9%` Top-1 (`texspace` +4.6 pp, `28` vs `8`, `p = 0.0012`), `91.1%` Top-3, `14.6 m` median error, ECE `0.050`, `173.3 ms` p50.
- **Mapbox v6 ($750–$5,000/1M):** `87.5%` Top-1 (`texspace` +8.0 pp, `p = 3.11e-8`), `90.0%` Top-3, `19.6 m` median error, ECE `0.262`, `206.0 ms` p50.
- **Geocode Earth / Pelias ($500–$1,000/1M):** `76.6%` Top-1 (`texspace` +18.9 pp, `p = 4.70e-20`), `77.0%` Top-3, `23.4 m` median error, ECE `0.143`, `258.2 ms` p50.

Across our full 7-suite [`eval/COMPETITOR_SCORECARD.md`](eval/COMPETITOR_SCORECARD.md), `texspace` also achieves **`100.0%` ≤150 m (`3.3 m` median)** on Global Reverse Geocoding (vs. HERE `4.6 m`, ArcGIS `4.7 m`, Google `10.0 m`), **`93.0%` / `94.7%`** focused autocomplete (`96.5%` TXG v2 @ 12 chars, tying HERE v7), **`57.9%`** unfocused 12-char autocomplete (TXG v2, tying HERE v7 at `10.6 ms` p50), **`79.3%`** on the 319-query Non-Address Holdout (beats ArcGIS `77.4%` and HERE `66.8%`, `100.0%` neighborhoods, `98.0%` intersections), **`94.0%`** on Viewport-Focused Local Geocoding, and **`39.2%` Recall@15 / `100%` radius invariant** on Nearby Search.

We also benchmark out-of-the-box verbatim web addresses on **MESSY STREETS** (Gaere & von Wangenheim, ACM SIGSPATIAL '26; `python3 scripts/bench_messy_streets.py`): on Paper Table 4 (10 runs × 100 Gold web addresses), `texspace` scores `100.0%` CRR, `99.6%` GH1, `95.5%` GH4, `76.5%` GH6 (median `36.6 m`), outperforming OpenCage (`68.2%` GH6), Pelias (`67.8%`), Photon (`62.8%`), and Nominatim (`55.6%`) — see [`eval/messy_streets_report.md`](eval/messy_streets_report.md).

## License & data attribution

- Source code: licensed under the [MIT License](LICENSE).
- Pre-built shards, GeoIP & Timezone (`texspace pull`, `geoip.db`, `tz.db`): compiled from open geospatial, cadastral, timezone & IP datasets — Overture Maps Foundation (CDLA-Permissive-2.0 / ODbL-1.0), OpenStreetMap contributors (ODbL-1.0), Wikidata (CC0), US National Address Database (Public Domain), Who's On First (CC0), Cadastre de France / Etalab (Licence Ouverte 2.0), TxGIO StratMap, NYC MapPLUTO, Open Data DC, City of Vancouver Open Data (OGL-Vancouver), DB-IP City Lite (CC-BY-4.0), IPtoASN (PDDL-1.0), timezone-boundary-builder (ODbL-1.0), and IANA TZDB (Public Domain). See [ATTRIBUTION.md](ATTRIBUTION.md).
