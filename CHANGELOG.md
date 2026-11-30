# Changelog

All notable changes to `texspace` are documented in this file.

## [v0.2.0] - 2026-11-29

### Added
- **Mobile Offline Data Packs (`crates/index/src/mobile.rs`, `texspace pack-mobile`, `texspace pull --mobile`):**
  - Extract compact 4 KB-page SQLite city/metro packs directly from existing shards with parity-aware chord-deviation rooftop thinning (`<= 15 m` max deviation, ~55–70% smaller address tables, keeping all alphanumeric house numbers, endpoints, bends, and stride-4 anchors).
  - Global base gazetteer builder (`world_base.db`) with S2-coarsened entity coverings (`91.7 MB` raw / `31.7 MB` zstd for `108,898` global countries, regions, counties, 53k+ cities/towns, 17,957 IATA airports, and iconic landmarks).
  - **17 pre-built mobile offline packs** published live on Cloudflare R2 (`https://shards.texspace.dev/mobile/latest.json`) — `world_base` (`31.7 MB`) + 16 global metros (`5.1–43.6 MB` zstd).
  - `texspace pull --mobile [--list] <packs> -o <dir>` CLI support with parallel downloads, SHA-256 verification, and zero-config decompression.
- **Router-less Multi-Pack Engine (`crates/engine/src/router.rs`):**
  - `TexspaceEngine::open_packs` / `open_packs_with_overlays` + auto-detection of loose `*.db` mobile packs in any directory (`multi_pack` mode, zero `router.db` rebuild on device, `9.8 MB` peak dirty memory / `25.0 MB` RSS across 3 mounted packs).
- **Native iOS Swift & Android Kotlin SDKs (`mobile/ios/`, `mobile/android/`, `crates/ffi`):**
  - Added `staticlib` C ABI target (`4.4 MB` native library), `texspace_open_packs`, and `texspace_version`.
  - Swift Package (`TexspaceEngine`, `TexspacePackManager`, universal `build_xcframework.sh` for iOS device + simulator + macOS).
  - Android Gradle/CMake/JNI library (`TexspaceEngine.kt`, `TexspacePackManager.kt`, `build_android_libs.sh` for `arm64-v8a` / `armeabi-v7a` / `x86_64`).
- **7-Platform Automated Release Pipeline (`.github/workflows/release.yml`):**
  - Pre-compiled release artifacts for Linux (`x86_64`, `aarch64`), macOS (`arm64`, `x86_64`), Windows (`x86_64`), universal iOS/macOS `TexspaceFFI.xcframework.zip`, Android JNI `.zip`, and unified `SHA256SUMS.txt`.
- **Tests:** Added hermetic multi-pack integration test (`crates/engine/tests/mobile_packs.rs`) and C ABI `texspace_open_packs` test (`crates/ffi/src/lib.rs`) — 68/68 workspace tests passing.

## [v0.1.0] - 2026-11-29

### Added
- **Planet-Scale Pure-Rust Geocoder (127 Shards, 1.21B Spatial Records):**
  - Full-planet index across 127 shards (`73.3M` spatial entities, `390.9M` exact rooftops, `750.7M` Tier-2.5 S2-clustered building rooftops across 59 Tier-1 shards, `2.83M` global postcodes, `17,957` IATA airports) hosted on Cloudflare R2 (`https://shards.texspace.dev/latest.json`).
  - Planet Router v3 (`router.db`) with compressed RoaringBitmap shard postings, Wikipedia/population prominence hints, and 4.27M-place global admin/landmark trigrams.
  - Spatial-first TEXSPACE DFS over S2 `CellUnion` footprints with Focus-Scoped Lazy AMR Expansion, Double Metaphone phonetics, CJK/European multi-script grammars, sub-premise & PO Box intelligence, Plus Codes & DMS coordinates, and a compiled 48-tree pure-Rust GBDT ranker with Platt confidence calibration (`96.4%` Top-1 on 440-query strictly blind 6-continent shootout, `0.0%` hallucination FPR).
- **Full Product API Surface:**
  - CLI (`pull`, `query`, `structured`, `reverse`, `autocomplete`, `nearby`, `batch`, `build-overlay`, `serve`, `mcp`, `audit`, `eval`), HTTP server with embedded MapLibre GL demo & 10k-row CSV batch geocoder UI, Pelias GeoJSON + compact JSON + OpenAPI 3.1 + `/llms.txt`, native stdio MCP server (7 tools), C ABI (`libtexspace_ffi`), zero-dependency Python SDK, and pluggable private overlay shards.
- **Published on crates.io:** All 7 workspace crates (`texspace`, `texspace-engine`, `texspace-index`, `texspace-ingest`, `texspace-text`, `texspace-spatial`, `texspace-ffi`).
