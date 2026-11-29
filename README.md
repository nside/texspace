# texspace3

A pure-Rust, planet-scale spatial location search & geocoding engine implementing **TEXSPACE** (*Robust Location Search from Text Queries*, Sengar et al., ACMGIS '07) with **S2 hierarchical cell-union footprints**, **127-shard global coverage (`73.1M` entities, `33.4M` attributes, `2.83M` authoritative global postcodes, `53.8 GB` SQLite core + `1.76 GB` Planet Router v3)**, **exact parcel polygon PIP & APN/TMK indexing**, **Tier-2.5 building-snapped rooftop precision**, **compiled pure-Rust GBDT ranking + calibrated confidence**, **native CJK/European/multilingual grammars**, **Plus Codes & direct coordinates**, **pluggable private overlay shards**, **C FFI + zero-dependency Python SDK**, and a **first-class AI-agent API surface** (native stdio **MCP server**, OpenAPI 3.1, `/llms.txt`, `?format=compact`, explicit `match_level` & token diagnostics)—with zero Pelias runtime dependencies (no Elasticsearch, Node.js, `libpostal`, or C++ S2).

See [ROADMAP.md](ROADMAP.md) for full benchmark tables and global architecture details.

## Verified 4-Way Strictly Blind 6-Continent Global Shootout (`eval/global_blind_holdout.json`, 470 queries — 30+ countries, zero country/region bias)

All providers evaluated worldwide with zero country/region filters (`--global-mode`, `eval/global_blind_shootout.md`; 440 standard queries + 30 adversarial traps):

| Metric | `texspace3` (127 shards) | Google Maps | ArcGIS World | Mapbox v6 |
|---|---:|---:|---:|---:|
| **Top-1 Pass — All 440q (95% CI)** | **96.8%** (94.7–98.1%) | 92.5% (89.7–94.6%) | 91.6% (88.6–93.8%) | 85.9% (82.3–88.9%) |
| **Top-1 Pass — Text-Only 416q*** | **96.6%** (94.4–98.0%) | 93.3% (90.4–95.3%) | 95.2% (92.7–96.9%) | 90.9% (87.7–93.3%) |
| **Top-3 Pass / MRR (440q)** | **97.3% / 0.970** | 93.2% / 0.928 | 94.3% / 0.928 | 88.2% / 0.870 |
| **Spatial Error P50 / P75 / P90 / P95** | **0.0m / 0.0m / 135m / 1.09km** | 4.7m / 18.4m / 346m / 2.97km | 0.4m / 19.8m / 779m / 3.24km | 1.5m / 42.2m / 5.39km / 858km |
| **False Fallback (>2.5 km, ↓)** | **2.3%** | 5.7% | 4.0% | 4.8% |
| **Brier Score / ECE (↓)** | **0.027 (#1) / 0.041** | 0.120 / 0.193 | 0.048 / 0.040 | 0.224 / 0.285 |
| **Hallucination FPR (30 traps, ↓)** | **0.0% (#1)** | **0.0%** | 30.0% (75% gibberish) | 6.7% |
| **Head-to-Head vs `texspace3` (440q)** | — | **29–10** (`p=0.0034 **`) | **33–10** (`p=6.1e-4 ***`) | **56–8** (`p=5.6e-10 ***`) |
| **Head-to-Head Text-Only (416q)*** | — | **24–10** (`p=0.0243 *`) | **16–10** (`p=0.33`) | **32–8** (`p=1.8e-4 ***`) |
| **Latency p50 / p95** | **11.3 / 54.8 ms** | 90.8 / 121.8 ms | 212.9 / 998.9 ms | 173.7 / 307.3 ms |
| **Cost / 1M Queries** | **$0 (self-hosted)** | $5,000 | $40–$500 | $750–$5,000 |

*\*Text-Only 416q (`eval/global_blind_text_only.md`) excludes Plus Codes and direct lat/lon coordinates so providers without native Plus Code / DMS parsing are compared strictly apples-to-apples.*

## Verified 5-Way Strictly Blind CA+HI Third-Party Holdout (`eval/ca_hi_blind_holdout.json`, 300 queries — zero leakage)

| Metric | `texspace3` | ArcGIS (Esri) | Google Maps | Mapbox v6 | Pelias (Geocode Earth) |
|---|---:|---:|---:|---:|---:|
| **Top-1 Pass (95% CI)** | **94.4%** (91.0–96.6%) | 95.2% (91.9–97.2%) | 90.0% (85.8–93.0%) | 89.3% (85.0–92.4%) | 64.4% (58.6–69.9%) |
| **Top-3 Pass / MRR** | **94.8% / 0.946** | 95.6% / 0.954 | 90.4% / 0.902 | 89.6% / 0.894 | 64.4% / 0.644 |
| **Median / P95 Spatial Tail** | **21.8m / 360.4m (#1 P95)** | 7.7m / 404.9m | 27.3m / 2.05km | 18.3m / 4.28km | 66.3m / 753km |
| **Brier Score / ECE (↓)** | **0.036 (#1) / 0.033** | 0.037 / 0.029 | 0.072 / 0.128 | 0.125 / 0.199 | 0.169 / 0.217 |
| **Hallucination FPR (↓)** | **0.0% (#1)** | 6.7% | 3.3% | 3.3% | 3.3% |
| **Head-to-Head vs `texspace3`** | — | 5–7 (tie, `p=0.77`) | **19–7** (`p=0.029 *`) | **19–5** (`p=0.0066 **`) | **83–2** (`p=1.9e-22 ***`) |
| **Latency p50 / Cost per 1M** | **5.2 ms / $0** | 196.5 ms / $40–$500 | 143.9 ms / $5,000 | 201.6 ms / $750–$5k | 232.0 ms / $500–$1k |

Reverse geocoding (200 blind coords, native FFI): **`0.74 ms` p50 / `1.32 ms` p95**, `96.5%` ≤ 150m, `97.0%` label agreement. Autocomplete (160 queries): **`2.41 ms` p50**, `82.5%` Top-5 recall @ 12 chars (`78.1%` keystrokes saved). Bulk parallel batch: **`435 q/s` (`26,108 addr/min`)** on one laptop.

## Workspace Layout

- `crates/spatial` — `Footprint` trait, S2 `CellId`/`CellUnion` galloping intersection, hole-free Prime-Meridian megacity covers, conservative coarsening, signed-bit SQLite Hilbert keys, WKB codec, pure-Rust WKT parser.
- `crates/text` — Unicode NFKC + CJK hierarchy segmentation (`東京都渋谷区道玄坂二丁目`) + Traditional `臺`→`台` folding + Hawaiian ʻokina/kahakō normalization, global European/LatAm/US street canonicalization & decompounding (`Bahnhofstraße` ↔ `Bahnhof Strasse`), Plus Codes (OLC) & direct decimal/DMS coordinate parsing, Double Metaphone phonetics, `u64`-bitmask subsequence enumeration, Roaring-bitmap trigram matching.
- `crates/ingest` — Streaming importers for Overture Maps (`divisions`, `transportation`, `addresses`, `places`, `buildings`), WOF SQLite, parallel OSM PBF, OpenAddresses/county GIS CSVs, CSV/GeoJSON parcels, GeoNames global cities & Wikipedia-notable landmarks, and custom private overlay CSV/TSV (`overlay.rs`).
- `crates/index` — Vertically + horizontally partitioned SQLite schema (`core.db`, `parcels.db`, `buildings.db`, **Planet Router v3** `router.db` with unlimited-shard `RoaringBitmap` BLOBs, `top_shards` prominence hints, and 3.78M-place global admin/landmark trigram index), parallel bulk builders, parallel in-place `enrich-planet`, and `audit`.
- `crates/engine` — Persistent LRU-bounded thread-local reader pool (`Clone + Send + Sync` `TexspaceEngine`), batched two-tier subsequence mapping (with 4-digit international postal recognition), in-RAM TEXSPACE DFS, Focus-Scoped Lazy AMR Expansion, postcode-concordant 3-tier + sibling-segment + Tier-2.5 building-snapped rooftop resolution, compiled pure-Rust 48-tree GBDT ranker + Platt calibration, explicit `match_level` & token diagnostics, `RankingProfile` (`balanced`, `delivery`, `real_estate`, `consumer`, `emergency`), structured search, relational `nearby` engine (Paper Sec. 7), 4-tier reverse geocoding, sub-2ms autocomplete, and pluggable private overlay shards.
- `crates/cli` — `texspace` binary (`build`, `build-parcels`, `build-buildings`, `build-overlay`, `build-router`, `enrich-planet`, `audit`, `query`, `structured`, `nearby`, `reverse`, `autocomplete`, `batch`, `repl`, `eval`, `serve`, `mcp`).
- `crates/ffi` + `python/texspace` — Pure-Rust C ABI shared library (`libtexspace_ffi.dylib`/`.so`, `crates/ffi/include/texspace.h`) and zero-dependency `ctypes` Python SDK.

## Quickstart

### 1. Build release binary & C FFI shared library
```bash
cargo build --release
```

### 2. Query, Structured, Reverse, Autocomplete, Nearby & Overlays
```bash
# Forward search with compact agent JSON & ranking profile
./target/release/texspace query --db data/index "4865 Mission St 94112 Oakland" --profile delivery --compact

# Field-level structured search (reports field_conflicts automatically)
./target/release/texspace structured --db data/index --housenumber 4865 --street "Mission St" --locality Oakland --postalcode 94112 --compact

# Relational proximity & directional search (Paper Sec. 7)
./target/release/texspace nearby --db data/index "hospitals within 3km of SFO" --compact
./target/release/texspace nearby --db data/index "200m north of Market St and Castro St, San Francisco" --compact

# 4-tier Reverse Geocoding & Sub-2ms Autocomplete
./target/release/texspace reverse --db data/index --lat 37.72047 --lon -122.43765 --compact
./target/release/texspace autocomplete --db data/index "4865 Miss" --focus-lat 37.72 --focus-lon -122.44 --compact

# Pluggable Private Overlay Shard (zero base rebuild)
./target/release/texspace build-overlay --input my_depots.csv -o my_depots.db
./target/release/texspace query --db data/index --overlay my_depots.db "Depot 7 94112" --compact

# Parallel Multi-Threaded Bulk CSV / NDJSON Batch Geocoding
./target/release/texspace batch --db data/index --input addresses.csv --output geocoded.csv --threads 0 --stats
```

### 3. Agent-Friendly HTTP Server & Native MCP Server
```bash
# HTTP server with OpenAPI 3.1 (/openapi.json), /llms.txt, /v1/meta, /v1/search, /v1/search/structured, /v1/reverse, /v1/autocomplete, /v1/nearby, /v1/batch
./target/release/texspace serve --db data/index --port 4000
curl "http://127.0.0.1:4000/llms.txt"
curl "http://127.0.0.1:4000/v1/search?text=4865+Mission+St+94112+Oakland&format=compact"

# Native pure-Rust stdio MCP JSON-RPC 2.0 server (7 tools: geocode_search, geocode_structured, geocode_reverse, geocode_autocomplete, geocode_nearby, geocode_batch, index_info)
./target/release/texspace mcp --db data/index
```

### 4. Embedded Python SDK (Zero Dependencies, In-Process Sub-ms FFI)
```python
from texspace import TexspaceEngine

with TexspaceEngine("data/index", overlays=["my_depots.db"]) as geo:
    print(geo.search("4865 Mission St 94112 Oakland", profile="delivery"))
    print(geo.structured(housenumber="4865", street="Mission St", locality="San Francisco", postalcode="94112"))
    print(geo.reverse(37.72047, -122.43765))
    print(geo.autocomplete("4865 Miss", focus=(37.72, -122.44)))
    print(geo.nearby(query="hospitals within 3km of SFO"))
    print(geo.batch(["Pearl Harbor, HI", "Golden Gate Bridge, SF"]))
```

### 5. Tests & Benchmarks
```bash
cargo test --offline
./target/release/texspace audit --db data/index --check
python3 scripts/bench_geocoders.py --queries eval/ca_hi_blind_holdout.json --providers texspace,google,mapbox,pelias,arcgis --per-category 100 --report eval/blind_holdout_report.md
python3 scripts/bench_reverse_autocomplete.py --db data/index --out eval/reverse_autocomplete_report.md
```
