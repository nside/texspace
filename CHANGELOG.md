# Changelog

All notable changes to `texspace` are documented in this file.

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
