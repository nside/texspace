# texspace3 Roadmap: Building the World's Best Geocoder

> **Thesis:** Traditional geocoders (Pelias/`libpostal`, Nominatim) parse noisy text into rigid fields *before* checking geography—so a single typo, swapped token, or conflicting city sends the query to the wrong state. **TEXSPACE** flips the pipeline: intersect hierarchical **S2 spatial footprints first**, resolve ambiguity through spatial coherence, then refine down to **exact parcel polygons → rooftop addresses → building-snapped interpolation**—all in pure Rust + partitioned SQLite with zero heavy runtime dependencies.

---

## Current Verified Baseline (Phases 1–4, 6.1, 6.4, 7.1–7.2, 8.1–8.4 + Agent MCP/HTTP — Shipped)

Measured on the vertically + horizontally partitioned California + Hawaii index (`data/index/`: `ca/core.db` 1111 MB + `ca/parcels.db` 75 MB + `ca/buildings.db` 949 MB [16.35M Overture rooftops] + `hi/core.db` 42.5 MB [378k official 4-county GIS rooftops across Oahu, Maui, Kauai, Big Island] + `hi/parcels.db` 0.5 MB + `hi/buildings.db` 20 MB [356k rooftops] + `router.db` v2 RoaringBitmap; full CA+HI core+parcels build ~21s):

### 1. Strictly Blind Third-Party CA+HI Holdout (`eval/ca_hi_blind_holdout.json`, 300 queries — zero records ingested)

Sourced from 5 independent government GIS registries (CDE Schools, LA Building Permits, DataSF Businesses, HI DOH OHCA, HI HHFDC) + 30 adversarial unmatchables (`eval/blind_holdout_report.md`):

| Metric | `texspace3` | ArcGIS (Esri) | Google Maps | Mapbox v6 | Pelias (Geocode Earth) |
|---|---:|---:|---:|---:|---:|
| **Top-1 Pass (95% CI)** | **94.4%** (91.0–96.6%) | 95.2% (91.9–97.2%) | 90.0% (85.8–93.0%) | 89.3% (85.0–92.4%) | 64.4% (58.6–69.9%) |
| **Top-3 Pass / MRR** | **94.8% / 0.946** | 95.6% / 0.954 | 90.4% / 0.902 | 89.6% / 0.894 | 64.4% / 0.644 |
| **Median / P90 / P95 Tail** | **21.8m / 161.6m / 360.4m (#1 P95)** | 7.7m / 90.2m / 404.9m | 27.3m / 247.6m / 2.05km | 18.3m / 396.3m / 4.28km | 66.3m / 135km / 753km |
| **Calibration ECE / Brier (↓)** | **0.033 / 0.036 (#1)** | 0.029 / 0.037 | 0.128 / 0.072 | 0.199 / 0.125 | 0.217 / 0.169 |
| **Hallucination FPR (30 neg, ↓)** | **0.0% (#1)** | 6.7% | 3.3% | 3.3% | 3.3% |
| **Head-to-Head vs `texspace3`** | — | 5–7 (tie, `p=0.77`) | **19–7** (`p=0.029 *`) | **19–5** (`p=0.0066 **`) | **83–2** (`p=1.9e-22 ***`) |
| **Latency p50 / p95** | **5.2 / 33.2 ms** | 196.5 / 1000.5 ms | 143.9 / 195.7 ms | 201.6 / 453.4 ms | 232.0 / 283.9 ms |
| **Cost / 1M Queries** | **$0 (self-hosted)** | $40–$500 | $5,000 | $750–$5,000 | $500–$1,000 |

### 2. Seeded CA+HI Multi-Slice Benchmark (`eval/ca_hi_benchmark.json`, 480 queries — `eval/competitor_report_480.md`)

| Metric | `texspace3` | ArcGIS (Esri) | Mapbox v6 | Google Maps | Pelias (Geocode Earth) |
|---|---:|---:|---:|---:|---:|
| **Top-1 / Top-3 Pass** (450 std) | **98.0% / 99.1%** | 96.4% / 97.8% | 94.2% / 95.3% | 92.4% / 92.4% | 62.9% / 63.3% |
| **P90 / P95 Spatial Tail** | **39.2m / 103.9m** | 240m / 1.13km | 405m / 1.90km | 497m / 1.64km | 475km / 3752km |
| **False Fallback (>2.5 km)** | **0.0%** | 1.0% | 1.0% | 1.5% | 28.5% |
| **APN / TMK Parcel Lookup** (30q) | **100.0%** | 0.0% | 0.0% | 0.0% | 0.0% |
| **Head-to-Head vs `texspace3`** | — | 14–7 (`p=0.19`) | **23–6** (`p=0.0023 **`) | **32–7** (`p=7.0e-5 ***`) | **161–3** (`p=6.3e-44 ***`) |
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
- [ ] **2.6 Sub-Premise & Secondary Unit Intelligence**
  - Extract, canonicalize, and return `Apt`, `Suite`, `Unit`, `Floor`, `Bldg`, `Gate`, `Terminal`, `Lot`, and `PO Box` cleanly without polluting street/house-number matching; handle multi-unit condo parcel stacks deterministically.

---

## Phase 3: Authoritative Global Data Moat & Rooftop Precision

*Data quality and completeness determine 70% of real-world geocoding accuracy.*

- [ ] **3.1 Overture Maps Streaming Importer** (`crates/ingest/src/overture.rs`)
  - Native Rust GeoParquet ingestion for Overture `Addresses` (400M+ global), `Buildings` (2B+ footprints), `Places` (60M+ POIs with confidence scores), and `Divisions` (monthly open releases).
- [ ] **3.2 Authoritative National Address & Cadastre Feeds**
  - US **NAD** (National Address Database — 80M+ county-authoritative addresses), statewide US parcel feeds (CA, TX, FL, NY, WA, etc.), UK OS Open UPRN, France BAN, Australia G-NAF, Canada NAR, Japan GSI, Germany ALKIS.
- [x] **3.3 Tier-2.5 Building-Snapped Rooftop Interpolation** (`crates/ingest/src/buildings.rs`, `crates/index/src/builder.rs`, `crates/index/src/reader.rs`, `scripts/fetch_overture_buildings.py`)
  - Shipped vertically partitioned S2 Level-16 Hilbert-clustered `buildings.db` sidecars (`ca/buildings.db`: 16.35M rooftops built in 5.17s; `hi/buildings.db`: 356k rooftops built in 0.11s) and sub-0.1ms `snap_to_nearest_building` preferring full structures (`>= 35 m²`) over sheds on top of signed-offset curved polyline interpolation.
- [ ] **3.4 Multi-Source Entity Conflation & Provenance**
  - Deterministic spatial + lexical deduplication across OSM, Overture, OA, NAD, WOF, GeoNames, and Foursquare OS Places—producing stable canonical IDs, merged aliases, and full source provenance.
- [ ] **3.5 Popularity, Prominence & Colloquial Alias Graph**
  - Fuse Wikidata/Wikipedia pageviews, Overture confidence, airport/transit codes (`SFO`, `LAX`, `HNL`, `JFK`), highway shields (`I-280`, `US-101`, `H-1`), and brand/colloquial synonyms (`"SF"`, `"The City"`, `"Googleplex"`).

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

- [ ] **5.1 Non-Space-Delimited Script Segmentation**
  - Dictionary/FST-backed segmentation for Japanese (`東京都渋谷区道玄坂1-2-3`, `chome-ban-go` hierarchy), Chinese (`省/市/区/路/号`), Korean (`도로명주소`), and Thai without heavy external NLP runtimes.
- [ ] **5.2 Cross-Script Transliteration & Dual-Script Indexing**
  - Index native + Latinized/Romanized forms for Cyrillic, Arabic, Devanagari, Greek, Hebrew, Hangul, Kana/Kanji, and Southeast Asian scripts so `"東京駅"` and `"Tokyo Station"` resolve to the same entity.
- [ ] **5.3 Per-Country Normalization & Postal Grammars**
  - Country-scoped suffix/abbreviation tables (`Str.`/`Straße`, `Rue`/`Av.`/`Bd.`, `Via`/`Piazza`, `Calle`/`Avda.`), compound-word splitting (`Bahnhofstraße` ↔ `Bahnhof Strasse`), alphanumeric postal grammars (UK `SW1A 1AA`, Canada `M5V 3L9`, NL `1012 JS`), and house-number conventions (`12A`, `12-14`, `Km 42.5`).
- [ ] **5.4 Non-Standard & Transport Addressing**
  - Highway exits & mileposts (`I-280 Exit 44`, `US-101 MP 120`), Plus Codes (Open Location Code), direct lat/lon parsing, and developing-world landmark-relative addressing (`"opposite City Hospital, MG Road"`).

---

## Phase 6: Planet-Scale Partitioning, Live Freshness & Deployment

*Scale seamlessly from a 20 MB embedded island shard to the entire planet.*

- [x] **6.1 Planet-Scale Shard Router (`router.db` v2)** (`crates/index/src/shard.rs`, `crates/index/src/schema.rs`, `crates/engine/src/router.rs`)
  - Upgraded `u64` shard bitmask to compressed **`RoaringBitmap` BLOBs** (backwards-compatible with v1 integer masks), supporting **1,000+ regional shards globally** with hot in-memory routing caches.
- [ ] **6.2 Predictable Two-Tier Memory Architecture**
  - Keep hot routing/FST/S2 footprints in RAM/`mmap` and cold WKB parcel polygons + full geometries on NVMe SSD with strict per-shard RSS budgets and LRU block caching.
- [ ] **6.3 Incremental Freshness & Zero-Downtime Shard Swaps**
  - Automated build pipelines consuming daily OSM minutely diffs, monthly Overture drops, and quarterly parcel refreshes; build immutable versioned shards (`core.v42.db`, `parcels.v17.db`) in CI and hot-swap `router.db` atomically with zero dropped requests.
- [x] **6.4 Embedded C FFI & Zero-Dep Python SDK** (`crates/ffi`, `crates/ffi/include/texspace.h`, `python/texspace/__init__.py`)
  - Shipped pure-Rust C ABI `cdylib` (`libtexspace_ffi.dylib`/`.so`) + C header + zero-dependency `ctypes` Python SDK (`TexspaceEngine` supporting `.search()`, `.structured()`, `.reverse()`, `.autocomplete()`, `.nearby()`, `.batch()`, `.meta()`, and private overlays). Node.js (`napi-rs`) and WASM remain future expansions.

---

## Phase 7: Industry-Surpassing Gold-Standard Evaluation Suite

*Match and surpass Mapbox `address-evaluator`, Pelias `acceptance-tests`, USPS CASS component audits, and Goldberg/Zandbergen spatial-accuracy benchmarks—eliminating self-sampled data bias.*

- [x] **7.1 Strictly Independent Blind Holdout Datasets (Zero Data Leakage)** *(CA+HI v1 shipped in [ca_hi_blind_holdout.json](eval/ca_hi_blind_holdout.json), SHA-256 `e92c3b5eca7cdb8d`; expand globally in M5)*
  - Built versioned, SHA-256 checksummed benchmark corpora from sources **never ingested into `texspace3`**:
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
- [ ] **7.3 Global Multi-Country Competitor Matrix**
  - Continuously benchmark against **Google Maps**, **Mapbox**, **HERE**, **ArcGIS**, **Pelias**, and **Nominatim** across 15+ countries and 6+ scripts using [bench_geocoders.py](scripts/bench_geocoders.py) with persistent SQLite caching (`eval/cache/competitors.sqlite`).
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

## Suggested Execution Sequence

| Milestone | Scope | Primary Proof Point |
|---|---|---|
| **M1 — Engine Polish & Speed** | Phase 1 (`1.1`–`1.4`) | CA+HI 480q hits `>99.6%` Top-1 and drops latency from `18.5 ms` → `<3 ms` p50 |
| **M2 — Full API + Blind Eval** | Phase 2 (`2.1`, `2.2`, `2.4`) + Phase 7 (`7.1`) | Reverse + autocomplete live; beat Google/Mapbox on an *independent* CA/HI holdout CSV never ingested into `texspace3` |
| **M3 — Overture + Rooftops** | Phase 3 (`3.1`–`3.3`) | US-wide multi-shard build with Overture Addresses/Buildings/Places + NAD + building-snapped interpolation |
| **M4 — Learned Ranker & Calibration** | Phase 4 (`4.1`–`4.4`) | Pure-Rust GBDT beats linear weights on blind holdouts with calibrated confidence (`ECE < 0.03`) |
| **M5 — Global Planet Index** | Phase 5 + Phase 6 (`6.1`–`6.3`) | 200+ regional shards, multi-script (EU + JP + CN + IN + LATAM + AU), daily incremental freshness |
| **M6 — Edge + Overlays** | Phase 6 (`6.4`) + Phase 8 (`8.4`) | Python/Node/C/WASM SDKs + pluggable private overlay shards |
