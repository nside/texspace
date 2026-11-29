# texspace3

A pure-Rust implementation of the **TEXSPACE** spatial location search engine (*Robust Location Search from Text Queries*, Sengar et al., ACMGIS '07) using Pelias upstream open datasets, **S2 hierarchical cell-union footprints**, **exact parcel polygon indexing with street-number interpolation fallback**, and **vertically + horizontally partitioned SQLite indexes**—with zero Pelias runtime dependencies (no Elasticsearch, Node.js, `libpostal`, or C++ S2).

See [ROADMAP.md](ROADMAP.md) for the multi-phase plan (sub-2ms latency, Overture Maps + rooftop snapping, reverse/autocomplete, compiled Rust GBDT ranking, multi-script global sharding, blind holdout evals, and private overlay shards).

## Workspace Layout

- `crates/spatial` — `Footprint` trait, S2 `CellId`/`CellUnion` with galloping intersection, conservative coarsening, signed-bit SQLite Hilbert keys, placetype-aware point radii, WKB codec, and pure-Rust WKT parser.
- `crates/text` — Unicode NFKC + Hawaiian ʻokina/diacritic normalization, street/directional canonicalization, query-time fuzzy street-suffix recovery, `u64`-bitmask subsequence enumeration, and Roaring-bitmap trigram fuzzy matching.
- `crates/ingest` — Strict source-ownership streaming importers for Who's On First SQLite, parallel OSM PBF (`osmpbf` with street-segment merging), OpenAddresses CSV, CSV/GeoJSON parcels (APN/TMK + WKT/GeoJSON polygons), and filtered GeoNames TSV.
- `crates/index` — Partitioned SQLite schema: hot search `core.db`, independently rebuildable `parcels.db`, lightweight global `router.db` (`u64` attribute & APN shard bitmasks), parallel bulk builders, mmap read-only readers, and `audit`.
- `crates/engine` — Batched two-tier subsequence mapping, in-RAM TEXSPACE DFS (zero SQLite calls in the search loop), `TexspaceEngine` shard router with parallel `rayon` fan-out, exact cross-street geometric intersection, 3-tier resolution (`ParcelExact` → `AddressExact` → `StreetInterpolated`), direct APN/TMK lookup, and Pelias GeoJSON export.
- `crates/cli` — `texspace` binary (`build`, `build-parcels`, `build-router`, `audit`, `query`, `batch`, `repl`, `eval`, `serve`).

## Partitioned Index Layout

```text
data/index/
  router.db                   # Global attribute + APN -> u64 shard bitmask router (~10 MB)
  shards/
    ca/
      core.db                 # California hot search index (WOF + OSM + OA + GeoNames)
      parcels.db              # Independently rebuildable SF parcel polygons + APNs
    hi/
      core.db                 # Hawaii hot search index (~21 MB; ~1ms routed queries)
      parcels.db              # Independently rebuildable Honolulu TMK parcel polygons
```

## Quickstart

### 1. Fetch & extract the California + Hawaii Pelias data subset
```bash
./scripts/fetch_subset.sh
```

### 2. Build the Rust release binary
```bash
cargo build --release
```

### 3. Build partitioned CA + HI shards, standalone `parcels.db`, and `router.db`
```bash
# California shard
./target/release/texspace build \
  --out data/index/shards/ca/core.db \
  --wof data/subset/wof.sqlite \
  --osm data/subset/california.osm.pbf \
  --oa data/subset/oa \
  --geonames data/subset/geonames.tsv \
  --bbox 32.3,-124.8,42.2,-113.9 --no-audit

./target/release/texspace build-parcels \
  --core data/index/shards/ca/core.db \
  --parcels data/raw/parcels/sf_parcels.csv \
  --out data/index/shards/ca/parcels.db

# Hawaii shard
./target/release/texspace build \
  --out data/index/shards/hi/core.db \
  --wof data/subset/wof.sqlite \
  --osm data/subset/hawaii.osm.pbf \
  --geonames data/subset/geonames.tsv \
  --bbox 18.5,-161.0,22.8,-154.5 --no-audit

./target/release/texspace build-parcels \
  --core data/index/shards/hi/core.db \
  --parcels data/raw/parcels/hi_honolulu_sample.geojson \
  --out data/index/shards/hi/parcels.db

# Global shard router
./target/release/texspace build-router --dir data/index
```
*(Monolithic single-file builds remain supported via `texspace build --out data/ca_hi.db ... --parcels ...`.)*

### 4. Query from the CLI (or interactive REPL)
```bash
./target/release/texspace query --db data/index "94114 San Fransisco 3042 Markett Street" --explain
./target/release/texspace query --db data/index "4865 Mission St Honolulu" --explain
./target/release/texspace query --db data/index "APN 6272-015B" --pelias
./target/release/texspace query --db data/index "1-2-1-010:042" --explain
./target/release/texspace repl --db data/index
```

### 5. Regression Suite & Baseline Gate
```bash
# Tier 1 + Tier 2: unit tests + 16 hermetic partitioned end-to-end regression tests (<0.1s)
cargo test

# Tier 3: index data-hygiene assertions across all shards
./target/release/texspace audit --db data/index --check

# Tier 4: 480-query seeded CA+HI mutation benchmark gated against eval/baseline.json
python3 scripts/generate_eval_suite.py
./target/release/texspace eval --db data/index \
  --queries eval/ca_hi_benchmark.json \
  --baseline eval/baseline.json \
  --max-drop-pct 1.0
```

### 6. Competing Geocoder Evaluation Harness
```bash
# Compares texspace3 against ArcGIS / Nominatim / Census / Photon (and optional Pelias, Google, Mapbox, HERE)
# Caches every external response in eval/cache/competitors.sqlite for $0 re-runs.
python3 scripts/bench_geocoders.py \
  --providers texspace,arcgis,nominatim \
  --per-category 6 \
  --report eval/competitor_report.md
```
Optional commercial/hosted providers activate via environment variables:
`PELIAS_URL` / `GEOCODE_EARTH_API_KEY`, `GOOGLE_MAPS_API_KEY`, `MAPBOX_ACCESS_TOKEN`, `HERE_API_KEY`.

### 7. Optional HTTP Server (`/v1/search`)
```bash
./target/release/texspace serve --db data/index --port 4000
# curl "http://127.0.0.1:4000/v1/search?text=4865+Mission+St+94112+Oakland"
```
