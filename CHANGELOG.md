# Changelog

All notable changes to `texspace` are documented in this file.

## [Unreleased]

## [v1.0.0] - 2026-12-27

### General Availability (`1.0.0`)

- **SemVer `1.0.0` GA stability commitment:** Stable `TXG v4` (`TXGR\x04` / `TXGS\x04` + sidecars `TXGZ`, `TXGL`, `TXGO`) binary archive format and immutable content-addressed CDN release manifests across all 128 global shards (`529.8M` rooftops, `102.8M` entities), zero-dependency `texspace` JS/TS SDK + pure-Rust Browser WASM, zero-SQLite `TxgLocalEngine` `mmap` server (Pelias `/v1/*` + `/v1/verify` + `/v1/timezone` + `/v1/geoip`), Streamable-HTTP & stdio MCP, C FFI, Python, DuckDB, and 51 mobile offline packs.

### Metro, Territory & Official IATA Metro Routing (`crates/text`, `crates/txg`)

- Added context-gated shorthand and official IATA metro area code resolution (`nyc`, `sf`, `dc`, `hk`, `cdmx`, `hcmc`, `uae`, `tyo`, `lon`, `par`, `sel`, `osa`, `rio`, `sao`, `bue`, `mil`, `rom`, `sto`, `mow`, `bjs`, `jkt`, `yul`/`ymq`, `yyz`/`yto`, `yvr`, `chi`, `was`, `dfw`, `iah`/`hou`, `ord`, `lax`, `sfo`) with monolithic `"* City"` ranking, `MACRO_POLY` boundary polygons, and canonical IATA hub protection.
- Shared and pinned `MacroAdminIndex` across worker threads in `SharedBlockCache` and switched `texspace batch` to a pooled `TxgCache` per chunk.

### 70-Metric / 12-Suite Monotonic Zero-Regression Benchmark Gate (`eval/`, `scripts/`)

- Added 4 public/curated benchmark suites — **Popular Place Shorthands** (`95.9%` overall, `100.0%` IATA hub guard), **GeoCorpora** (`2,864` tweet mentions, `57.5%` Acc@161km, `99.5%` CRR), **ACL 2018 Toponym Corpora** (`GeoVirus` `66.4%`, `TR-News` `53.2%`, `LGL` `50.2%`, `WikToR` `17.4%` context-free), and **Pelias Portable Acceptance** (`60.8%` search) — expanding `eval/benchmark_floors.json` from 53 to 70 deterministic CI-gated floors across 12 suites.

## [v0.9.5] - 2026-12-27

### Multi-Word Exact Phrase Routing & Autocomplete Ranking (`crates/txg`)

- Boosted exact 3+ token rare full-query / pre-comma phrases in `router.rs` so piecewise major-city prefix + fragment collisions never starve small multi-word localities (e.g., `Saint-Louis-du-Ha! Ha!`).
- Credited admin entities with their own popularity in autocomplete `loc_boost`, added an unfocused exact-match bonus, restricted `<300 m` fuzzy deduplication to the same entity class so nearby POIs cannot erase their town, and fell back to global router `ATTR` when focused autocomplete yields zero local hits.

### Bounded HTTP 206 Range Concurrency (`js/`)

- Added a configurable per-transport concurrency limiter (`maxConcurrent = 16` by default, `Infinity` disables) inside `httpRangeTransport` (`js/index.js`, `js/index.d.ts`), preventing Node.js 22 `undici` `ETIMEDOUT` socket bursts and Worker outbound-connection exhaustion on wide multi-shard fanouts.

### Mobile Catalog, SDK & Prototype Polish

- Synced all 51 mobile offline pack sizes and rooftop counts with `https://shards.texspace.dev/mobile/latest.json` (`TexspacePackManager.swift`, `mobile/README.md`, `docs/`), aligned DuckDB `texspace_geocode` struct docs, hardened browser batch CSV quoting and unquoted overflow-column preservation, fixed `/demo`, `/enrich`, `/offline`, and `/docs` interactive sandboxes, and updated `texspace-mcp-http` server metadata to `0.9.5`.

## [v0.9.4] - 2026-12-26

### TXG v4 by Default (CLI & Docker)

- `texspace pull` and the official `Dockerfile` now default to cloud-native **TXG v4** archives (`https://shards.texspace.dev/txg/v4/manifest.json`) instead of legacy SQLite `.db.zst` bundles (`--sqlite` retained for explicit opt-in).
- Single-shard pulls (e.g., `texspace pull us_ca`) skip the 504 MB `router.txg` (~0.35 GB total including `tz.txg` and boundary layers) and auto-open in single-shard zero-SQLite `mmap` mode; multi-shard regional pulls automatically filter missing shards instead of failing on out-of-region queries.
- `texspace update` auto-detects TXG v4 installs for incremental SHA-256 upgrades, and `query`, `structured`, `reverse`, `autocomplete`, `nearby`, `timezone`, `geoip`, and `repl` now dispatch directly on TXG v4 directories alongside `serve`, `batch`, `mcp`, and `eval`.

### Prefix-Street Latency & Bare-Address Ranking

- Eliminated unnecessary `R_HOT` / Stage 3 transposition & neighbor-fence fan-out on prefix-first streets (`rue`, `via`, `calle`, `rua`, `chemin`, etc.) and small known towns, cutting browser HTTP 206 Range latency by ~5x on multi-word prefix-street queries (`974 rue beauchemin st felicien`: 2,571 ms → 535 ms, 23 ranges) and pruning spurious namesake shards.
- Fixed unanchored `<housenumber> <street>` address ranking (`974 rue beauchemin`): removed bogus self-anchor proximity bonuses on single-AMR street shards, prioritized exact non-range rooftop clusters ahead of the 12-cluster scoring cap, raised the unfocused segment cap to 48, and skipped speculative `RGEO` tiles once an exact rooftop match is found.
- Improved MESSY STREETS with zero regressions across all 53 tracked benchmark metrics (4 floors ratcheted upward: Table 4 GH4 `97.3% → 97.4%`, GH6 `82.8% → 82.9%`, Table 5 Gold High-Div GH6 `77.4% → 77.5%`, Full Gold 10k GH4 `97.07% → 97.08%`).

## [v0.9.3] - 2026-12-24

### Address and country accuracy

- Search and autocomplete keep same-named places on either side of a border separate. The shard writer checks the country before filling a missing region from a nearby polygon.
- Exact reverse hits now recover the same country as nearby lookups. Country-code lookup handles multilingual labels and parenthesized abbreviations.
- A street match without supporting address records no longer supplies a house number or passes delivery verification. A typed city cannot override a known municipality when its boundary excludes the result.

### SDK and distribution

- Checkout forms use ISO codes for country selectors. GeoIP focus is now opt-in for the Web Component and React wrapper.
- The SDK checks HTTP range responses and isolates private catalogs. Browser origins must expose `Content-Range` through CORS.
- The SDK and CLI can pin reads to one immutable TXG v4 release. Legacy archives without a release pointer remain supported.

### Benchmark exception

The v0.9.3 software release accepts three regressions on the rebuilt planet. Non-address Top-1 moved from 88.4% to 88.1%, commercial venue Top-1 from 44.7% to 42.1%, and non-address calibration error from 0.051 to 0.055. MESSY STREETS Table 5 Silver High-Div GH6 improved from 75.1% to 75.2%. The other 49 metrics matched their floors. All floors remain unchanged.

## [v0.9.2] - 2026-12-12

### Added & Changed
- **Serverless TXG v4 full demo (`site/demo.html`, `site/assets/demo.js`):**
  - Replaced the legacy backend-proxied `/demo` page on `texspace.dev` with a 100% serverless TXG v4 WASM + HTTP 206 Range demo featuring Search, Autocomplete, Reverse, Verify, Nearby, Structured, and 0-upload Batch tabs, interactive MapLibre GL boundary rendering, S2/H3/Geohash/Plus Code/DMS/WKT/offline `tz.txg` spatial inspector, and unified light/dark site chrome.
- **TXG v4 `mmap` HTTP server feature parity (`crates/cli/src/serve.rs`):**
  - Added offline GeoIP (`--geoip` + auto-detect `geoip.db`, `GET /v1/geoip`, `POST /v1/geoip/batch`), origin-IP proximity focus (`X-Texspace-Focus`, `focus.ip`, `Cache-Control: private, no-store`), latency/throughput reporting (`ms`, `total_ms`, `qps`), and `/v1/verify` structured-field + `coordinates` parity to `texspace serve` in zero-SQLite TXG v4 `mmap` mode.
- **GitHub Pages MapLibre demo (`examples/maplibre-pmtiles/index.html`, `.github/workflows/pages.yml`):**
  - Fixed Pages staging workflow to self-host and cache-bust the latest `js/` SDK + WASM bundle rather than pointing at an immutable-cached prior version.

### Fixed
- **Focused & unfocused 3-letter IATA airport search and autocomplete (`crates/txg/src/query/{router,search,search_place,search_poi_expand,autocomplete}.rs`):**
  - Guarded `try_boot_fast_path` Case B on `is_iata_query` to only fast-path `LAYER_COUNTRY` (fixing unfocused `lhr` returning Lahore instead of London Heathrow Airport).
  - Added cross-shard canonical major airport hub detection (`has_cross_shard_major_iata`) to demote unrelated viewport-local venues/landmarks and skip viewport POI expansion when an exact canonical IATA hub exists (fixing `sfo`, `lax`, `ams`, `sin`, `syd` under remote viewport focus while preserving local generic terms like `spa`, `pub`, `gym`, `bar` and country ISO-3 codes like `fra`, `can`, `aus`).
  - Filtered non-prefix OSM highway `ref` street collisions (e.g. `sfo1042` Bulgarian streets) in autocomplete, fixed non-prefix completeness inflation, boosted exact canonical IATA hubs, and demoted non-prefix ISO-3166-2 region collisions and outlying non-canonical duplicate airport pins — verified with zero regressions across all 53 tracked benchmark floors.

## [v0.9.1] - 2026-12-08

### Fixed & Improved
- **Focused global city ranking (`crates/txg/src/query/{search,search_place,search_poi_expand}.rs`):**
  - Added `cross_shard_major_macro_norms` guard so partial-name local venues near a browser GeoIP/viewport focus point (e.g. `Paris Baguette`, `Tokyo House`, `New York & Company`, `Berlin Food & Lab Equipment Co`) no longer outrank exact global megacities, states, or countries (`Paris`, `Tokyo`, `New York`, `Berlin`), while keeping local venue searches (`Paris Baguette`) and local homonyms (`Richmond`) at 100%.
- **Standalone city HTTP 206 latency & range reduction (`crates/txg/src/query/search_stages.rs`):**
  - Eliminated brute-force 192-block spatial POI scans on single-AMR covered queries and viewport-focused queries already resolved via the TXG v4 `POI_TOK` inverted index, plus avoided materializing sub-token interpretations for standalone major macros. Cut HTTP 206 requests by 3–10x on global city lookups (`Paris: 372 -> 85`, `London: 187 -> 19`, `Tokyo: 137 -> 14`, `Berlin: 104 -> 23`, `New York: 277 -> 77`) and improved Suite 1 p50 (`44.0 ms -> 35.6 ms`), Suite 6 p50 (`117.6 ms -> 69.8 ms`), and Suite 7 p50 (`100.3 ms -> 68.1 ms`) with zero regressions across all 53 tracked metrics.
- **WASM `TxgCache` active-query eviction safety (`crates/txg/src/query/cache.rs`):**
  - Protected blocks touched during the active Sans-I/O query from mid-query eviction, trimmed excess cleanly at the start of the next query, and raised `wasm32` `DEFAULT_MAX_DECODED_BLOCKS` from `512` to `1024`, fixing round-limit livelocks on wide unfocused autocomplete prefixes (`"2750 Mid"`).

## [v0.9.0] - 2026-12-08

### Breaking Changes
- **TXG v4 Archive Format (`TXGR\x04` / `TXGS\x04`, `crates/txg`, `TXG_SPEC.md`):**
  - Clean breaking format removing legacy v2/v3 reader baggage (`crates/txg/src/v3.rs` deleted) while keeping sidecar formats (`TXGZ\x01`, `TXGL\x01`, `TXGO\x01`) compatible.
  - Added popularity-tiered `HOT_PLACES` and lazy 3-char `ADMIN_TRIGRAM` global typo recovery to `router.txg` (`TXGR\x04`), plus partitioned `24 KiB` bbox-fenced `MACRO_POLY` blocks, 5-slot `[country, region, county, locality, sublocality]` parent hierarchy with megacity promotion over LGA wrappers, category-tagged (`u16` bitmask) Hilbert `POIS` blocks, inverted `POI_TOK` and `ST_TOK` distinctive-token blocks, and ranged address/parcel flags (`ADDR_FLAG_HAS_RANGE`, `ADDR_FLAG_RANGE_ANCHOR`) to shard archives (`TXGS\x04`).
  - Expanded full 128-shard planet coverage to **`529.8M` rooftops** and **`102.8M` entities** in **`18 GB`** Deflate (`router.txg` `504 MB`, `376 KiB` boot root), targeting `https://shards.texspace.dev/txg/v4` and browser Cache API bucket `texspace-txg-v4`.

### Added & Improved
- **Major accuracy leaps across all 8 benchmark suites (monotonically gated by 53 floors in `eval/benchmark_floors.json`, 0 regressions):**
  - **Third-Party Non-Address Holdout:** climbed to **`88.4%` Top-1 / `90.9%` Top-3 / `0.052` ECE / `0.0%` FPR** — **solo #1 (+3.1 pp ahead of Google Maps `85.3%`)** (`na_airport_iata 97.5%`, `na_airport_name 92.5%`, `na_civic_pois 88.4%`, `na_commercial_venues 44.7%`, `na_global_postcodes 92.0%`, `na_intersections 100.0%`, `na_neighborhood_admin 100.0%`).
  - **MESSY STREETS Full Suite (15,000 verbatim):** reached **`82.8%` GH6 / `97.3%` GH4 / `99.8%` GH1 / `100.0%` CRR** (`26.3 m` median; `81.9%` GH6 / `97.1%` GH4 across all 10k Gold), surpassing Mapbox (`81.0%`) and extending the `#1` open-source lead.
  - **Viewport-Focused Local Geocoding:** reached **`100.0%` Top-1 / `100.0%` Top-3** (`84/84` across ambiguous streets, homonyms, and chains) plus **`100.0%` (6/6)** relational `<category> in <place>` queries.
  - **Global Blind Holdout & Civic Holdout:** **`99.5%` Top-1 / `99.8%` Top-3 / `0.008` ECE / `0.0%` FPR** on Global Blind Holdout (`11/12` slices at `100.0%`) and **`96.8%` Top-1 / `97.7%` Top-3 / `14.0 m` median / `0.024` ECE** on Third-Party Global Addresses (`p = 0.0013**` vs. Google).
  - **Global Reverse, Autocomplete & Nearby:** **`100.0%` ≤150 m (`2.6 m` median)** reverse, **`96.5%` (8c) / `98.2%` (12c)** focused autocomplete, **`70.2%`** unfocused autocomplete, and **`98.9%` cat precision / `62.7%` recall@15** nearby search.
- **Fullwidth Unicode & international address fidelity (`crates/ingest/src/oa.rs`, `crates/txg/src/query/`):**
  - Added fullwidth Unicode digit/letter/hyphen folding (`５６號 -> 56`) at ingest (restoring `tw_hk_mo` to `5.39M` rooftops and `100.0%` Taipei CJK accuracy), compound range house-number dedup, and airport campus focus expansion.
- **Monotonic zero-regression release gate (`scripts/eval_scorecard.py`, `.githooks/pre-push`, CI):**
  - Added `eval/benchmark_floors.json` enforcing 53 deterministic high-water floors across CI, releases, R2 uploads, and git pushes.

### Changed & Fixed
- **3-round codebase modularization & cleanup (`crates/txg`, `crates/text`):**
  - Decomposed `crates/txg/src/query/search.rs` (`6,436 → ~1,000` lines) into `search.rs`, `search_addr.rs`, `search_place.rs`, `search_poi_expand.rs`, `search_rescue.rs`, and `helpers.rs`; split `crates/txg/src/writer.rs` into `writer/{mod,pip,router,shard}.rs`; split `crates/text/src/query_parse.rs` into `query_parse/{mod,aliases,focus,house,poi,street}.rs`.
  - Eliminated all `43` `#[allow(clippy::too_many_arguments)]` suppressions (`43 → 0`) and removed hardcoded country lists in favor of shard-scoped data-driven `LAYER_COUNTRY` / city-state detection.
  - Fixed 15 latent bugs including 131-shard `u128` truncation in `autocomplete.rs`, `ST_TOK` duplicate voting, 3 `reverse.rs` edge cases, multi-token typo masking and short-word transpositions in `router.rs`/`fuzzy.rs`, shared-cache eviction in `cache.rs`, unbalanced parenthetical stripping, and inner-loop allocations in `house.rs`.

## [v0.8.0] - 2026-12-05

### Added & Changed
- **TXG v3 (`TXR3`/`TXS3`), local `mmap` engine (`TxgLocalEngine`), and slim WASM:**
  - Introduced SoA columnar `ENTS`/`ADDR` blocks, bucketed `POST` pages, boot-piggybacked `ADMIN_NAMES`, 1-RTT Hilbert `RGEO` reverse tiles, multi-segment polylines, pure-Rust LZ4 codec & lossless `repack-txg`, process-wide `MmapRangeSource` + 16-shard `SharedBlockCache` across `serve`, `batch`, `mcp`, FFI, Python, and DuckDB, and replaced `deunicode` with a compact deterministic transliteration table.
  - Added Cloudflare R2 per-range edge caching Worker (`deploy/cf-shards-worker/`), unified TXG browser Cache API buckets, and `Texspace.warm()` across all web prototypes.

## [v0.7.1] - 2026-12-04

### Fixed
- **Eliminated 3.2s minutely OSM tombstone reload stall & ~310 MB/thread RAM bloat (`crates/index/src/reader.rs`, `crates/engine/src/router/{mod,pool}.rs`):**
  - Replaced full-table per-thread `delta_tombstones` `HashSet<String>` reloading on every minutely `osm_delta.db` swap with an indexed `O(k log N)` `PRIMARY KEY` lookup (`IndexReader::lookup_tombstones`) on the already-open delta reader (`< 0.05 ms`, `0 MB` RAM).
- **Web workbench race, queue timing, and cache isolation (`site/assets/app.js`, `site/index.html`):**
  - Added `querySeq` stale-response guards so switching tabs never lets a prior `TXG Range` response overwrite `API Search` status/output, isolated background `visitorPrefetch` from interactive `txgQueue`, measured `dt` excluding queue wait, and bumped the browser TXG Cache API bucket + `?v=20261204` asset tag for the `v0.7.0` R2 planet repack.
- **Release CI & R2 tooling (`.github/workflows/{release,publish-crates}.yml`, `scripts/publish_r2.py`):**
  - Fixed crates.io topological publish order (`texspace-text` before `texspace-spatial`) and added `--base-manifest` support for core+router-only R2 refreshes preserving unchanged `buildings.db`/`parcels.db` sidecars.

## [v0.7.0] - 2026-12-03

### Added
- **Wikidata CC0 open knowledge graph ingestion & full legacy GeoNames entity removal (`crates/ingest/src/wikidata.rs`, `scripts/enrich_wikidata.py`, `enrich-planet --prune-geonames`):**
  - Replaced `2,066,583` legacy raw per-shard GeoNames (`gn:*`) entities and `2,423,219` orphan attributes with `349,336` CC0 Wikidata entities fetched via QLever SPARQL (`9,304` `wdt:P238` IATA airports, `12,820` `wdt:P1082` city populations across 1-hop city subclasses, and 1-hop subclass landmarks/transit/civic/natural features with multilingual `rdfs:label` aliases).
  - Cleaned `165` redundant staging files (`3.64 GB` freed), slimmed `router.db` by `-1.56M` attributes (`38.61M`), and shrank `txg_planet_v2` by `-133 MB` (`8.54 GB` total) with zero accuracy loss.
- **Overture Places brand aliasing & international open address/postcode registries (`crates/ingest/src/overture.rs`, `scripts/enrich_overture_brands.py`, `scripts/enrich_intl_registries.py`):**
  - Attached `7,216,958` Overture `brand.names.primary` aliases + normalized brand stems and expanded civic & everyday retail/chain POI categories across all 128 shards.
  - Staged France BAN (`27.64M` official rooftops) and harvested `+61,102` international postcodes across 65 shards.
- **Serverless `TXGL` spatial-join layers, `TXGO` private overlays, `tz.txg`, and serverless `nearby` (`crates/txg`, `crates/wasm`):**
  - Added static HTTP-Range `TXGL` polygon spatial joins (`pack-layer`, `enrich`), `TXGO` private site overlays (`pack-overlay`) fused into search/autocomplete/reverse/nearby, serverless `tz.txg` timezone queries, TXG street intersections & structured queries, boundary polygon responses, and bidirectional S2/H3/tile/quadkey/geohash/DMS/WKT/geo/URL parsing.
- **Web Components, React SDK, prototypes & rebuilt docs site (`js/`, `site/`, `docs/`):**
  - Shipped `texspace/element` Web Component, `texspace/react` wrapper, automatic GeoIP proximity focus & shard prefetch, zero-upload `/batch` CSV geocoder, Light/Dark mode, live working prototypes for every use case, and a rebuilt multi-page developer docs site on `texspace.dev`.
- **Comprehensive multi-suite competitor scorecard (`eval/COMPETITOR_SCORECARD.md`):**
  - Added strictly independent third-party Non-Address Holdout (319 queries + 40 abstention), Global Reverse & Autocomplete, Nearby Search, and Viewport-Focused Local Geocoding (84 queries across ambiguous streets, homonyms, and chains) benchmarks against Google Maps, ArcGIS, Mapbox, Pelias, and Photon.
  - Post-release verified metrics: **Third-Party Global Addresses `95.5%` SQLite / `94.5%` TXG v2** (`#1` overall), **Global Blind Holdout `98.0%` SQLite / `97.0%` TXG v2** (`100%` prominence, `0.0%` SQLite FPR), **Non-Address Holdout `74.3%` SQLite / `76.2%` TXG v2** (`95.0%` IATA SQLite), **Reverse `99.2%` ≤150 m (`8.8 m` / `9.3 m` median)**, and **Viewport-Focused Local `94.0%` SQLite / `91.7%` TXG v2**.

### Fixed
- **Viewport-focused local geocoding (`crates/engine`, `crates/txg`):** Added expanding focus-scoped posting materialization (`1.5 km → 6 km → 25 km → 60 km`), 3-scale proximity bias, focus-scoped admin/street demotion, and `<category> in <place>` nearby parsing.
- **Canonical landmark & admin disambiguation (`crates/index/src/shard.rs`, `crates/engine/src/resolve/select.rs`, `crates/engine/src/router/shard_select.rs`, `crates/txg/src/query/search.rs`, `crates/engine/src/relational.rs`, `crates/txg/src/query/nearby.rs`):**
  - Fixed Wikidata `Locality` admin-merge selection so cities merge onto Overture `Locality` rows rather than nearby `Neighbourhood` rows, fixed non-Latin `has_major_macro_admin` & border-shard prominence tiebreaks, spatially scoped TXG's canonical-landmark preference (`≤ 30 km`) against duplicate Overture business POIs, and tightened `subway`/`emergency` nearby keyword matching against brand/trade false positives.

## [v0.6.0] - 2026-12-01

### Breaking Changes
- **TXG v2 Archive Format (`TXGR\x02` / `TXGS\x02`, `crates/txg`, `TXG_SPEC.md`):**
  - Replaced runtime polygon-guessing heuristics in `crates/txg/src/query/admin.rs` (~170 lines deleted) with exact full-resolution pack-time `parent_admins` (`[country, region, county, locality]` into `ADMIN_MACRO`, delta-flagged via `ENT_FLAG_SAME_PARENTS = 0x04` for ~0% size overhead) and cross-border arterial `locality_override` (`ADDR_FLAG_CUSTOM_LOCALITY = 0x02`) on `TxgAddr`.
  - Repacked and published all 128 planet shards + `router.txg` (`8.55 GB`, largest shard `441 MB`, `254 KB` router root) to Cloudflare R2 at `https://shards.texspace.dev/txg/v2` with Edge CDN caching; updated `texspace` npm SDK (`0.6.0`), `site/`, and `examples/` to target `/txg/v2` and cache bucket `texspace-txg-v2`.

### Changed
- **Unified shared text/ranking core (`crates/text`):**
  - Consolidated `query_parse.rs` (span/house/postcode/directional/highlight helpers) and moved the compiled GBDT ranker + Platt confidence calibration (`ranker.rs`, `gbdt_model.rs`) into `crates/text` so both SQLite (`texspace-engine`) and serverless TXG (`texspace-txg`) share one source of truth (`-1,259` lines deleted from `crates/txg/src/text_helpers.rs` and duplicates stripped from `engine` and `wasm`).
  - Removed coarse-postcode heuristic over-boosting in TXG entity scoring; verified via ablation: TXG v2 holds **`93.9%` Top-1 / `95.5%` Top-3 / `14.0 m` median** on the 440-query blind third-party holdout (`96.1%` Top-1 on dev) and climbs **`+0.6 pp`** to **`71.6%` GH6 / `48.0 m` median** on MESSY STREETS Table 4 (1,000 Gold), while SQLite remains **`95.2%` Top-1 / `96.6%` Top-3 / `12.7 m` median**.
- **Large monolith decomposition across workspace:**
  - Split `crates/txg/src/query.rs` (4,418L) into `crates/txg/src/query/{mod,types,cache,router,house,admin,rank,search,search_stages,reverse,autocomplete,verify}.rs`.
  - Split `crates/cli/src/main.rs` (4,345L → 1,315L) into `args.rs`, `batch.rs`, `format_out.rs`, `pull.rs`, and `pull_mobile.rs`.
  - Split `crates/engine/src/router.rs` (2,486L) into `crates/engine/src/router/{mod,pool,merge,shard_select,partitioned}.rs`.
  - Split `crates/engine/src/resolve.rs` (3,207L) into `crates/engine/src/resolve/{mod,scoring,select,geom,label}.rs`.
  - Split `crates/wasm/src/lib.rs` (1,283L → 359L) into `txw.rs` + thin `wasm_bindgen` facade `lib.rs`.

### Fixed
- **Deterministic Sans-I/O shard routing (`crates/txg/src/query/router.rs`):** Replaced `HashMap` tie-breaking in `route_query_shards` with `BTreeMap` + `shard_idx` tie-breakers (plus `hilbert_id` tie-breakers in `search_stages.rs`), cutting unfocused multi-shard RTTs from 12–13 down to 7 and eliminating >16 RTT replay overflows on MESSY STREETS batch runs.
- **Leading 4-digit US house-number routing & admin prominence (`crates/engine/src/router`, `crates/txg/src/query/router.rs`):** Fixed leading 4-digit house numbers (e.g. `2750 middlefield rd`) colliding with foreign 4-digit postcodes, weighted `router.txg` global `ADMIN` prominence for unfocused city disambiguation (`2750 middlefield rd palo alto`), relaxed the hard `cov == max_exact_cov` focus cliff, and wired non-blocking `/v1/geoip` focus + background `prefetch()` on `texspace.dev`.
- **50× faster pack-time PIP on Arctic/fjord coastlines (`crates/txg/src/writer.rs`):** Precomputed per-sub-polygon bounding boxes, fast-path street-locality containment checks for rooftops, and 30 m simplification only for extreme >1,500-vertex exterior rings, cutting full 128-shard planet TXG v2 packing to **2m 54s**.

## [v0.5.0] - 2026-12-01

### Added
- **Serverless planet-scale TXG v1 engine & JS/MapLibre SDK (`crates/txg`, `js/`, `examples/`):**
  - Introduced the static HTTP-Range `.txg` binary archive format (`router.txg` + 128 `shards/*.txg`, `8.5 GB` total on Cloudflare R2 + Edge CDN) with pure-Rust Sans-I/O WASM client (`TxgClient`), `texspace pack-txg`, `texspace txg`, and Cloudflare Worker example.
  - Published the zero-dependency `texspace` npm package (`Texspace`, `TexspaceOffline`, `TexspaceControl` for MapLibre GL JS) with `prefetch()`, persistent Web `Cache API` range transport, and interactive serverless workbench on `texspace.dev`.
- **Verified serverless planet benchmarks (`eval/txg_benchmark_report.md`, `eval/txg_messy_streets_report.md`):**
  - Reached `93.9%` Top-1 / `95.5%` Top-3 on the untouched 440-query third-party civic holdout and `72.6%` full 10k Gold GH6 (`71.0%` Table 4) on MESSY STREETS over pure HTTP 206 Range reads.

## [v0.4.0] - 2026-12-01

### Added
- **Address verification, standardization & checkout autocomplete (`crates/engine/src/verification.rs`, `/v1/verify`):**
  - Added dedicated `GET|POST /v1/verify` endpoint (defaulting to `delivery` profile) plus structured `components`, deliverability grade (`verified_parcel`, `verified_rooftop`, `verified_building`, `interpolated`, `po_box`, `intersection`, `poi`, `street_only`, `postcode_only`, `locality_only`, `unverified`), standardized multi-line postal `formatted_lines`, and machine-readable `corrections` (`extracted_unit`, `corrected_postcode`, `corrected_city`, `corrected_street_typo`, `ignored_conflicting_tokens`, `interpolated_housenumber`, `romanized_script`) across `/v1/search` and `/v1/search/structured`.
  - Added UTF-8 character offset `highlights` spans and structured `components` to every `/v1/autocomplete` suggestion for drop-in checkout forms.
- **Default configurable origin-IP proximity sorting (`crates/cli/src/serve.rs`, `crates/engine/src/{router.rs,resolve.rs}`):**
  - HTTP search endpoints (`/v1/search`, `/v1/autocomplete`, `/v1/search/structured`, `/v1/nearby`, `/v1/batch`) now default to sorting ambiguous results by proximity to the caller's origin IP via offline `geoip.db`, with `Cache-Control: private, no-store` + `Vary` isolation and `X-Texspace-Focus` observability headers.
  - Configurable server-wide via `--no-ip-focus` / `--ip-focus <bool>` / `TEXSPACE_IP_FOCUS`, and per request via `focus.ip=off|auto|<ip>` or explicit `focus.point.lat`/`lon`.
  - Added focus-aware 128-shard routing, a 60 km S2 local candidate probe on broad focuses, multi-result single-AMR expansion, and a multi-scale proximity curve so ambiguous queries (`Main Street`, `Springfield`, `100 Main St`) rank locally without hijacking explicit distant addresses.
- **Zero-downtime `SIGHUP` + file-watch hot-reload (`crates/cli/src/serve.rs`):**
  - `texspace serve` now swaps `router.db`, `core.db`, `geoip.db`, `tz.db`, and overlays atomically on Unix `SIGHUP` (`systemctl reload texspace`) or automatic `.texspace-manifest.json` / `router.db` mtime changes after `texspace update`, without dropping in-flight connections.
- **Pure-Rust Browser WASM engine & `.txw.zst` city packs (`crates/wasm`, `texspace pack-wasm`):**
  - Zero-SQLite pure-Rust `texspace-wasm` crate (`~380 KB` gzipped `.wasm` with built-in `ruzstd` decompression) supporting offline browser forward search, autocomplete with highlights, reverse geocoding, and address verification.
  - Added `texspace pack-wasm` exporting chord-thinned city packs (`sf_city.txw.zst` = `951 KB` for `244,989` SF rooftops, `manhattan.txw.zst` = `1.1 MB`, `central_london.txw.zst` = `1.6 MB`), plus an interactive **WASM Offline** tab directly on `texspace.dev`.
- **Expanded OSM rooftop enrichment (+11.20M net new rooftops -> `427.4M` global rooftops) & refreshed mobile packs:**
  - Enriched 15 sparse US state shards (`+2.71M` rooftops: `us_pa`, `us_ga`, `us_sc`, `us_wi`, `us_nv`, `us_la`, `us_mi`, `us_nh`, `us_mo`, `us_mn`, `us_ok`, `us_ks`, `us_id`, `us_sd`, `us_pr`) and 5 sparse EU/CA shards (`+8.49M` rooftops: `cz_sk_hu`, `de_by`, `ca_on`, `se_no`, `at_at`) via `scripts/enrich_osm_addresses.py` (`us_sparse` & `eu_ca_sparse` presets), and refreshed the 7 affected mobile packs on Cloudflare R2 (`philadelphia`, `atlanta`, `minneapolis`, `toronto`, `munich`, `stockholm`, `vienna`).
- **Distribution & packaging:**
  - Added `python/pyproject.toml` + `python/setup.py` for prebuilt platform PyPI wheels bundling `libtexspace_ffi`, multi-arch `ghcr.io/nside/texspace` Docker publishing + WASM/wheel release jobs in `.github/workflows/release.yml`, and official DuckDB Community Extension descriptor (`duckdb/description.yml`).
- **MESSY STREETS benchmark & accuracy gains (`eval/messy_streets_report.md`):**
  - Untouched 440-query third-party civic holdout climbed to **`95.2%` Top-1 / `96.6%` Top-3 / `12.7 m` median** (`#1` overall, ahead of ArcGIS `95.0%` and Google Maps `93.6%`).
  - Verbatim web address MESSY STREETS Gold climbed `+4.4 pp` to **`76.0%` Table 4 GH6** and **`76.39%` full 10k Gold GH6** (`95.21%` GH4, `38.4 m` median; `+11.1 pp` over Pelias on Gold high-divergence).

### Fixed
- Appended `?v=<sha[:12]>` content-hash query tags in `texspace pull` / `texspace update` so immutable Cloudflare CDN edge caches never serve stale blobs after in-place shard refreshes.
- Protected `FL <5-digit ZIP> US` from Floor parsing, Polish `XX-YYY PL` from ordinal expansion, glued web CamelCase/digit tokens (`9Cours`, `RoadGulfport`), leading `"the"` street phrases, German `*str.` co-emission, Slavic street aliases & Russian `д.`/`этаж`/`88к4с3` forms, Italian surname-first transpositions, European Arabic↔Roman date numerals, ZIP-boundary interpolation fallback, and bare-street postcode projection.
- Removed 18 legacy CA/HI prototype scripts/snapshots and resolved all 56 Clippy warnings across all workspace crates (`cargo clippy --workspace --all-targets -- -D warnings` passes cleanly).

## [v0.3.0] - 2026-11-30

### Added
- **Native vectorized DuckDB C-API extension (`duckdb/`, `crates/ffi`):** Zero-network, Rayon-parallel SQL geocoding directly inside DuckDB (`texspace_geocode` returning native `STRUCT`, `texspace_geocode_json`, `texspace_reverse`, `texspace_geoip`, `texspace_timezone`, `texspace_version`) backed by a thread-safe cached-engine pool (`ENGINE_CACHE`), MIT-licensed DuckDB C-API headers (`v1.2.0` ABI compatible with DuckDB 1.2–1.5+), `duckdb/build.py`, `duckdb/test_extension.py`, and release workflow packaging.
- **Expanded open cadastral parcel coverage (`18.56M` parcel polygons across `12` shards) & `texspace pull` sidecar flags:**
  - Added Texas 2026 TxGIO StratMap (`us_tx`: `5,146,254` parcels across 8 major metro counties including Harris East + West, Travis, Dallas, Bexar, Tarrant, Williamson, Collin, Denton), NYC MapPLUTO (`us_ny`: `856,677` tax lots, `814,683` street-linked), and Washington DC GIS (`us_dc`: `137,394` parcels), plus Netherlands PDOK BRK (`nl_nl`) pipeline support in `scripts/build_parcels.py` and `crates/ingest/src/parcels.rs`.
  - Added `--with-parcels`, `--with-geoip`, `--with-tz`, and `--with-all` to `texspace pull`, persisted installed shards/sidecars/SHA-256s in `.texspace-manifest.json`, and added one-command incremental **`texspace update --db <dir>`** (`--check`, `--prune-delta`, `--with-*`, legacy directory auto-inference, crash-safe per-file atomic swap, and `file://` mirror support), plus updated `scripts/publish_r2.py` to publish `parcels.db.zst`, `geoip.db.zst`, and `tz.db.zst` to `shards.texspace.dev`.
- **Deeper global rooftop coverage (`416.2M` rooftops across `128/128` shards, `0` zero-rooftop shards):**
  - Eliminated all 24 previously zero-rooftop shards via a fast 2-pass parallel OSM PBF address extractor (`read_osm_addresses_only` with `addr:place`/`addr:suburb` fallback and multi-housenumber splitting) and expanded 44-region `scripts/enrich_osm_addresses.py`, adding +17.7M rooftops across Russia, Ukraine, Belarus, Greece/Turkey/Cyprus, Gulf/Levant, Africa, Central Asia, India, Southeast Asia, China, and Central America/Caribbean.
- **Accuracy & ranking upgrades pushing untouched 9-country global holdout Top-1 from `93.4%` → `94.8%` (`96.1%` Top-3, `12.7 m` median error, `0.030` ECE, `0.045` Brier):**
  - Deterministic multi-source entity conflation in `crates/engine/src/router.rs` (conflating `Address` + `Parcel` within 250 m to authoritative Tier-1 polygons and suppressing Overture POI duplicates near OSM/GeoNames hits).
  - GeoNames `MTRO` transit/subway/underground station ingestion across 57 global shards (`tp_uk_tfl_stations` holdout jumped `87.5%` → `100.0%`).
  - Single-anchor postcode-concordant snapping, locality-polygon out-of-bounds re-interpolation, geometric coincident alias-street lookup, wide same-parity street range midpoint (`156-292`), and 12-shard leak-free global GBDT ranker retraining (`scripts/train_ranker.py --db data/global`).
- **Built-in offline IANA Timezone engine (`tz.db`)**: sub-millisecond `(lat, lon)` -> IANA timezone ID, abbreviation, UTC/standard/DST offsets, DST status, and RFC 3339 local time for any past, present, or future Unix timestamp via pure-Rust RFC 8536 TZif v2/v3 + POSIX TZ footer evaluation (`crates/index/src/timezone.rs`). Wired across Rust, CLI, HTTP (`/v1/timezone`, `/v1/timezone/batch`), MCP, C ABI, Python, DuckDB, and automatic GeoIP timezone enrichment.
- **Built-in offline GeoIP (`geoip.db`)**: sub-millisecond IPv4/IPv6 + BGP ASN/org lookup and RFC private/bogon classification across Rust, CLI, HTTP (`/v1/geoip`, `/v1/geoip/batch`, `focus.ip=<ip|auto>`), MCP, C ABI, Python, and DuckDB.
- **Live incremental OSM diff replication & zero-downtime hot-reload**: pure-Rust streaming `.osc`/`.osc.gz` parser (`crates/ingest/src/osm_diff.rs`), atomic LSM-style `osm_delta.db` store with `<delete>` tombstone suppression (`crates/index/src/delta.rs`), CLI `texspace apply-osc` and `texspace sync-osm`, and `texspace serve --osm-sync`.
- **Automatic deterministic non-Latin romanization (`crates/text/src/romanize.rs`)**: Chinese Pinyin, Japanese Hepburn Kana, Korean Hangul, Cyrillic, Greek, Hebrew, Arabic, and Thai.
- **Hardening, property fuzzing & CI automation**: 2,000+ deterministic adversarial Unicode/query/coordinate fuzz tests (`crates/engine/tests/fuzz_properties.rs`), worst-case S2 DFS wall-clock/depth bounds (`max_dfs_micros`, `max_depth`), 512-byte/32-token input caps, `NaN`/`Inf` coordinate guards, CI `-D warnings` + DuckDB extension gate (`.github/workflows/ci.yml`), and automated monthly `vYYYY.MM` shard refresh workflow (`.github/workflows/monthly-shards.yml`).

### Fixed
- **345x latency improvement on multi-million-parcel shards without street links:** Cache `has_linked_parcels` once on `IndexReader` open + enable `PRAGMA mmap_size = 2 GiB` on `parcels_conn` and cap per-street segment probing to 24 closest segments (drops cold French forward queries from `29,053 ms` → `~15–84 ms`).
- **Unprefixed 6-digit APN false-positive guard (`crates/engine/src/lib.rs`):** Require strictly ASCII identifier tokens, exclude ascending `a-b` house ranges, and require `>= 7` chars when unprefixed without separators so CJK addresses and house ranges are never hijacked by 6-digit parcel APNs.
- **Keyless OpenFreeMap dark vector tiles** in both `site/assets/app.js` and `crates/cli/src/demo.html`, removing CARTO/Stadia API-key watermark failures.
- Residual-token fuzzy anti-hijack guard, compact-locality polygon containment, Queens/Hawaii hyphenated house numbers vs building ranges, directional swap co-emission, North American highway prefixes, CJK floor/room & Taiwan section normalization, HTML entity unescaping, and cross-shard remote local-admin drop guard.

## [v0.2.2] - 2026-11-29

### Fixed
- Reverse geocoding suburb resolution (e.g., Australia/NSW): replaced the oversized `±0.28° LIMIT 120` admin query with tight-first per-layer PIP bboxes, promoted exact enclosing `Macrohood` suburb polygons over distant point-only `Locality` centroids, preferred exact rooftop/parcel postcodes over coarse `PostalCode` fallbacks, and bounded per-street address lookups to the click radius.
- Multiline international address tokenization: normalize whitespace and control characters (`\n`, `\r`, `\t`) to ASCII spaces before calling `deunicode`, preventing adjacent lines from being concatenated after non-ASCII characters.
- International address resolution: added query-time Lithuanian/Baltic street and district aliases (`gatvė` ↔ `g.`, `rajonas` → `rajono savivaldybė`), ISO-prefixed postcode matching (`LT-14028`), leading house-number range lookup (`12–16`), `No.`/`Nr.` house-number prefix handling, and trailing admin-type qualifier handling (`Prefecture`, `Region`, `Province`).

### Changed
- Upgraded workspace to Rust 2024 edition (`resolver = "3"`, `rust-version = "1.85"`) and cleaned up Cargo manifest warnings.
- Expanded live mobile offline pack catalog to 51 packs (`world_base` + 50 metros).
- Split focus-scoped street/POI rescue out of `crates/engine/src/resolve.rs` into `crates/engine/src/rescue.rs`.

## [v0.2.1] - 2026-11-29

### Added
- Geo-aware mobile pack selection (`TexspacePackManager.ensureEngine`, `texspace pull --mobile --near LAT,LON`) with offline catalog fallback and optional LRU eviction.
- Built-in `ruzstd` decompression in `libtexspace_ffi` (`texspace_decompress_zstd`) and Android JNI, removing external zstd SDK dependencies.
- Automated crates.io publishing in `.github/workflows/release.yml` on version tags.

## [v0.2.0] - 2026-11-29

### Added
- Mobile offline SQLite pack builder (`texspace pack-mobile`) and downloader (`texspace pull --mobile`) with parity-aware chord thinning and a global `world_base.db` gazetteer.
- Router-less `multi_pack` mode (`TexspaceEngine::open_packs`) auto-mounting loose `*.db` packs.
- Native iOS Swift Package (`mobile/ios/`) and Android Kotlin/JNI library (`mobile/android/`), plus 7-platform release artifacts in `.github/workflows/release.yml`.

## [v0.1.0] - 2026-11-29

### Added
- Initial release of `texspace` and all 7 workspace crates (`texspace`, `texspace-engine`, `texspace-index`, `texspace-ingest`, `texspace-text`, `texspace-spatial`, `texspace-ffi`).
- Partitioned mmap SQLite + S2 index across 127 global shards (`router.db`, `core.db`, optional `parcels.db` and `buildings.db` sidecars) hosted on Cloudflare R2.
- Forward, structured, reverse, autocomplete, nearby, batch, private overlay, HTTP server (Pelias GeoJSON + MapLibre demo UI), stdio MCP server, C ABI, and Python SDK.
