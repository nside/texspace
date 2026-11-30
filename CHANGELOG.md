# Changelog

All notable changes to `texspace` are documented in this file.

## [Unreleased]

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
