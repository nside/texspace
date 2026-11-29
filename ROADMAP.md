# texspace3 Roadmap: Building the World's Best Geocoder

> **Thesis:** Traditional geocoders (Pelias/`libpostal`, Nominatim) parse noisy text into rigid fields *before* checking geography—so a single typo, swapped token, or conflicting city sends the query to the wrong state. **TEXSPACE** flips the pipeline: intersect hierarchical **S2 spatial footprints first**, resolve ambiguity through spatial coherence, then refine down to **exact parcel polygons → rooftop addresses → building-snapped interpolation**—all in pure Rust + partitioned SQLite with zero heavy runtime dependencies.

---

## Current Verified Baseline (Phases 1, 2.1–2.2, 3.3, 4.1–4.3 & 7.1–7.2 — Shipped)

Measured on the vertically + horizontally partitioned California + Hawaii index (`data/index/`: `ca/core.db` 1084 MB + `ca/parcels.db` 75 MB + `ca/buildings.db` 949 MB [16.35M Overture rooftops] + `hi/core.db` 26 MB + `hi/parcels.db` 0.5 MB + `hi/buildings.db` 20 MB [356k rooftops] + `router.db` 17.4 MB; full CA+HI core+parcels+buildings build < 27s):

### 1. Strictly Blind Third-Party CA+HI Holdout (`eval/ca_hi_blind_holdout.json`, 300 queries — zero records ingested)

Sourced from 5 independent government GIS registries (CDE Schools, LA Building Permits, DataSF Businesses, HI DOH OHCA, HI HHFDC) + 30 adversarial unmatchables (`eval/blind_holdout_report.md`):

| Metric | `texspace3` | ArcGIS (Esri) | Google Maps | Mapbox v6 | Pelias (Geocode Earth) |
|---|---:|---:|---:|---:|---:|
| **Top-1 Pass (95% CI)** | **92.6%** (88.8–95.2%) | 95.2% (91.9–97.2%) | 90.0% (85.8–93.0%) | 89.3% (85.0–92.4%) | 64.4% (58.6–69.9%) |
| **Top-3 Pass / MRR** | **93.7% / 0.931** | 95.6% / 0.954 | 90.4% / 0.902 | 89.6% / 0.894 | 64.4% / 0.644 |
| **P90 / P95 Spatial Tail** | **214m / 554m** | 90m / 405m | 248m / 2.05km | 396m / 4.28km | 135km / 753km |
| **Calibration ECE / Brier (↓)** | **0.032 / 0.058** | 0.029 / 0.037 | 0.128 / 0.072 | 0.199 / 0.125 | 0.217 / 0.169 |
| **Hallucination FPR (30 neg, ↓)** | **0.0% (#1)** | 6.7% | 3.3% | 3.3% | 3.3% |
| **Head-to-Head vs `texspace3`** | — | 5–12 (tie, `p=0.14`) | **19–12** (`+2.6pp`) | **18–9** (`+3.3pp`) | **80–4** (`p=2.1e-19 ***`) |
| **Latency p50 / p95** | **6.4 / 36.5 ms** | 196.5 / 1000.5 ms | 143.9 / 195.7 ms | 201.6 / 453.4 ms | 232.0 / 283.9 ms |
| **Cost / 1M Queries** | **$0 (self-hosted)** | $40–$500 | $5,000 | $750–$5,000 | $500–$1,000 |

### 2. Seeded CA+HI Multi-Slice Benchmark (`eval/ca_hi_benchmark.json`, 480 queries — `eval/competitor_report_480.md`)

| Metric | `texspace3` | ArcGIS (Esri) | Mapbox v6 | Google Maps | Pelias (Geocode Earth) |
|---|---:|---:|---:|---:|---:|
| **Top-1 / Top-3 Pass** (450 std) | **98.7% / 99.3%** | 96.4% / 97.8% | 94.2% / 95.3% | 92.4% / 92.4% | 62.9% / 63.3% |
| **P90 / P95 Spatial Tail** | **25.7m / 74.5m** | 240m / 1.13km | 405m / 1.90km | 497m / 1.64km | 475km / 3752km |
| **False Fallback (>2.5 km)** | **0.0%** | 1.0% | 1.0% | 1.5% | 28.5% |
| **APN / TMK Parcel Lookup** (30q) | **100.0%** | 0.0% | 0.0% | 0.0% | 0.0% |
| **Head-to-Head vs `texspace3`** | — | **15–5** (`p=0.041 *`) | **24–4** (`p=1.8e-4 ***`) | **32–4** (`p=1.9e-6 ***`) | **164–3** (`p=8.3e-45 ***`) |
| **Latency p50 / p95** | **4.2–5.1 / 24–27 ms** | 233 / 1002 ms | 206 / 361 ms | 146 / 191 ms | 234 / 308 ms |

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
- [ ] **1.5 Zero-Copy `mmap` FST & WAND Trigram Index** (`crates/index`)
  - Back exact attribute lookup with an `mmap`'d finite-state transducer (`fst` crate) and pre-warmed Roaring trigram cache with Block-Max WAND pruning to hit **<2 ms p50** even on fuzzy queries.

---

## Phase 2: Full Product API Surface

*Move beyond single forward text search to cover every production geocoding workflow.*

- [x] **2.1 Reverse Geocoding (`/v1/reverse`, `texspace reverse`)** (`crates/engine/src/reverse.rs`, `crates/cli/src/serve.rs`)
  - Shipped 4-tier sub-6ms partitioned reverse geocoder: shard bbox routing → exact WKB point-in-polygon parcel match (`parcels.db` `idx_parcels_lat_lon`, `0.0m` + APN + polygon GeoJSON) → nearest exact address point (zero-extra-index `addresses` primary-key seeks via nearby streets) → nearby POIs & nearest street polyline → full WOF enclosing admin hierarchy (`neighbourhood`, `locality`, `postalcode`, `region`, `country`).
- [x] **2.2 Sub-3ms Typeahead / Autocomplete (`/v1/autocomplete`, `texspace autocomplete`)** (`crates/engine/src/autocomplete.rs`, `crates/cli/src/serve.rs`)
  - Shipped SQLite B-tree prefix scan (`attributes(norm)` + `router.db` `attr_shards` prefix routing) + S2 viewport/focus bias + incremental address prefix mode (`"4865 Miss"` + SF focus → `"4865 Mission Street"` parcel; `"San Fran"` in `1.75 ms`; `"Honol"` in `2.37 ms`).
- [ ] **2.3 Structured & Hybrid Search (`/v1/search/structured`)**
  - Accept explicit `address`, `street`, `locality`, `region`, `postalcode`, `country`, `apn` fields with automatic graceful fallback to freeform TEXSPACE when callers put data in the wrong field (a notorious real-world bug in enterprise CSVs).
- [ ] **2.4 High-Throughput Bulk Geocoder (`texspace batch`)**
  - Multi-threaded `rayon` streaming pipeline supporting NDJSON, CSV, Parquet, and GeoParquet with progress telemetry and checkpoint resume (`100k+` addresses/minute on a single machine).
- [ ] **2.5 Relational & Spatial-Natural-Language Queries**
  - Native support for proximity and directional queries via S2 cap/buffer intersections: `"coffee near 4865 Mission St"`, `"hospitals within 2km of SFO"`, `"200m north of Market and Castro"`.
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
- [ ] **4.4 Explicit Match Diagnostics & Zero Silent Fallbacks**
  - Return structured `match_level` (`parcel`, `rooftop`, `interpolated`, `intersection`, `street`, `fallback_postalcode`, `fallback_locality`), plus `matched_tokens`, `unmatched_tokens`, and `conflicting_tokens`—eliminating Pelias-style silent wrong-city fallbacks.
- [ ] **4.5 Domain-Specific Ranking Profiles**
  - Selectable scoring profiles at query time: `delivery` (strict rooftop/unit), `real_estate` (parcel/APN first), `consumer` (POI/landmark prominence), and `emergency` (intersection/milepost/high-recall).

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

- [ ] **6.1 Planet-Scale Shard Router (`router.db` v2)**
  - Upgrade `u64` shard bitmask (max 64 shards) to compact `RoaringBitmap` / variable-width shard sets supporting **250+ regional shards globally**, with hierarchical continent → region → shard routing and S2 Level-4 bounding-box pruning.
- [ ] **6.2 Predictable Two-Tier Memory Architecture**
  - Keep hot routing/FST/S2 footprints in RAM/`mmap` and cold WKB parcel polygons + full geometries on NVMe SSD with strict per-shard RSS budgets and LRU block caching.
- [ ] **6.3 Incremental Freshness & Zero-Downtime Shard Swaps**
  - Automated build pipelines consuming daily OSM minutely diffs, monthly Overture drops, and quarterly parcel refreshes; build immutable versioned shards (`core.v42.db`, `parcels.v17.db`) in CI and hot-swap `router.db` atomically with zero dropped requests.
- [ ] **6.4 Universal Language & Runtime Bindings**
  - **Embedded:** Rust crate (`texspace-engine`), C FFI header, Python (`PyO3` wheel), Node.js (`napi-rs`), and WASM (in-browser / offline mobile / robotics / in-vehicle geocoding).
  - **Cloud:** Stateless HTTP (`/v1/search`, `/v1/reverse`, `/v1/autocomplete`) + gRPC server with S3/R2/LakeFS shard sync, Prometheus metrics, and OpenTelemetry tracing.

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
- [ ] **8.4 Pluggable Private Overlay Shards**
  - Mount proprietary customer sites, warehouses, fleet depots, campuses, or private venue catalogs as a lightweight overlay shard (`shards/custom_overlay/core.db`) on top of the global public index—instantly searchable alongside public roads and admin polygons without rebuilding the base index.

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
