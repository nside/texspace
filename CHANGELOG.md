# Changelog

All notable changes to `texspace` are documented in this file.

## [Unreleased]

### Added
- **Deeper global rooftop & cadastral parcel coverage (`416.2M` rooftops across `128/128` shards, `12.4M` parcel polygons across `9` shards)**:
  - Eliminated all 24 previously zero-rooftop shards (`0 / 128` zero-rooftop shards) via a fast 2-pass parallel OSM PBF address extractor (`read_osm_addresses_only` with `addr:place`/`addr:suburb` fallback and multi-housenumber splitting) and expanded 44-region `scripts/enrich_osm_addresses.py`, adding +17.7M rooftops across Russia, Ukraine, Belarus, Greece/Turkey/Cyprus, Gulf/Levant, Egypt/North/West/East/Southern Africa, Central Asia, India, Southeast Asia, China, and Central America/Caribbean.
  - Generalized global cadastral parcel ingestion (`crates/ingest/src/parcels.rs`, `texspace build-parcels --bbox`, `scripts/build_parcels.py`) supporting `.geojson.gz`, `.ndjson.gz`, `.csv.gz`, `.tsv.gz`, 30+ global APN/cadastral ID aliases, and 6–20 char global APN query lookup (enabling direct `APN 75104000AE0003` lookups across all 12.2M French Cadastre Etalab parcels + 99k Vancouver parcels + CA/HI).
- **Built-in offline IANA Timezone engine (`tz.db`)**: sub-millisecond `(lat, lon)` -> IANA timezone ID, abbreviation, UTC/standard/DST offsets, DST status, and RFC 3339 local time for any past, present, or future Unix timestamp via pure-Rust RFC 8536 TZif v2/v3 + POSIX TZ footer evaluation (`crates/index/src/timezone.rs`). Wired across Rust (`TexspaceEngine::timezone`), CLI (`texspace timezone`, `texspace build-tz`), HTTP (`GET /v1/timezone` accepting `lat`/`lon`, `point.lat`/`point.lon`, or Google-style `location=lat,lon`; `POST /v1/timezone/batch`), MCP (`geocode_timezone`), C ABI (`texspace_timezone_json`), Python SDK (`geo.timezone()`), automatic GeoIP timezone enrichment (`geoip()` fills `timezone` from sibling `tz.db`), and reproducible builder `scripts/build_tz.py` (`timezone-boundary-builder` + IANA TZDB).
- **Built-in offline GeoIP (`geoip.db`)**: sub-millisecond IPv4/IPv6 + BGP ASN/org lookup and RFC private/bogon classification across Rust (`TexspaceEngine::geoip`), CLI (`texspace geoip`, `texspace build-geoip`), HTTP (`GET /v1/geoip`, `POST /v1/geoip/batch`, and `focus.ip=<ip|auto>` spatial search biasing), MCP (`geocode_geoip`), C ABI (`texspace_geoip_json`), and Python SDK (`geo.geoip()`), plus reproducible builder `scripts/build_geoip.py` (DB-IP City Lite + IPtoASN).
- **Live incremental OSM diff replication & zero-downtime hot-reload**: pure-Rust streaming `.osc`/`.osc.gz` parser (`crates/ingest/src/osm_diff.rs`), atomic LSM-style `osm_delta.db` store with base-shard `<delete>` tombstone suppression (`crates/index/src/delta.rs`), CLI `texspace apply-osc` and `texspace sync-osm` (`minute`/`hour`/`day`/Geofabrik), and `texspace serve --osm-sync` background worker with automatic inode/mtime hot-reload.
- **Automatic deterministic non-Latin romanization (`crates/text/src/romanize.rs`)**: Chinese Pinyin, Japanese Hepburn Kana, Korean Hangul, Cyrillic, Greek, Hebrew, Arabic, and Thai romanization wired into both `IndexBuilder` and focus-scoped query rescue (zero rebuild required on existing shards).
- **128th planet shard (`fr_center`) & expanded `jp_chubu`**: raises planet coverage to **99.984%** of world cities ≥50k (12,402 / 12,404), plus Geofabrik OSM rooftop enrichment pipeline (`scripts/enrich_osm_addresses.py`) injecting 4.75M Taiwan rooftops (`tw_hk_mo`) and 729k Romania/Bulgaria rooftops (`eu_east`).
- **Strictly independent 9-country third-party global eval suites** (`eval/third_party_global_dev.json`, `eval/third_party_global_holdout.json`, `scripts/build_third_party_global_eval.py`).

### Fixed
- Residual-token fuzzy anti-hijack guard in `crates/text/src/trigram.rs` (eliminates generic suffix hijacking across transit stations and opposite-directional streets).
- Compact-locality polygon containment guard and European omitted-given-name street rescue (`Rue Gambetta` ↔ `Rue Léon Gambetta`) for multi-commune rural postal codes.
- Queens/Hawaii hyphenated house numbers vs ascending same-parity building ranges (`31-13` → `3113`, `2-40` → `2`), directional swap co-emission (`W Broadway` ↔ `Broadway W`), North American highway prefixes & frontage roads (`FM`, `SH`, `SR`, `US`, `NB`/`SB`/`SVRD`), leading commercial sub-premises (`Part Ground`, `Level 5`, `Shop 4`, `Flat 3B`), CJK floor/room & Taiwan section normalization (`內湖路1段607號4樓`, `6樓之1`), HTML entity unescaping, and Australian/UK LGA wrapper label deduplication.
- Cross-shard remote local-admin drop guard with exact-token grounding (blocks fuzzy village typos like `Longdon` from neutralizing `London` grounding).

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
