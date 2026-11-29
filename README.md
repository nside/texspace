<div align="center">

# 🌍 texspace

**Planet-scale rooftop geocoding in ~1–4 ms on a single machine.**  
Pure Rust · mmap'd SQLite · S2 Geometry · Zero servers · Zero API bills · `0.0%` Hallucination FPR

[![Rust](https://img.shields.io/badge/Rust-pure_Rust-orange.svg)](#workspace-architecture)
[![Storage](https://img.shields.io/badge/Index-mmap_SQLite_+_S2-blue.svg)](#pre-built-planet-shards-cloudflare-r2)
[![MCP](https://img.shields.io/badge/AI_Agents-Native_MCP_+_OpenAPI_3.1-purple.svg)](#ai-agents--mcp-server)
[![Cost](https://img.shields.io/badge/Cost-$0_%2F_1M_queries-brightgreen.svg)](#blind-6-continent-global-shootout)

</div>

---

`texspace` is a self-hosted, pure-Rust spatial geocoding engine implementing **TEXSPACE** (*Robust Location Search from Text Queries*, Sengar et al., ACMGIS '07) over **127 planet-wide SQLite shards** (**73.3M** spatial entities, **390.9M** exact rooftop addresses, **750.7M** S2-clustered Tier-2.5 building rooftops across 59 Tier-1 shards, **2.83M** global postal codes, **17,957** IATA airports — **1.21 billion** total spatial records).

No Elasticsearch. No Node.js. No `libpostal`. No C++ S2. No API keys, rate limits, or per-query cloud bills. Just one compiled Rust binary reading mmap'd SQLite files straight off NVMe.

### 30-Second Quickstart

```bash
# 1. Build the single Rust binary (zero external runtime services)
cargo build --release

# 2. Pull a regional shard (~161 MB for London, ~344 MB for California, or full planet)
./target/release/texspace pull us_ca --out data/us_ca

# 3. Geocode in ~1–4 ms
./target/release/texspace query --db data/us_ca "4865 Mission St Apt 4B, San Francisco, CA 94112" --compact
```

```json
{
  "label": "4865 Mission Street, San Francisco, 94112, California",
  "lat": 37.72047,
  "lon": -122.43765,
  "match_level": "parcel",
  "housenumber": "4865",
  "unit": "Apt 4B",
  "confidence": 0.99,
  "conflicting_tokens": [],
  "latency_ms": 1.26
}
```

---

## Blind 6-Continent Global Shootout

**470 strictly blind queries across 30+ countries & 6 continents** ([`eval/global_blind_holdout.json`](eval/global_blind_holdout.json)) — all providers evaluated globally with **zero country/region bias** (`--global-mode`, [`eval/global_blind_shootout.md`](eval/global_blind_shootout.md)):

| Metric | **`texspace`** *(127 shards)* | Google Maps | ArcGIS World | Mapbox v6 |
|---|---:|---:|---:|---:|
| **Top-1 Pass — All 440q** *(95% CI)* | **96.4%** *(94.2–97.7%)* | 92.5% *(89.7–94.6%)* | 91.6% *(88.6–93.8%)* | 85.9% *(82.3–88.9%)* |
| **Top-1 Pass — Text-Only 416q\*** | **96.2%** *(93.8–97.6%)* | 93.3% *(90.4–95.3%)* | 95.2% *(92.7–96.9%)* | 90.9% *(87.7–93.3%)* |
| **Top-3 Pass / MRR** *(440q)* | **97.3% / 0.968** | 93.2% / 0.928 | 94.3% / 0.928 | 88.2% / 0.870 |
| **Spatial Error ≤10m / P50 / P75 / P90** | **85.0% / 0.0m / 0.0m / 139m** | 63.9% / 4.7m / 18.4m / 346m | 67.3% / 0.4m / 19.8m / 779m | 63.6% / 1.5m / 42.2m / 5.39km |
| **False Fallback (>2.5 km, ↓)** | **2.0% (#1)** | 5.7% | 4.0% | 4.8% |
| **ECE / Brier Score** *(↓ better)* | **0.033 (#1) / 0.032 (#1)** | 0.193 / 0.120 | 0.040 / 0.048 | 0.285 / 0.224 |
| **Hallucination FPR** *(30 traps, ↓)* | **0.0% (#1)** | **0.0%** | 30.0% *(75% gibberish)* | 6.7% |
| **Head-to-Head vs `texspace`** *(440q)* | — | **29–12** (`p=0.0115 *`) | **33–12** (`p=0.0025 **`) | **55–9** (`p=3.54e-9 ***`) |
| **Latency p50 / p95** | **13.1 / 59.7 ms** | 90.8 / 121.8 ms | 212.9 / 998.9 ms | 173.7 / 307.3 ms |
| **Cost / 1M Queries** | **$0 (self-hosted)** | $5,000 | $40–$500 | $750–$5,000 |

*\*Text-Only 416q ([`eval/global_blind_text_only.md`](eval/global_blind_text_only.md)) excludes Plus Codes and raw lat/lon coordinates so providers without native Plus Code / DMS parsing are compared strictly apples-to-apples.*

### Blind Third-Party US Holdout (CA + HI — Zero Ingestion Leakage)

**300 strictly blind queries** sourced from California Dept. of Education, LA Building Permits, DataSF Businesses, HI DOH OHCA, and HI HHFDC ([`eval/ca_hi_blind_holdout.json`](eval/ca_hi_blind_holdout.json)):

| Metric | **`texspace`** | ArcGIS (Esri) | Google Maps | Mapbox v6 | Pelias (Geocode Earth) |
|---|---:|---:|---:|---:|---:|
| **Top-1 Pass** *(95% CI)* | **94.4%** *(91.0–96.6%)* | 95.2% *(91.9–97.2%)* | 90.0% *(85.8–93.0%)* | 89.3% *(85.0–92.4%)* | 64.4% *(58.6–69.9%)* |
| **Median / P95 Spatial Tail** | **21.8m / 360.4m (#1 P95)** | 7.7m / 404.9m | 27.3m / 2.05km | 18.3m / 4.28km | 66.3m / 753km |
| **Brier Score** *(↓ better)* | **0.036 (#1)** | 0.037 | 0.072 | 0.125 | 0.169 |
| **Hallucination FPR** *(30 traps, ↓)* | **0.0% (#1)** | 6.7% | 3.3% | 3.3% | 3.3% |
| **Head-to-Head vs `texspace`** | — | 5–7 *(tie, `p=0.77`)* | **19–7** (`p=0.029 *`) | **19–5** (`p=0.0066 **`) | **83–2** (`p=1.9e-22 ***`) |
| **Latency p50 / Cost per 1M** | **5.2 ms / $0** | 196.5 ms / $40–$500 | 143.9 ms / $5,000 | 201.6 ms / $750–$5k | 232.0 ms / $500–$1k |

> **More speed numbers (Apple Silicon laptop, native FFI):**  
> - **Warm global queries:** `1–4 ms` p50 (`1.26 ms` on exact rooftop lookups)  
> - **Reverse geocoding (4-tier PIP):** `0.74 ms` p50 / `1.32 ms` p95 (`96.5%` ≤ 150m)  
> - **Prefix autocomplete:** `2.41 ms` p50 (`78.1%` keystrokes saved)  
> - **Parallel bulk batch (`-t 0`):** `435+ q/s` (`26,100+ addr/min` on one laptop)

---

## Why `texspace` Beats Traditional Geocoders

```
Query ──▶ Normalize + Sub-Premise/PO Box + Coordinates/Plus Codes
              │
              ▼
    ┌────────────────────────────────────────────────────────┐
    │ Planet Router v3 (router.db — RoaringBitmaps + 4.27M   │
    │ admin prominence hints + global fuzzy trigram table)   │
    └───────────────────────┬────────────────────────────────┘
                            │ routes to top 1–4 of 127 shards (<0.3 ms)
                            ▼
    ┌────────────────────────────────────────────────────────┐
    │ Per-Shard TEXSPACE Spatial DFS (S2 Cell-Union Gallop)  │
    │ • Zero fragile regexes or libpostal field guessing     │
    │ • Finds spatially coherent interpretations directly    │
    │ • Focus-Scoped Lazy AMR Rescue for typos & missing st  │
    └───────────────────────┬────────────────────────────────┘
                            │
                            ▼
    ┌────────────────────────────────────────────────────────┐
    │ 4-Tier Rooftop Resolution + Compiled 48-Tree GBDT      │
    │  1. Exact Parcel Polygon PIP + APN/TMK (condo stack)   │
    │  2. Exact Authoritative Rooftop Point (391M+ global)   │
    │  2.5 Building-Snapped Rooftop (500M+ S2 buildings.db)  │
    │  3. Outlier-Filtered Parity Interpolation              │
    │  + Platt-Calibrated Confidence & Zero-Hallucination    │
    └────────────────────────────────────────────────────────┘
```

- **Spatial-First Parsing (Zero `libpostal`):** Messy queries like `"4865 Mission St 94112 Oakland"` don't break a CRF parser. TEXSPACE intersects S2 cell unions directly, resolves `4865 Mission St, San Francisco, 94112` at **0 m error**, and explicitly reports `"conflicting_tokens": ["oakland"]`.
- **Zero-Hallucination Abstention:** Refuses to invent addresses on nonexistent streets (`9999 Zyxqwk Blv`) or impossible house numbers (`999999 Mission St`) — **`0.0%` Hallucination FPR** across 60 adversarial traps (vs `30.0%` on ArcGIS).
- **Sub-Premise, PO Box & Multi-Unit Condo Intelligence:** Cleanly extracts canonical `Apt`/`Suite`/`Unit`/`Floor`/`Bldg`/`Gate`/`Terminal`/`#` markers without corrupting house numbers, emits explicit `match_level: "po_box"` for PO Boxes, protects landmark names (`Empire State Building`, `Space Needle`, `Grand Central Terminal`), and deterministically selects central condo parcel stacks.
- **Global Multilingual & Multimodal:** Native CJK hierarchy segmentation (`東京都渋谷区道玄坂`, `台北101`), German street decompounding (`Friedrichstraße 43` ↔ `Friedrich Str 43`), Hawaiian ʻokina/kahakō, **17,957 IATA commercial airport codes** (`SFO`, `JFK`, `LHR`, `HND`, `DXB`, `SYD`), Open Location **Plus Codes** (`8Q7XMQJ9+X7`), and direct decimal/DMS coordinates.
- **Pluggable Private Overlays:** Mount your own depots, clinics, warehouses, or retail stores (`--overlay my_depots.db`) in milliseconds with zero base-index rebuilds.

---

## Pre-Built Planet Shards (Cloudflare R2)

Don't want to spend hours ingesting Overture/OSM/GeoNames? Pull verified, zstd-compressed SQLite shards directly from our public Cloudflare R2 CDN (`manifest`: `https://pub-a77fad54bd804d27a39715948d787ba4.r2.dev/latest.json`):

```bash
# Inspect all presets & compressed sizes
./target/release/texspace pull --list

# Pull a single metro/state (builds a compact local router.db automatically in <1s)
./target/release/texspace pull gb_lon --with-buildings --out data/london   # 161 MB core + 97 MB buildings
./target/release/texspace pull us_ca  --with-buildings --out data/us_ca    # 344 MB core + 262 MB buildings
./target/release/texspace pull us_ny  --with-buildings --out data/us_ny    # 291 MB core + 238 MB buildings

# Pull whole regions or the entire 127-shard planet
./target/release/texspace pull us --out data/us
./target/release/texspace pull eu --out data/eu
./target/release/texspace pull planet --with-buildings --out data/planet
```

---

## Usage Everywhere

### CLI — Forward, Structured, Reverse, Autocomplete, Nearby, Batch

```bash
# Forward search with compact agent JSON & ranking profile (balanced|delivery|real_estate|consumer|emergency)
texspace query --db data/global "221B Baker Street Suite 2, London" --profile delivery --compact

# Structured field search (auto-flags conflicting fields in `field_conflicts`)
texspace structured --db data/global --housenumber 4865 --street "Mission St" --unit "ste 210" --locality Oakland --postalcode 94112 --compact

# Relational proximity & directional queries (Paper Sec. 7)
texspace nearby --db data/global "hospitals within 3km of SFO" --compact
texspace nearby --db data/global "200m north of Market St and Castro St, San Francisco" --compact

# 4-tier Reverse Geocoding & Sub-2ms Autocomplete
texspace reverse --db data/global --lat 37.72047 --lon -122.43765 --compact
texspace autocomplete --db data/global "4865 Miss" --focus-lat 37.72 --focus-lon -122.44 --compact

# Pluggable Private Overlay Shard (zero base rebuild)
texspace build-overlay --input my_depots.csv -o my_depots.db
texspace query --db data/global --overlay my_depots.db "Depot 7 94112" --compact

# Parallel Multi-Threaded Bulk CSV / NDJSON Geocoding
texspace batch --db data/global --input addresses.csv --output geocoded.csv --threads 0 --stats
```

### AI Agents & MCP Server

`texspace` ships with a native pure-Rust **stdio MCP JSON-RPC 2.0 server** exposing 7 structured tools (`geocode_search`, `geocode_structured`, `geocode_reverse`, `geocode_autocomplete`, `geocode_nearby`, `geocode_batch`, `index_info`).

Add to **Claude Desktop / Cursor / Windsurf**:
```json
{
  "mcpServers": {
    "texspace": {
      "command": "/path/to/texspace",
      "args": ["mcp", "--db", "/path/to/data/global"]
    }
  }
}
```

Or run the self-documenting **HTTP server & Interactive Web Demo** (dark MapLibre map + live sub-2ms autocomplete + map-click reverse geocoding + **10,000-row drag-and-drop CSV Batch Geocoder** with CSV/GeoJSON export + Pelias GeoJSON + OpenAPI 3.1 + `/llms.txt`):
```bash
texspace serve --db data/global --port 4000
# Open http://127.0.0.1:4000/ for the interactive map & batch geocoder UI
curl "http://127.0.0.1:4000/llms.txt"
curl "http://127.0.0.1:4000/v1/search?text=350+5th+Ave+Apt+4B+New+York+10118&format=compact"
```

### Deploy Anywhere with Docker (Auto-Pulls Shards from Cloudflare R2)

```bash
docker build -t texspace .
# Regional demo (~344 MB download on first boot)
docker run -p 4000:4000 -v texspace_data:/data -e TEXSPACE_PULL_PRESET=us_ca texspace
# Full 127-shard planet + 750.7M building rooftops (~34.3 GB download on first boot)
docker run -p 4000:4000 -v texspace_data:/data -e TEXSPACE_PULL_PRESET=planet -e TEXSPACE_WITH_BUILDINGS=1 texspace
```

### Zero-Dependency Python SDK (In-Process C FFI)

```python
from texspace import TexspaceEngine

with TexspaceEngine("data/global", overlays=["my_depots.db"]) as geo:
    print(geo.search("350 5th Ave Apt 4B, New York, NY 10118", profile="delivery"))
    print(geo.structured(housenumber="4865", street="Mission St", unit="Apt 4B", postalcode="94112"))
    print(geo.reverse(37.72047, -122.43765))
    print(geo.autocomplete("4865 Miss", focus=(37.72, -122.44)))
    print(geo.nearby(query="hospitals within 3km of SFO"))
    print(geo.batch(["SFO", "Shinjuku, Tokyo", "Sky Tower, Auckland"]))
```

### Embed Directly in Rust

```rust
use texspace_engine::{QueryOptions, TexspaceEngine};

let engine = TexspaceEngine::open("data/global")?;
let resp = engine.query("10 Downing Street, London, SW1A 2AA", &QueryOptions::default())?;
println!("{:?}", resp.results.first());
```

---

## Workspace Architecture

| Crate | Purpose |
|---|---|
| [`crates/spatial`](crates/spatial) | `Footprint` trait, S2 `CellId`/`CellUnion` galloping intersection, hole-free Prime-Meridian megacity covers, signed-bit SQLite Hilbert keys, WKB/WKT codecs |
| [`crates/text`](crates/text) | NFKC + CJK hierarchy segmentation, European street decompounding, Hawaiian ʻokina/kahakō, sub-premise & PO Box extraction (`unit.rs`), Plus Codes & DMS coords, Double Metaphone, `u64`-bitmask subsequences, Roaring trigram index |
| [`crates/ingest`](crates/ingest) | Streaming builders for Overture Maps (`divisions`, `transportation`, `addresses`, `places`, `buildings`), parallel OSM PBF + rooftop extractor, WOF SQLite, OpenAddresses/county GIS, GeoNames Wikipedia prominence + IATA codes, custom overlays |
| [`crates/index`](crates/index) | Vertically & horizontally partitioned SQLite schema (`core.db`, `parcels.db`, `buildings.db`, Planet Router v3 `router.db`), parallel in-place `enrich-planet`, `audit` |
| [`crates/engine`](crates/engine) | Thread-local mmap reader pool (`Clone + Send + Sync`), TEXSPACE DFS, Focus-Scoped Lazy AMR Expansion, 4-tier rooftop + condo-stack resolver, compiled 48-tree GBDT ranker + Platt calibration, structured/reverse/autocomplete/nearby/overlay engines |
| [`crates/cli`](crates/cli) | Single `texspace` binary (`pull`, `build*`, `enrich-planet`, `extract-osm-addresses`, `query`, `structured`, `reverse`, `autocomplete`, `nearby`, `batch`, `serve`, `mcp`, `audit`, `eval`, `repl`) |
| [`crates/ffi`](crates/ffi) | Pure-Rust C ABI (`libtexspace_ffi`, `include/texspace.h`) + zero-dependency Python SDK ([`python/texspace`](python/texspace)) |

---

## Reproducing Benchmarks & Tests

```bash
# 65 offline unit & end-to-end integration tests
cargo test --offline

# Inspect shard integrity & cardinality stats
./target/release/texspace audit --db data/global --check

# Re-run the 62-query multi-script global smoke benchmark
python3 scripts/bench_global.py --db data/global --out eval/global_report.md

# Re-run the 470-query blind 6-continent shootout (supports cached offline re-scoring)
python3 scripts/bench_geocoders.py --global-mode \
  --queries eval/global_blind_holdout.json \
  --providers texspace,google,mapbox,arcgis \
  --texspace-db data/global \
  --cache eval/cache/competitors_global.sqlite \
  --report eval/global_blind_shootout.md
```

See [ROADMAP.md](ROADMAP.md) for detailed design notes, full slice breakdowns, and milestone history.

---

## Licensing & Open Data Attribution

- **Engine source code:** Open source (see workspace `Cargo.toml`).
- **Pre-built planet shards (`texspace pull`):** Built exclusively from open geospatial datasets — **Overture Maps Foundation** (`CDLA-Permissive-2.0` / `ODbL-1.0`), **OpenStreetMap contributors** (`ODbL-1.0`), **GeoNames** (`CC-BY-4.0`), **US National Address Database (DOT)** (Public Domain), and **Who's On First / state open GIS portals**. Any public redistribution of pre-built planet shards retains their upstream attributions.
