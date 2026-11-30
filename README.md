<div align="center">

# 🌍 texspace

**Planet-scale & offline mobile rooftop geocoding in pure Rust.**  
From a **4.4 MB offline iOS/Android SDK** (`9.8 MB` RAM) to a **127-shard planet cluster** (`4–16 GB` RAM) · Zero API bills · `0.0%` Hallucination FPR

[![Live Demo](https://img.shields.io/badge/Live_Demo-texspace.dev-10b981.svg)](https://texspace.dev)
[![GitHub Release](https://img.shields.io/github/v/release/nside/texspace?color=38bdf8)](https://github.com/nside/texspace/releases)
[![crates.io](https://img.shields.io/crates/v/texspace.svg)](https://crates.io/crates/texspace)
[![Mobile SDKs](https://img.shields.io/badge/Mobile-iOS_Swift_%2B_Android_Kotlin-10b981.svg)](#mobile-offline-packs--native-sdks-ios--android)
[![MCP](https://img.shields.io/badge/AI_Agents-Native_MCP_+_OpenAPI_3.1-purple.svg)](#ai-agents--mcp-server)
[![Cost](https://img.shields.io/badge/Cost-$0_%2F_1M_queries-brightgreen.svg)](#blind-6-continent-global-shootout)

**[Live Demo &rarr; texspace.dev](https://texspace.dev)** &middot; **[Map &amp; Batch Playground &rarr; texspace.dev/demo](https://texspace.dev/demo)** &middot; **[Pre-Built Releases (7 Platforms) &rarr; GitHub Releases](https://github.com/nside/texspace/releases)** &middot; **[crates.io](https://crates.io/crates/texspace)**

</div>

---

`texspace` is a self-hosted & offline-mobile pure-Rust spatial geocoding engine implementing **TEXSPACE** (*Robust Location Search from Text Queries*, Sengar et al., ACMGIS '07) over **127 planet-wide SQLite shards** (**73.3M** spatial entities, **390.9M** exact rooftop addresses, **750.7M** S2-clustered Tier-2.5 building rooftops across 59 Tier-1 shards, **2.83M** global postal codes, **17,957** IATA airports — **1.21 billion** total spatial records) **plus 17 ultra-compact mobile offline packs** (`5.1–43.6 MB` zstd per metro + `31.7 MB` `world_base.db`).

No Elasticsearch. No Node.js. No `libpostal`. No C++ S2. No API keys, rate limits, or per-query cloud bills. Just one compiled Rust binary or **`4.4 MB` native mobile library** reading mmap'd SQLite files straight off NVMe or flash storage.

### 30-Second Quickstart (Server, Laptop, or Mobile)

```bash
# Option A: Install via crates.io (or download pre-built binaries from GitHub Releases)
cargo install texspace

# Option B: Try ultra-compact offline mobile packs (5.2 MB SF rooftops + 31.7 MB world base — <2s!)
texspace pull --mobile world_base,sf_city --out data/mobile
texspace query --db data/mobile "4865 Mission St Apt 4B, San Francisco, CA 94112" --compact

# Option C: Pull full server shards (161 MB London, 344 MB California, or full 127-shard planet)
texspace pull us_ca --with-buildings --out data/us_ca
texspace query --db data/us_ca "4865 Mission St Apt 4B, San Francisco, CA 94112" --compact
```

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

### Pre-Built Binaries & Mobile SDK Archives ([GitHub Releases](https://github.com/nside/texspace/releases))

Every tagged release (`v0.2.0+`) ships automated, SHA-256 checksummed native builds across **7 platforms** — zero Rust toolchain required:

| Platform | Target / Architecture | Contents |
|---|---|---|
| **Linux (x86_64)** | `x86_64-unknown-linux-gnu` | `texspace` CLI, `libtexspace_ffi.so`, `libtexspace_ffi.a`, `include/texspace.h` |
| **Linux (ARM64)** | `aarch64-unknown-linux-gnu` | `texspace` CLI, `libtexspace_ffi.so`, `libtexspace_ffi.a`, `include/texspace.h` |
| **macOS (Apple Silicon)** | `aarch64-apple-darwin` | `texspace` CLI, `libtexspace_ffi.dylib`, `libtexspace_ffi.a`, `include/texspace.h` |
| **macOS (Intel)** | `x86_64-apple-darwin` | `texspace` CLI, `libtexspace_ffi.dylib`, `libtexspace_ffi.a`, `include/texspace.h` |
| **Windows (x86_64)** | `x86_64-pc-windows-msvc` | `texspace.exe`, `texspace_ffi.dll`, `texspace_ffi.dll.lib`, `include/texspace.h` |
| **iOS & macOS Mobile** | `TexspaceFFI.xcframework.zip` | Universal `ios-arm64` + `ios-arm64_x86_64-simulator` + `macos-arm64_x86_64` |
| **Android Mobile (JNI)** | `texspace-android-jni.zip` | `arm64-v8a`, `armeabi-v7a`, `x86_64` `libtexspace_ffi.so` + JNI C bridge + Kotlin SDK |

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

## How `texspace` Works (Under the Hood)

Traditional geocoders (Pelias/`libpostal`, Nominatim) are **parse-first**: they guess which tokens are `{housenumber, street, city, state, postcode}` *before* looking at geography. One typo, swapped token, or conflicting city (`"4865 Mission St 94112 Oakland"`) misroutes the entire query.

`texspace` flips the architecture on its head by implementing **TEXSPACE** (*Sengar et al., ACMGIS '07*) over **S2 hierarchical spatial geometry** and **vertically + horizontally partitioned mmap SQLite**: intersect geography *first*, resolve ambiguity via spatial coherence, then refine down to exact parcels and building rooftops.

```
Query ──▶ 1. Normalize + Sub-Premise/PO Box + Plus Code / Coordinate Fast-Path
              │
              ▼
    ┌────────────────────────────────────────────────────────────────┐
    │ 2. Planet Router v3 (router.db — <0.3 ms across 127 shards)    │
    │ • RoaringBitmap shard postings (33.5M distinct attributes)     │
    │ • Population + Wikipedia notoriety `top_shards` hints          │
    │ • 4.27M-place global admin & landmark trigram index            │
    └───────────────────────────────┬────────────────────────────────┘
                                    │ routes to top 1–4 shards (thread-local LRU mmap pool)
                                    ▼
    ┌────────────────────────────────────────────────────────────────┐
    │ 3. Spatial-First Subsequence Mapping + In-RAM TEXSPACE DFS     │
    │ • u64-bitmask contiguous subsequences (exact-first short-circ.)│
    │ • Galloping S2 CellUnion intersection in RAM (~0.01 ms)        │
    │ • Signed-bit S2 Hilbert keys for SQLite B-tree range scans     │
    │ • Focus-Scoped Lazy AMR Expansion (typos, suffixes, phonetics) │
    └───────────────────────────────┬────────────────────────────────┘
                                    │ spatially coherent interpretations + conflict masks
                                    ▼
    ┌────────────────────────────────────────────────────────────────┐
    │ 4. 4-Tier Rooftop Resolution (Vertically Partitioned SQLite)   │
    │  Tier 1   parcel / parcel_apn     Exact polygon + condo stack  │
    │  Tier 2   rooftop                 390.9M exact global points   │
    │  Tier 2.5 interpolated_building   750.7M S2-L16 building snaps │
    │  Tier 3   interpolated            Outlier-filtered parity curve│
    └───────────────────────────────┬────────────────────────────────┘
                                    │
                                    ▼
    ┌────────────────────────────────────────────────────────────────┐
    │ 5. Compiled 48-Tree Pure-Rust GBDT (~300 ns) + Platt Calib.    │
    │ • 20-dim feature vector, RankingProfile adjustments            │
    │ • Explicit match_level, unit, conflicting_tokens, 0.0% FPR     │
    └────────────────────────────────────────────────────────────────┘
```

### 1. Zero-ML Normalization, Sub-Premise Extraction & Multimodal Fast-Path (`crates/text`)
- **Direct Coordinates & Plus Codes:** Decimal/DMS coordinates (`51.5034, -0.1276`) and Open Location Codes (`8Q7XMQJ9+X7`) short-circuit in `< 0.5 ms` and enrich via 4-tier reverse geocoding.
- **Sub-Premise & PO Box Intelligence (`unit.rs`):** Extracts canonical `Apt`, `Suite`, `Unit`, `Floor`, `Bldg`, `Room`, `Gate`, `Terminal`, `PH`, `Bsmt`, `#2B`, and `PO Box` into a `unit_mask` excluded from house-number and coverage penalties—while protecting iconic landmarks (`Empire State Building`, `Space Needle`, `Grand Central Terminal`) and 5-digit trailing ZIP codes.
- **Multilingual Grammars:** Pure-Rust CJK hierarchy segmentation (`東京都渋谷区道玄坂二丁目`, `台北101`), German street decompounding (`Friedrichstraße` ↔ `Friedrich Strasse`), Hawaiian ʻokina/kahakō folding, and international postal grammars (`SW1A 2AA`, `M5V 3L9`, `1012 LG`, `47-330`, `33933-644`).

### 2. Planet Router v3 & Thread-Local mmap Pool (`crates/index/src/shard.rs`, `crates/engine/src/router.rs`)
- **127 geographic shards** sit behind a single compact **`router.db` (1.81 GB)** storing compressed `RoaringBitmap` shard postings for all `33.5M` attributes, `top_shards` prominence hints (fusing GeoNames population + `alternateNamesV2` multilingual Wikipedia notoriety + `17,957` IATA airport codes), and a `4.27M`-place global admin/landmark trigram table so misspellings like `"Berlnn"` or `"Londn"` still route to the right shard in `< 1 ms`.
- Each worker thread maintains a fingerprint-validated **LRU pool of mmap'd SQLite handles** (`MAX_OPEN_SHARDS_PER_THREAD = 24`) with bounded in-RAM caches for exact attributes, trigram postings, and admin labels—eliminating lock contention across multi-core `rayon` batches.

### 3. S2 Cell-Union Footprints & In-RAM Spatial DFS (`crates/spatial`, `crates/engine/src/subsequence.rs`)
- Every entity and attribute is represented as a sorted, hole-free **S2 `CellUnion`** (with a Prime-Meridian/pole-safe interior grid cover). Cell IDs are stored in SQLite `WITHOUT ROWID` tables with **sign-bit-flipped 64-bit Hilbert keys** (`cell_id ^ (1u64 << 63)`), turning 2D spherical containment into a single ordered `cell_id BETWEEN range_min AND range_max` B-tree range scan.
- Contiguous query subsequences (`u64` bitmasks) are mapped via **exact-first lookup** (skipping fuzzy trigram scans when exact tokens already cover the query, with a numeric digit lock so `"31st St"` never fuzzy-matches `"41st St"`).
- **TEXSPACE DFS** intersects candidate AMR footprints in RAM via **galloping sorted-union intersection** (`~0.01 ms`). Spatial conflicts emerge automatically without heuristics: in `"4865 Mission St 94112 Oakland"`, `Mission St ∩ 94112` has a non-empty S2 intersection in San Francisco while `Oakland` is disjoint, so `texspace` resolves the exact rooftop (`0 m`) and reports `"conflicting_tokens": ["oakland"]`.

### 4. Focus-Scoped Lazy AMR Expansion (`crates/engine/src/resolve.rs`)
- Following Paper Section 5.5, whenever an interpretation narrows to a compact spatial focus (`< 2.5e-5 sr`, ~1,000 km²) without an exact street/POI hit, `texspace` lazily scans `idx_entities_layer_lat_lon` inside that focus to recover street typos, omitted/wrong street suffixes (`"525 West Saginaw"` → `West Saginaw Way`), split unit letters, **Double Metaphone** phonetic matches (`"Filmore"` ↔ `"Fillmore"`, `"La Joya"` ↔ `"La Jolla"`), and distinctive local POIs—keeping global trigram tables small and fast.

### 5. Vertically Partitioned 4-Tier Rooftop Resolution (`crates/index/src/reader.rs`)
Each shard separates hot search tables (`core.db`) from heavy geometry sidecars (`parcels.db` + `buildings.db`), resolving house numbers in strict precision order with postcode concordance:
1. **Tier 1 — `parcel` / `parcel_apn`:** Exact situs parcel polygon PIP + APN/TMK lookup, with deterministic central-centroid selection for multi-unit condo parcel stacks.
2. **Tier 2 — `rooftop`:** Exact authoritative rooftop address point (`390.9M` global points from Overture, US NAD, OSM UK/IE/KR/ZA/PR, France BAN, AU G-NAF, CA NAR, HI 4-county GIS).
3. **Tier 2.5 — `interpolated_building`:** Outlier-filtered, parity-aware curved polyline interpolation with signed lateral setback, snapped within `45 m` to the nearest real structure (`≥ 35 m²`, preferring buildings over sheds) via a `< 0.1 ms` S2 Level-16 range query over **750.7M building rooftops** (`59` Tier-1 `buildings.db` sidecars).
4. **Tier 3 — `interpolated` & Zero-Hallucination Abstention:** Curved polyline interpolation when no building sidecar covers the block—strictly rejecting impossible house numbers (`999999 Mission St`) and nonexistent streets (`9999 Zyxqwk Blvd`) for **`0.0%` Hallucination FPR**.

### 6. Compiled Pure-Rust GBDT Ranker & Calibrated Confidence (`crates/engine/src/ranker.rs`, `gbdt_model.rs`)
- Every candidate emits a **20-dimensional ranking feature vector** (token coverage, text similarity, exact ratio, layer specificity, prominence, focus compactness, match tier, building snap, directional concordance, dropped-ZIP penalty, provenance, focus bias) scored by a **48-tree depth-3 GBDT compiled directly into static Rust arrays** (`~300 ns` per candidate, zero ML runtime dependencies).
- Top-1 **Platt calibration** converts raw scores into well-calibrated probabilities (**`ECE = 0.034`**, **`Brier = 0.032`**—#1 across all benchmarked geocoders), paired with explicit `match_level`, token diagnostics, and query-time `RankingProfile`s (`balanced`, `delivery`, `real_estate`, `consumer`, `emergency`).
- **Pluggable Private Overlays:** Mount your own depots, clinics, or retail sites (`--overlay my_depots.db`) in milliseconds—instantly searchable across forward, reverse, autocomplete, and relational `nearby` queries with zero base-index rebuilds.

---

## Performance & Hardware Requirements

Measured directly on the live full-planet production node (`texspace.dev`: Hetzner `CPX42`, 8 vCPU AMD EPYC-Genoa, 16 GB RAM, NVMe, all 127 shards + 59 `buildings.db` sidecars = `98 GiB` on disk):

| Metric | Measured Result | Notes |
|---|---:|---|
| **Reverse Geocode (`/v1/reverse`)** | **`1.88 ms` p50** (`19.1 ms` p95) | 127-shard full planet |
| **Prefix Autocomplete (`/v1/autocomplete`)** | **`4.86 ms` p50** (`29.9 ms` p95) | 127-shard full planet |
| **Forward Rooftop Search (`/v1/search`)** | **`13.1 ms` p50** local · **`20.5 ms` p50** cloud VM | 7–16× faster than Google (`90.8 ms`), Mapbox (`173.7 ms`), ArcGIS (`212.9 ms`) |
| **Parallel Batch Throughput (`/v1/batch`)** | **`111 QPS` sustained (`115 QPS` peak)** | **~400K / hour** (~9.6M / day) on one 8-vCPU box |
| **Full-Planet Heap (`RssAnon`)** | **`65 MB` idle** · **`2.0 GB` under 8-core batch** | `3.9 GB` cgroup active memory; extra RAM feeds Linux OS page cache |
| **Single-Query CLI Cold RSS** | **`8.1 MB`** | Single-state `us_ca` parallel batch peaks at `166 MB` RSS |

### Recommended Hardware by Scope

| Scope | Shards / Packs | Min RAM | Recommended RAM | Disk / Flash | Typical Target |
|---|---:|---:|---:|---:|---|
| **Mobile / Edge** (`world_base` + city packs) | 1–5 packs | **`10 MB`** *(9.8 MB dirty / 25 MB RSS)* | `32 – 64 MB` | `16 – 190 MB` *(5–44 MB zstd)* | **iOS, Android, vehicles, drones, rugged field tablets** |
| **Metro / State** (`us_ca`, `gb_lon`, `us_hi`) | 1 | `256 MB` | `512 MB – 1 GB` | `0.2 – 0.8 GB` | Raspberry Pi / `$4/mo` VPS / laptop |
| **Country** (`gb`, `de`, `fr`, `jp`) | 5–8 | `1 GB` | `2 – 4 GB` | `3 – 8 GB` | 2 vCPU VPS (`~$7/mo`) |
| **Continent** (`us` or `eu`) | 30–52 | `2 GB` | `8 GB` | `25 – 35 GB` | 4 vCPU NVMe VPS (`~$15–25/mo`) |
| **Full Planet** (`planet --with-buildings`) | 127 | **`4 GB`** | **`16 GB`** | **`110 GB`** (`98 GiB` raw / `34.3 GB` zstd) | 1× 8-vCPU NVMe VPS (`~$70/mo`, e.g. Hetzner CPX42) |

> **Why so little RAM compared to Nominatim (`64–128 GB`) or Pelias (`64–128 GB`)?** Every shard is a read-only, memory-mapped (`mmap`) SQLite file with Roaring bitmap postings. `texspace` never loads the planet into heap—Linux automatically caches hot B-tree pages in whatever free RAM you give it. **NVMe SSD** is strongly recommended over spinning disks for fast cold-page lookups.

---

## Pre-Built Planet Shards (Cloudflare R2)

Don't want to spend hours ingesting Overture/OSM/GeoNames? Pull verified, zstd-compressed SQLite shards directly from our public Cloudflare R2 CDN (`manifest`: `https://shards.texspace.dev/latest.json`):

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

## Mobile Offline Packs & Native SDKs (iOS & Android)

<p align="center">
  <img src="site/assets/mobile-offline-plate.jpg" alt="texspace offline mobile rooftop geocoding and modular city SQLite data packs" width="760" />
</p>

Cloud geocoding APIs fail in underground garages, rural delivery routes, aircraft cockpits, and air-gapped field ops—and charge per lookup. `texspace` embeds directly inside **iOS**, **Android**, and **edge/embedded** apps using **`libtexspace_ffi` (`4.4 MB`)**, **`9.8 MB` peak dirty memory** (`25.0 MB` RSS across 3 mounted packs), and **17 pre-built mobile offline packs** streamed live from Cloudflare R2 (`https://shards.texspace.dev/mobile/latest.json`) with **zero `router.db` rebuild on device**:

- **Last-Mile Delivery & Fleet Apps:** Resolve exact rooftops & sub-premise units (`Apt 4B`, `Suite 200`) offline in dead zones.
- **Field Service, Utilities & Offline GIS:** Mount private asset/pole/depot overlay packs (`--overlay`) alongside metro packs with zero cellular data egress.
- **Emergency, Aviation & Maritime:** Sub-millisecond offline reverse geocoding (`0.28–1.10 ms`) + all `17,957` IATA airports when networks fail.
- **In-Vehicle, Drones & Robotics:** Link `libtexspace_ffi.a` statically on Linux ARM64, iOS, or Android with zero background daemons.

```bash
# Smart geo-aware pull: pass any GPS lat,lon to auto-pick the user's local city/metro pack
texspace pull --mobile --near 37.7749,-122.4194 --out data/mobile
texspace pull --mobile --near 37.7749,-122.4194 --compact-geo --no-world-base --out data/mobile  # 5.2 MB only!

# Or pull specific packs explicitly (`--list` shows all 17 live packs)
texspace pull --mobile world_base,sf_city --out data/mobile

# Engine auto-mounts all *.db mobile packs in the directory (`multi_pack` mode)
texspace query --db data/mobile "4865 Mission St Apt 4B, San Francisco"
texspace query --db data/mobile "Tour Eiffel, Paris"   # falls through seamlessly to world_base.db
```

| Pack ID | zstd Download | On Disk | Coverage |
|---|---:|---:|---|
| **`world_base`** | **`31.7 MB`** | `91.7 MB` | All 253 countries, 3.4k regions, 41k counties, 53k+ cities, 17,957 IATA airports & iconic landmarks |
| **`honolulu` / `sf_city`** | **`5.1 – 5.2 MB`** | `16.0 MB` | 100% full rooftop addresses (`196k` / `245k` exact rooftops) |
| **`austin` / `seattle` / `berlin` / `amsterdam`** | **`9.4 – 11.1 MB`** | `29 – 41 MB` | Parity-aware chord-thinned metro rooftops (`<= 15m` max deviation) |
| **`miami` / `sydney` / `chicago` / `toronto`** | **`13.6 – 18.2 MB`** | `47 – 70 MB` | Full metro streets, POIs, postcodes & compact rooftops |
| **`tokyo` / `paris` / `nyc_metro` / `sf_bay` / `la_metro`** | **`21.2 – 35.7 MB`** | `68 – 119 MB` | Megacity rooftops (`393k – 1.19M` kept anchors representing up to `3.09M` addresses) |
| **`london`** | **`43.6 MB`** | `189.8 MB` | Greater London rooftops + full 7-char UK postcodes (`SW1A 1AA`) |

**iOS / macOS (Swift Package — [`mobile/ios/`](mobile/ios/), zero external zstd deps, pre-compiled `TexspaceFFI.xcframework.zip` on [Releases](https://github.com/nside/texspace/releases)):**
```swift
import Texspace

let manager = try TexspacePackManager(packsDirectory: packsDir)
// Smart geo-download: resolves user's GPS -> local metro pack + world_base, SHA-256 verifies,
// unpacks with built-in pure-Rust zstd, LRU-evicts old cities, and returns a ready engine:
let (engine, _) = try await manager.ensureEngine(forLat: 37.7749, lon: -122.4194)
let hits = try engine.search("4865 Mission St Apt 4B, San Francisco", options: .init(limit: 3))
let rev  = try engine.reverse(lat: 48.8584, lon: 2.2945) // 0.28ms via world_base.db
```

**Android (Kotlin + JNI — [`mobile/android/`](mobile/android/), zero external zstd deps, pre-compiled `texspace-android-jni.zip` on [Releases](https://github.com/nside/texspace/releases)):**
```kotlin
import dev.texspace.*

val manager = TexspacePackManager(File(context.filesDir, "texspace_packs"))
val (engine, _) = manager.ensureEngine(lat = location.latitude, lon = location.longitude)
engine.use { geo ->
    val hits = geo.search("221B Baker St, London")
    val rev  = geo.reverse(lat = 51.52376, lon = -0.15847)
}
```

- **Build custom city packs:** Extract any custom bounding box in seconds directly from existing shards via `texspace pack-mobile metro --from data/global --id my_city --bbox ...` — see [`mobile/README.md`](mobile/README.md).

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
# 68 offline unit & end-to-end integration tests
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

## Roadmap

- **Shipped — Mobile Offline Data Packs & Native iOS/Android SDKs:** 17 live R2 mobile packs (`5.1–43.6 MB` zstd metros + `31.7 MB` `world_base.db` global gazetteer), router-less multi-pack engine (`9.8 MB` peak memory), Swift Package (`XCFramework`), and Android Kotlin/JNI SDK (`mobile/`).
- **Next — Browser WASM & DuckDB Spatial Extension:** `texspace-wasm` for client-side browser geocoding against mobile packs and a native DuckDB extension (`texspace_geocode(addr)`) for multi-million-row SQL enrichment without HTTP round trips.
- **Planned — Automated Monthly Shard Freshness & Binary Diffs:** Scheduled `vYYYY.MM` releases tracking upstream Overture Maps & OpenStreetMap with small binary diffs for edge/mobile updates.
- **Planned — Deeper Open POI Recall & Optional Parcel Sidecars:** Expanded Wikidata/Overture Places prominence and regional APN/TMK cadastral polygon packs (`parcels.db`).

---

## Licensing & Open Data Attribution

- **Engine source code:** Open source (see workspace `Cargo.toml`).
- **Pre-built planet shards (`texspace pull`):** Built exclusively from open geospatial datasets — **Overture Maps Foundation** (`CDLA-Permissive-2.0` / `ODbL-1.0`), **OpenStreetMap contributors** (`ODbL-1.0`), **GeoNames** (`CC-BY-4.0`), **US National Address Database (DOT)** (Public Domain), and **Who's On First / state open GIS portals**. Any public redistribution of pre-built planet shards retains their upstream attributions.
