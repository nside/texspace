# texspace Roadmap: Building the World's Best Geocoder

> **Thesis:** Traditional geocoders (Pelias/`libpostal`, Nominatim) parse noisy text into rigid fields *before* checking geography—so a single typo, swapped token, or conflicting city sends the query to the wrong state. **TEXSPACE** flips the pipeline: intersect hierarchical **S2 spatial footprints first**, resolve ambiguity through spatial coherence, then refine down to **exact parcel polygons → rooftop addresses → building-snapped interpolation**—all in pure Rust + partitioned SQLite with zero heavy runtime dependencies.

---

## Current Verified Baseline (Phases 1–8 Global Planet Edition — Shipped)

### 0. Full-Planet 127-Shard Global Index (`data/global/`) & 4-Way Strictly Blind 6-Continent Shootout (`eval/global_blind_holdout.json`, 470 queries)

Built 100% locally covering **100% of inhabited Earth (`127` shards, `73,294,294` spatial entities, `390,880,453` exact global rooftop addresses [including +6.70M OSM UK/IE/KR/ZA/PR rooftops], `750,683,811` Tier-2.5 S2-clustered building rooftops across 59 Tier-1 shards, `33,525,502` distinct attributes, `4,271,653` global admin & notable landmark places, `17,957` IATA commercial airports, `2,829,331` authoritative global postal codes, `104.9 GB` raw / `34.3 GB` zstd on Cloudflare R2 + `1.81 GB` Planet Router v3)** from Overture `2026-11-18.0` (`divisions`, `transportation`, `addresses`, `places`, `buildings`) + OpenStreetMap + GeoNames Wikipedia/IATA + UK OS Code-Point Open.

Evaluated strictly blind across 30+ countries & all 6 continents with **zero country/region bias** (`--global-mode`, `eval/global_blind_shootout.md` and text-only `eval/global_blind_text_only.md`):

| Metric | `texspace` (127 shards) | Google Maps | ArcGIS World | Mapbox v6 |
|---|---:|---:|---:|---:|
| **Top-1 Pass — All 440q (95% CI)** | **96.4%** (94.2–97.7%) | 92.5% (89.7–94.6%) | 91.6% (88.6–93.8%) | 85.9% (82.3–88.9%) |
| **Top-1 Pass — Text-Only 416q** | **96.2%** (93.8–97.6%) | 93.3% (90.4–95.3%) | 95.2% (92.7–96.9%) | 90.9% (87.7–93.3%) |
| **Top-3 Pass / MRR (440q)** | **97.3% / 0.968** | 93.2% / 0.928 | 94.3% / 0.928 | 88.2% / 0.870 |
| **Spatial Error ≤10m / P50 / P75 / P90** | **85.0% / 0.0m / 0.0m / 139m** | 63.9% / 4.7m / 18.4m / 346m | 67.3% / 0.4m / 19.8m / 779m | 63.6% / 1.5m / 42.2m / 5.39km |
| **False Fallback (>2.5 km, ↓)** | **2.0% (#1)** | 5.7% | 4.0% | 4.8% |
| **Calibration ECE / Brier (↓)** | **0.034 (#1) / 0.032 (#1)** | 0.193 / 0.120 | 0.040 / 0.048 | 0.285 / 0.224 |
| **Hallucination FPR (30 neg, ↓)** | **0.0% (#1)** | **0.0%** | 30.0% | 6.7% |
| **Head-to-Head vs `texspace` (440q)** | — | **29–12** (`p=0.0115 *`) | **33–12** (`p=0.0025 **`) | **55–9** (`p=3.54e-9 ***`) |
| **Latency p50 / p95** | **13.1 / 59.7 ms** | 90.8 / 121.8 ms | 212.9 / 998.9 ms | 173.7 / 307.3 ms |
| **Cost / 1M Queries** | **$0 (self-hosted)** | $5,000 | $40–$500 | $750–$5,000 |

- **62-Query 6-Continent Smoke Check (`eval/global_report.md`):** **60/62 (96.8%)** at warm FFI **`p50 = 3.88 ms` / `p95 = 30.88 ms`** across 127 shards (`73.29M` entities).
- **479-Query Global Dev Suite (`eval/global_dev_report.md`):** **`98.4%` Top-1** (`100%` landmarks, `86.0% ≤ 10m`, `P50 = 0.0m`, `P75 = 0.0m`, `P90 = 30.8m`, `0.0%` Hallucination FPR, Brier `0.026`).

Measured on the vertically + horizontally partitioned California + Hawaii index (`data/index/`: `ca/core.db` 1111 MB + `ca/parcels.db` 75 MB + `ca/buildings.db` 949 MB [16.35M Overture rooftops] + `hi/core.db` 42.5 MB [378k official 4-county GIS rooftops across Oahu, Maui, Kauai, Big Island] + `hi/parcels.db` 0.5 MB + `hi/buildings.db` 20 MB [356k rooftops] + `router.db` v2 RoaringBitmap; full CA+HI core+parcels build ~21s):

### 1. Strictly Blind Third-Party CA+HI Holdout (`eval/ca_hi_blind_holdout.json`, 300 queries — zero records ingested)

Sourced from 5 independent government GIS registries (CDE Schools, LA Building Permits, DataSF Businesses, HI DOH OHCA, HI HHFDC) + 30 adversarial unmatchables (`eval/blind_holdout_report.md`):

| Metric | `texspace` | ArcGIS (Esri) | Google Maps | Mapbox v6 | Pelias (Geocode Earth) |
|---|---:|---:|---:|---:|---:|
| **Top-1 Pass (95% CI)** | **94.4%** (91.0–96.6%) | 95.2% (91.9–97.2%) | 90.0% (85.8–93.0%) | 89.3% (85.0–92.4%) | 64.4% (58.6–69.9%) |
| **Top-3 Pass / MRR** | **94.8% / 0.946** | 95.6% / 0.954 | 90.4% / 0.902 | 89.6% / 0.894 | 64.4% / 0.644 |
| **Median / P90 / P95 Tail** | **21.8m / 161.6m / 360.4m (#1 P95)** | 7.7m / 90.2m / 404.9m | 27.3m / 247.6m / 2.05km | 18.3m / 396.3m / 4.28km | 66.3m / 135km / 753km |
| **Calibration ECE / Brier (↓)** | **0.033 / 0.036 (#1)** | 0.029 / 0.037 | 0.128 / 0.072 | 0.199 / 0.125 | 0.217 / 0.169 |
| **Hallucination FPR (30 neg, ↓)** | **0.0% (#1)** | 6.7% | 3.3% | 3.3% | 3.3% |
| **Head-to-Head vs `texspace`** | — | 5–7 (tie, `p=0.77`) | **19–7** (`p=0.029 *`) | **19–5** (`p=0.0066 **`) | **83–2** (`p=1.9e-22 ***`) |
| **Latency p50 / p95** | **5.2 / 33.2 ms** | 196.5 / 1000.5 ms | 143.9 / 195.7 ms | 201.6 / 453.4 ms | 232.0 / 283.9 ms |
| **Cost / 1M Queries** | **$0 (self-hosted)** | $40–$500 | $5,000 | $750–$5,000 | $500–$1,000 |

### 2. Seeded CA+HI Multi-Slice Benchmark (`eval/ca_hi_benchmark.json`, 480 queries — `eval/competitor_report_480.md`)

| Metric | `texspace` | ArcGIS (Esri) | Mapbox v6 | Google Maps | Pelias (Geocode Earth) |
|---|---:|---:|---:|---:|---:|
| **Top-1 / Top-3 Pass** (450 std) | **98.0% / 99.1%** | 96.4% / 97.8% | 94.2% / 95.3% | 92.4% / 92.4% | 62.9% / 63.3% |
| **P90 / P95 Spatial Tail** | **39.2m / 103.9m** | 240m / 1.13km | 405m / 1.90km | 497m / 1.64km | 475km / 3752km |
| **False Fallback (>2.5 km)** | **0.0%** | 1.0% | 1.0% | 1.5% | 28.5% |
| **APN / TMK Parcel Lookup** (30q) | **100.0%** | 0.0% | 0.0% | 0.0% | 0.0% |
| **Head-to-Head vs `texspace`** | — | 14–7 (`p=0.19`) | **23–6** (`p=0.0023 **`) | **32–7** (`p=7.0e-5 ***`) | **161–3** (`p=6.3e-44 ***`) |
| **Latency p50 / p95** | **3.0–3.8 / 22.8 ms** | 233 / 1002 ms | 206 / 361 ms | 146 / 191 ms | 234 / 308 ms |

### 3. Reverse, Autocomplete & Bulk Throughput (`eval/reverse_autocomplete_report.md`)
- **Reverse Geocoding (200 blind coords, native FFI):** `0.74 ms` p50 / `1.32 ms` p95 / `1.85 ms` p99, **96.5% ≤ 150m**, **97.0% label agreement**, `23.9m` median error.
- **Autocomplete (160 CA+HI queries, native FFI):** `2.41 ms` p50 / `8.20 ms` p95, **82.5% Top-5 recall @ 12 chars**, **78.1% Mean Keystrokes Saved**.
- **Parallel Bulk Batch (`texspace batch --threads 0`):** **435 q/s (`26,108 addr/min`)** on a single laptop.

---

## North Star Targets

| Dimension | Target |
|---|---|
| **Accuracy (Blind Global Holdout)** | Beat Google Maps & Mapbox on independent third-party address, POI, intersection, and messy-query benchmarks (`>98.5%` Top-1 `<100m` on US/EU/JP/AU) |
| **Silent False Fallback Rate** | `< 0.1%` (explicit `fallback_*` match levels + calibrated confidence ECE `< 0.03`) |
| **Latency** | `< 2 ms` p50 / `< 10 ms` p99 single-region; `< 15 ms` p99 planet-scale |
| **Coverage** | Global rooftops, parcels, buildings, POIs, intersections, highways, mileposts, and non-Latin scripts |
| **Freshness** | Daily OSM diffs + monthly Overture + quarterly parcel hot-swaps with zero downtime |
| **Deployment** | Runs identically as an embedded Rust/Python/C/WASM library, single-node CLI/API, or horizontally sharded global cluster |

---

## Phase 1: Sub-2ms Engine & Spatial-First Fuzzy Rescue

*Close the two engine misses exposed by Google/Mapbox/ArcGIS on the 480-query suite and cut latency ~10×.*

- [x] **1.1 Exact-First Fuzzy Short-Circuit** (`crates/engine/src/subsequence.rs`)
  - Shipped exact-first cover suppression + cross-boundary street-suffix/state/place guards + numeric digit lock (`"31st st"` never fuzzy-matches `"41st st"`) + 1–4 digit house-number protection; p50 latency dropped from **18.5 ms → 3.7 ms** (`4.9×` faster).
- [x] **1.2 Focus-Scoped Lazy AMR Expansion (Streets + POIs)** (`crates/engine/src/resolve.rs`, `crates/index/src/reader.rs`)
  - Shipped paper-aligned lazy local rescue (`idx_entities_layer_lat_lon`) inside compact S2 focuses (`< 2.5e-5 sr`): handles local street typos, suffix-omitted/wrong-suffix stems (`"525 West Saginaw"` → `West Saginaw Way`, `"4140 North Augusta Ave"` → `North Augusta Street`), split unit letters (`"717 B"`), sibling-segment anchor pooling, directional concordance (`W` vs `E`), outlier-filtered curved polyline interpolation with rooftop setback preservation, and distinctive-token-guarded local POI rescue (`Campus`/`Landmark`/`Venue`) at **0.0% hallucination FPR**.
- [x] **1.3 Phonetic & Compound-Token Rescue** (`crates/text/src/phonetic.rs`, `crates/engine/src/subsequence.rs`, `crates/engine/src/resolve.rs`)
  - Shipped pure-Rust Double Metaphone (`"Filmore"` ↔ `"Fillmore"`, `"Shwartz"` ↔ `"Schwartz"`, `"La Joya"` ↔ `"La Jolla"`, `"San Hose"` ↔ `"San Jose"`) inside focus-scoped street & POI rescue, plus zero-extra-roundtrip batched compound split/merge lookup (`"SanFrancisco"` → `"san francisco"`, `"ElCamino"` → `"el camino"`, `"de la vina"` → `"delavina"`).
- [x] **1.4 Unexplained-Location-Token Penalty** (`crates/engine/src/resolve.rs`)
  - Shipped cross-shard 5-digit ZIP detection + `dropped_zip_penalty` (`-2.8`), directional concordance (`+0.9` / `-3.2`), and WOF/OSM provenance tie-breaking (`100.0%` on `blind_conflicting` and `conflicting_city`).
- [x] **1.5 Persistent Thread-Local Reader Pool & Hot In-Memory Caches** (`crates/engine/src/router.rs`, `crates/index/src/reader.rs`, `crates/index/src/shard.rs`)
  - Shipped fingerprint-validated `thread_local!` persistent `RouterReader`/`IndexReader` pool (making `TexspaceEngine` `Clone + Send + Sync`) + bounded in-RAM caches for exact attributes, Roaring trigram postings, WOF labels, and router shard lookups (`0.74 ms` reverse p50, `2.41 ms` autocomplete p50, `3.0 ms` forward p50, `0.01 ms` TEXSPACE DFS p50).

---

## Phase 2: Full Product API Surface

*Move beyond single forward text search to cover every production geocoding workflow.*

- [x] **2.1 Reverse Geocoding (`/v1/reverse`, `texspace reverse`)** (`crates/engine/src/reverse.rs`, `crates/cli/src/serve.rs`)
  - Shipped 4-tier sub-6ms partitioned reverse geocoder: shard bbox routing → exact WKB point-in-polygon parcel match (`parcels.db` `idx_parcels_lat_lon`, `0.0m` + APN + polygon GeoJSON) → nearest exact address point (zero-extra-index `addresses` primary-key seeks via nearby streets) → nearby POIs & nearest street polyline → full WOF enclosing admin hierarchy (`neighbourhood`, `locality`, `postalcode`, `region`, `country`).
- [x] **2.2 Sub-3ms Typeahead / Autocomplete (`/v1/autocomplete`, `texspace autocomplete`)** (`crates/engine/src/autocomplete.rs`, `crates/cli/src/serve.rs`)
  - Shipped SQLite B-tree prefix scan (`attributes(norm)` + `router.db` `attr_shards` prefix routing) + S2 viewport/focus bias + incremental address prefix mode (`"4865 Miss"` + SF focus → `"4865 Mission Street"` parcel; `"San Fran"` in `1.75 ms`; `"Honol"` in `2.37 ms`).
- [x] **2.3 Structured & Hybrid Search (`/v1/search/structured`, `texspace structured`)** (`crates/engine/src/structured.rs`)
  - Shipped GET/POST `/v1/search/structured` accepting `address`, `housenumber`, `street`, `unit`, `locality`, `region`, `postalcode`, `country`, `apn` with field-concordance scoring, automatic messy-field TEXSPACE recovery, and explicit `field_conflicts`.
- [x] **2.4 High-Throughput Parallel Bulk Geocoder (`texspace batch`, `POST /v1/batch`)** (`crates/cli/src/main.rs`, `crates/cli/src/serve.rs`)
  - Shipped multi-threaded `rayon` streaming pipeline supporting CSV (auto-detecting query column and appending geocoded columns) and NDJSON (`--threads N`, `--compact`, `--profile`, `--stats` -> `435 q/s` / `26,108 addr/min` on one laptop) plus `POST /v1/batch` (up to 10,000 queries/request).
- [x] **2.5 Relational & Spatial-Natural-Language Queries (`/v1/nearby`, `texspace nearby`)** (`crates/engine/src/relational.rs`)
  - Shipped Paper Section 7 proximity & directional spatial engine parsing `"hospitals within 2km of SFO"`, `"coffee near 4865 Mission St"`, and `"200m north of Market and Castro"` with S2/bbox scanning, category/phonetic matching, `±55°` directional bearing cones, and projected directional offsets.
- [x] **2.7 Agent-Friendly API & Native Stdio MCP Server (`texspace mcp`, `/openapi.json`, `/llms.txt`, `/v1/meta`)** (`crates/cli/src/mcp.rs`, `crates/cli/src/serve.rs`)
  - Shipped native pure-Rust MCP JSON-RPC 2.0 server exposing 7 read-only annotated tools (`geocode_search`, `geocode_structured`, `geocode_reverse`, `geocode_autocomplete`, `geocode_nearby`, `geocode_batch`, `index_info`), plus OpenAPI 3.1, `/llms.txt`, `?format=compact` (~70% smaller payloads), and structured JSON error envelopes.
- [x] **2.6 Sub-Premise & Secondary Unit Intelligence** (`crates/text/src/unit.rs`, `crates/engine/src/resolve.rs`, `crates/engine/src/structured.rs`, `crates/index/src/reader.rs`)
  - Shipped canonical `Apt`, `Suite`, `Unit`, `Floor`, `Bldg`, `Room`, `Lot`, `Space`, `Gate`, `Terminal`, `PH`, `Bsmt`, `#2B`, and `PO Box` extraction with landmark/ZIP protection, explicit `match_level = "po_box"`, `unit` response field across CLI/HTTP/MCP/compact/Pelias, and deterministic multi-unit condo parcel stack resolution (`blind_multi_unit` rose to **97.1%**).
- [x] **2.8 Interactive Hosted Web Demo & Batch Geocoder UI** (`crates/cli/src/demo.html`, `crates/cli/src/serve.rs`, `Dockerfile`)
  - Embedded dark-mode MapLibre GL web app directly inside `texspace serve` at `/` with live sub-2ms autocomplete, map-click reverse geocoding, 10,000-row drag-and-drop CSV parallel batch geocoding with QPS/p50/p95 telemetry and CSV/GeoJSON export, CORS middleware, and auto-pulling `Dockerfile`.

---

## Phase 3: Authoritative Global Data Moat & Rooftop Precision

*Data quality and completeness determine 70% of real-world geocoding accuracy.*

- [x] **3.1 Overture Maps Planet Ingestion Pipeline** (`crates/ingest/src/overture.rs`, `scripts/build_global.py`, `scripts/build_global_buildings.py`)
  - Shipped global S3 DuckDB + pure-Rust streaming ingestion across all 127 shards for Overture `Divisions`, `Transportation`, `Addresses` (`384.2M`), `Places` (with iconic landmark & `names.common` support), and `Buildings` (`750.7M` rooftops across 59 Tier-1 shards).
- [x] **3.2 Authoritative National Address & OSM Rooftop Feeds** (`texspace extract-osm-addresses`, `scripts/rebuild_osm_enriched_shards.py`)
  - Integrated US NAD, France BAN, Australia G-NAF, Canada NAR, UK OS Code-Point Open (1.99M postcodes), Hawaii 4-county GIS rooftops, plus **+6.70M** OSM rooftop addresses filling zero-address Overture regions across UK (`5.69M`), Ireland (`422k`), South Korea (`402k`), Puerto Rico (`97k`), and South Africa (`90k`) — **`390.9M` total global exact rooftop addresses**.
- [x] **3.3 Tier-2.5 Global Building-Snapped Rooftop Interpolation** (`crates/ingest/src/buildings.rs`, `crates/index/src/builder.rs`, `crates/index/src/reader.rs`, `scripts/build_global_buildings.py`)
  - Shipped vertically partitioned S2 Level-16 Hilbert-clustered `buildings.db` sidecars across **59 Tier-1 global metro/country shards (`750,683,811` rooftops, `42.5 GB` raw)** — live in US top 22 states, UK, Ireland, Germany, France, Benelux, Switzerland, Austria, Italy, Spain/Portugal, Poland, Nordics, Canada, AU/NZ, Japan, South Korea, Taiwan/HK, Singapore/Malaysia, Mexico (`78.7M`), and Brazil (`69.4M`).
- [ ] **3.4 Multi-Source Entity Conflation & Provenance**
  - Deterministic spatial + lexical deduplication across OSM, Overture, OA, NAD, WOF, GeoNames, and Foursquare OS Places—producing stable canonical IDs, merged aliases, and full source provenance.
- [x] **3.5 Global Wikipedia Prominence, Multilingual Landmarks & IATA Airport Codes** (`scripts/extract_geonames_wiki_and_iata.py`, `scripts/stage_overture_multilingual_landmarks.py`, `crates/ingest/src/geonames.rs`, `crates/index/src/shard.rs`)
  - Fused GeoNames population + `alternateNamesV2` multilingual Wikipedia notoriety (`69,613` cities), injected `111,548` Wikipedia landmarks + **17,957 official IATA commercial airport codes** (`SFO`, `JFK`, `LHR`, `HND`, `DXB`, `SYD`) + `84,183` iconic Overture landmarks + bare CJK city stems (`台北市` → `台北`).

---

## Phase 4: Learned-to-Rank (LTR) & Calibrated Honesty

*Replace hand-tuned heuristics with a fast, calibrated ML ranker that never lies about match quality.*

- [x] **4.1 Rich Ranking Feature Extractor** (`crates/engine/src/ranker.rs`, `crates/engine/src/resolve.rs`)
  - Shipped 20-dimensional `RankFeatures` vector per candidate (coverage ratio, uncovered tokens, avg/min text similarity, exact AMR ratio, AMR count, layer specificity, popularity, spatial focus compactness, match tier flags, building snap, intersection, focus-rescue, directional concordance, dropped ZIP, provenance, focus bias, unresolved house number) + `--dump-features` on `texspace batch`.
- [x] **4.2 Pure-Rust Compiled GBDT Ranker** (`scripts/train_ranker.py`, `crates/engine/src/gbdt_model.rs`)
  - Trained 48-tree depth-3 GBDT offline on 1,360 strictly leak-free synthetic CA+HI queries (`Val AUC = 0.9920`, zero blind-holdout overlap) and compiled directly into static pure-Rust `GbdtNode` arrays (`~300 ns` inference per candidate, zero external/ML runtime deps).
- [x] **4.3 Calibrated Confidence Scores** (`crates/engine/src/ranker.rs`, `scripts/train_ranker.py`)
  - Shipped Top-1 Platt calibration blended with monotonic score shrinkage (`Top-1 val ECE = 0.0288`, blind-holdout `ECE = 0.032` vs Google `0.128`, Mapbox `0.199`, Pelias `0.217`, and `0.0%` hallucination FPR).
- [x] **4.4 Explicit Match Diagnostics & Zero Silent Fallbacks** (`crates/engine/src/resolve.rs`, `crates/engine/src/lib.rs`)
  - Shipped structured `match_level` (`parcel_apn`, `parcel`, `rooftop`, `interpolated_building`, `interpolated`, `intersection`, `poi`, `street`, `neighbourhood`, `postalcode`, `locality`, `region`, `fallback_postalcode`, `fallback_locality`, `fallback_region`), plus `matched_tokens`, `unmatched_tokens`, and `conflicting_tokens`.
- [x] **4.5 Domain-Specific Ranking Profiles** (`crates/engine/src/lib.rs`, `crates/engine/src/resolve.rs`)
  - Shipped selectable query-time `RankingProfile`: `balanced`, `delivery`, `real_estate`, `consumer`, and `emergency` across CLI, HTTP, MCP, C FFI, and Python SDK.

---

## Phase 5: Worldwide Multi-Script & International Grammars

*Achieve Tier-1 quality beyond US/English across every major script and addressing system.*

- [x] **5.1 Non-Space-Delimited Script Segmentation** (`crates/text/src/normalize.rs`)
  - Shipped pure-Rust CJK hierarchy segmentation (`東京都渋谷区道玄坂二丁目` → `["東京都", "渋谷区", "道玄坂", "2"]`), Kanji numeral folding, and Traditional `臺`→`台` unification with zero external NLP dependencies.
- [x] **5.2 Cross-Script Transliteration & Dual-Script Indexing** (`crates/ingest/src/overture.rs`, `crates/ingest/src/geonames.rs`, `crates/index/src/shard.rs`)
  - Shipped dual-script indexing (`admin_attrs` + `router.db` v3) for CJK, Hangul, Cyrillic, Arabic, Hebrew, Greek, and Latin aliases so `"東京駅"` and `"Tokyo Station"` resolve to the same canonical entity (`9m` error).
- [x] **5.3 Per-Country Normalization & Postal Grammars** (`crates/text/src/normalize.rs`, `crates/engine/src/subsequence.rs`, `crates/engine/src/resolve.rs`, `crates/index/src/reader.rs`)
  - Shipped European/LatAm/Nordic/Dutch/Polish/Turkish street canonicalization & compound-word splitting (`Bahnhofstraße` ↔ `Bahnhof Strasse`), full alphanumeric + 4/5/6-digit + split international postal grammars (`SW1A 2AA`, `M5V 3L9`, `1012 LG`, `47-330`, `33933-644`, `8001`), and postcode-concordant rooftop/interpolation resolution (`100%` UK postcodes, `100%` postal conflicts, `97.6%` EU rooftops on blind holdout).
- [x] **5.4 Non-Standard & Transport Addressing** (`crates/text/src/coords.rs`, `crates/engine/src/lib.rs`)
  - Shipped pure-Rust Open Location Code (Plus Codes, `100%` blind holdout) and direct decimal/DMS lat/lon parsing (`100%` blind holdout).

---

## Phase 6: Planet-Scale Partitioning, Live Freshness & Deployment

*Scale seamlessly from a 20 MB embedded island shard to the entire planet.*

- [x] **6.1 Planet-Scale Shard Router (`router.db` v3)** (`crates/index/src/shard.rs`, `crates/index/src/schema.rs`, `crates/engine/src/router.rs`)
  - Shipped v3 `router.db` (`1.76 GB` across **127 planet shards**, built in `47.5s`) combining compressed `RoaringBitmap` shard postings, `top_shards` prominence hints, and a 3.78M-place globally prominence-sorted admin/landmark trigram index (`"Berlnn"` / `"Londn"` routed in `< 1 ms`).
- [x] **6.2 Predictable Two-Tier Memory Architecture** (`crates/engine/src/router.rs`, `crates/index/src/reader.rs`)
  - Shipped LRU-bounded per-thread shard handle pool (`MAX_OPEN_SHARDS_PER_THREAD = 24`) with adaptive planet-scale SQLite `mmap` + cache budgets (`512 MB` mmap / `16 MB` cache per active shard) sustaining `5–11 ms` warm p50 across 127 shards / 73.1M entities.
- [x] **6.3 In-Place Parallel Enrichment & Incremental Freshness** (`texspace enrich-planet`, `scripts/build_global.py`, `scripts/enrich_global_postcodes.py`)
  - Shipped `texspace enrich-planet` (parallel Rayon SQLite WAL enrichment across all 127 shards in `7–8s` for city population backfills and Wikipedia-notable landmarks) plus cached Overture + GeoNames + OS Code-Point Open staging pipelines.
- [x] **6.4 Embedded C FFI & Zero-Dep Python SDK** (`crates/ffi`, `crates/ffi/include/texspace.h`, `python/texspace/__init__.py`)
  - Shipped pure-Rust C ABI `cdylib` (`libtexspace_ffi.dylib`/`.so`) + C header + zero-dependency `ctypes` Python SDK (`TexspaceEngine` supporting `.search()`, `.structured()`, `.reverse()`, `.autocomplete()`, `.nearby()`, `.batch()`, `.meta()`, and private overlays). Node.js (`napi-rs`) and WASM remain future expansions.

---

## Phase 7: Industry-Surpassing Gold-Standard Evaluation Suite

*Match and surpass Mapbox `address-evaluator`, Pelias `acceptance-tests`, USPS CASS component audits, and Goldberg/Zandbergen spatial-accuracy benchmarks—eliminating self-sampled data bias.*

- [x] **7.1 Strictly Independent Blind Holdout Datasets (Zero Data Leakage)** *(CA+HI 300q [ca_hi_blind_holdout.json](eval/ca_hi_blind_holdout.json) + Global 6-Continent 470q [global_blind_holdout.json](eval/global_blind_holdout.json) shipped)*
  - Built versioned, SHA-256 checksummed benchmark corpora from sources **never ingested into `texspace`** (CA+HI) and disjoint strictly-blind global splits (`eval/global_dev.json` vs untouched `eval/global_blind_holdout.json`):
    1. **Authoritative Civic / Assessor Holdouts:** external county assessor situs rolls, MLS real-estate listings, municipal building permits, registered business/school/fire-station registries (tests true missing-data recall and rooftop accuracy without OSM/WOF sampling bias).
    2. **Urban / Suburban / Rural Stratification:** explicit slices for dense urban blocks, suburban tracts, and rural highways/long-block interpolation (where commercial geocoders diverge most).
    3. **911 / PSAP & Emergency Intersections:** real dispatch-style cross-streets (`and`, `&`, `/`, `@`, `corner of`, dropped directionals, highway mileposts/exits).
    4. **Real Messy Human Queries:** anonymized typos (edit-1, edit-2, keyboard fat-finger), phonetic misspellings (`"La Joya"` → `La Jolla`, `"Filmore"` → `Fillmore`), space-merged/split words (`"SanFrancisco"`), multi-unit sub-premises (`Apt`/`Ste`/`Bldg`/`#`), and truncated autocomplete prefixes.
    5. **Negative / Unmatchable ("Abstention") Slice:** fake/non-existent streets, impossible house numbers (`999999 Mission St`), gibberish, and out-of-region queries—requiring low confidence or explicit abstention rather than high-confidence hallucinations.
- [x] **7.2 Industry-Standard & Surpassing Metrics** *(shipped in [bench_geocoders.py](scripts/bench_geocoders.py))*
  - **Full Spatial Error CDF:** `% ≤ 10m`, `25m`, `50m`, `100m`, `250m`, `500m`, `1km`, `2.5km`, `10km`.
  - **Continuous Error Quantiles:** Median (`P50_m`), `P75_m`, `P90_m`, `P95_m`, `P99_m`, `MAE`, and `RMSE` (both matched-only and penalized overall).
  - **Risk–Coverage & Abstention Metrics:** Precision@Coverage (AURC), Silent False-Fallback Rate (`> 2.5 km` on street queries), False Positive Rate on unmatchables, and Confidence Calibration (**ECE** & **Brier Score**).
  - **Structured Component Accuracy (CASS-style):** exact component match rates for `housenumber`, `street`, `unit`, `locality`, `region`, `postcode`, and `country` (beyond raw lat/lon).
  - **Statistical Rigor:** **Bootstrap 95% confidence intervals** on accuracy and **exact McNemar paired significance tests (`p-value`)** for every head-to-head comparison against competitors.
  - **Task-Specific Benchmarks:** Reverse geocoding (parcel PIP hit rate, rooftop exact match, admin-border edge accuracy) and Autocomplete (**Mean Keystrokes Saved** + Top-3 recall at prefix lengths 5, 8, 12, 16).
  - **Operational & Cost Efficiency:** Warm single-thread p50/p95/p99, sustained multi-client QPS (`1, 4, 16, 64` concurrency), cold-start time, RSS memory per 1M addresses, and **cost per 1M queries** (`$0` self-hosted vs commercial list pricing).
- [x] **7.3 Global Multi-Country Competitor Matrix** (`eval/global_blind_shootout.md`, `eval/global_blind_text_only.md`)
  - Verified strictly blind head-to-head across 30+ countries and 6 continents (`--global-mode`, zero country/region bias) against **Google Maps**, **ArcGIS World**, and **Mapbox v6** with persistent SQLite caching (`eval/cache/competitors_global.sqlite`).
- [ ] **7.4 Adversarial Fuzzing, Latency SLOs & Regression-Lock Flywheel**
  - Property-based fuzzing for worst-case DFS branching, malformed Unicode, adversarial long inputs, and memory bounds; hard CI gates on accuracy (`--baseline --max-drop-pct`), `p99` latency, and statistical non-regression.
  - Every blind-holdout miss or competitor loss automatically distills into a minimal hermetic test in [crates/engine/tests/regression.rs](crates/engine/tests/regression.rs) so fixed bugs can never recur.

---

## Phase 8: Differentiated Superpowers Competitors Cannot Easily Match

- [ ] **8.1 Parcel-Native Geospatial Enrichment**
  - Return exact APN/TMK, parcel polygon GeoJSON, building footprint, and situs range in a single `< 5 ms` geocoding call—eliminating separate parcel API lookups.
- [ ] **8.2 Offline, Air-Gapped & Edge-First Execution**
  - Run full-state or full-country geocoding locally on laptops, robotics rigs, vehicles, or private VPCs with zero per-request API fees, zero rate limits, and zero data egress.
- [ ] **8.3 Deterministic Explainability & Provenance**
  - Full `--explain` / `provenance` output exposing routed shards, AMRs, S2 focus cells, candidate scores, and data-source lineage—essential for logistics, insurance underwriting, compliance, and robotics.
- [x] **8.4 Pluggable Private Overlay Shards** (`crates/ingest/src/overlay.rs`, `crates/engine/src/router.rs`, `texspace build-overlay`)
  - Shipped `texspace build-overlay --input sites.csv -o overlay.db` and repeatable `--overlay` mounting across CLI, HTTP, MCP, C FFI, and Python SDK—instantly searchable via forward search, reverse geocoding, autocomplete, and relational `nearby` without rebuilding base shards.

---

## Phase 9: Mobile Offline Data Packs, Edge SDKs & Continuous Freshness

- [x] **9.1 Mobile Offline Data Packs & Multi-Pack Engine (`crates/index/src/mobile.rs`, `crates/engine/src/router.rs`, `texspace pack-mobile`, `texspace pull --mobile`)**
  - **17 Live Mobile Packs on Cloudflare R2 (`https://shards.texspace.dev/mobile/latest.json`):** `world_base.db` (**`31.7 MB` zstd** / `91.7 MB` raw — `108,898` global countries, states, counties, 53k+ cities, 17,957 IATA airports & iconic landmarks via S2-coarsened covers) + **16 global city/metro rooftop packs (`5.1–43.6 MB` zstd)** (`honolulu` `5.1 MB`, `sf_city` `5.2 MB`, `austin` `9.4 MB`, `seattle` `10.5 MB`, `berlin` `10.7 MB`, `amsterdam` `11.1 MB`, `miami` `13.6 MB`, `sydney` `16.4 MB`, `chicago` `17.6 MB`, `toronto` `18.2 MB`, `tokyo` `21.2 MB`, `paris` `22.4 MB`, `nyc_metro` `25.5 MB`, `sf_bay` `27.7 MB`, `la_metro` `35.7 MB`, `london` `43.6 MB`).
  - **Parity-Aware Chord-Deviation Rooftop Thinning:** Keeps all alphanumeric house numbers (`221B`), street endpoints, bends `> 15 m`, and stride-4 anchors—shrinking address storage ~55–70% while keeping `< 15 m` accuracy (`1.6 m` on Mission St SF, exact rooftop on `221B Baker St`).
  - **Router-less Multi-Pack Engine (`TexspaceEngine::open_packs` + auto-discovered `*.db` folder):** Mounts `world_base.db` + any number of metro packs simultaneously with zero `router.db` rebuild on device (`9.8 MB` peak dirty memory / `25.0 MB` RSS across 3 mounted packs, `0.28–5.7 ms` offline latency).
- [x] **9.2 Native Mobile SDKs — iOS Swift & Android Kotlin (`mobile/ios/`, `mobile/android/`, `crates/ffi`)**
  - Shipped `staticlib` + `cdylib` C ABI (`texspace_open_packs`, `texspace_version`, **`4.4 MB`** native library), Swift Package (`TexspaceEngine`, `TexspacePackManager`, `build_xcframework.sh` for iOS device + simulator + macOS), and Android Gradle/CMake/JNI library (`TexspaceEngine.kt`, `TexspacePackManager.kt`, `build_android_libs.sh` for `arm64-v8a` / `armeabi-v7a` / `x86_64`) with SHA-256 verification and on-demand R2 pack streaming.
- [ ] **9.3 Browser WASM, DuckDB Extension & Delta Shard Patching**
  - **`texspace-wasm`** for client-side browser geocoding against mobile packs, a native **DuckDB extension** (`texspace_geocode(addr)`) for multi-million-row SQL enrichment without HTTP round trips, and monthly zstd binary diff patches between `vYYYY.MM` shard releases.
- [ ] **9.4 Automated Monthly Overture & OSM Shard Releases**
  - Scheduled CI/build pipeline publishing fresh monthly `vYYYY.MM` planet & mobile shards to Cloudflare R2 (`shards.texspace.dev`) tracking upstream Overture Maps and OSM planet releases.
- [ ] **9.5 Deeper Open POI Recall & Optional Cadastral Parcel Packs**
  - Expand Wikidata + Overture Places prominence signals to close the remaining commercial landmark/POI gap, plus optional county/national cadastral polygon sidecars (`parcels.db`) for APN/TMK lookups.

---

## Suggested Execution Sequence

| Milestone | Scope | Primary Proof Point |
|---|---|---|
| **M1 — Engine Polish & Speed** | Phase 1 (`1.1`–`1.4`) | CA+HI 480q hits `>99.6%` Top-1 and drops latency from `18.5 ms` → `<3 ms` p50 |
| **M2 — Full API + Blind Eval** | Phase 2 (`2.1`, `2.2`, `2.4`) + Phase 7 (`7.1`) | Reverse + autocomplete live; beat Google/Mapbox on an *independent* CA/HI holdout CSV never ingested into `texspace` |
| **M3 — Overture + Rooftops** | Phase 3 (`3.1`–`3.3`) | US-wide multi-shard build with Overture Addresses/Buildings/Places + NAD + building-snapped interpolation |
| **M4 — Learned Ranker & Calibration** | Phase 4 (`4.1`–`4.4`) | Pure-Rust GBDT beats linear weights on blind holdouts with calibrated confidence (`ECE < 0.03`) |
| **M5 — Global Planet Index** | Phase 5 + Phase 6 (`6.1`–`6.3`) | 127 regional shards, multi-script (EU + JP + CN + IN + LATAM + AU), 1.21B records |
| **M6 — Edge + Overlays** | Phase 6 (`6.4`) + Phase 8 (`8.4`) | Python/C FFI SDKs + pluggable private overlay shards + crates.io release |
| **M7 — Mobile Data Packs & SDKs** | Phase 9 (`9.1`–`9.2` ✅, `9.3`–`9.5` next) | 17 live R2 mobile packs (`5.1–43.6 MB` zstd metros + `31.7 MB` `world_base.db`), iOS Swift & Android Kotlin SDKs (`4.4 MB` binary, `9.8 MB` peak memory); WASM/DuckDB & monthly diffs next |
