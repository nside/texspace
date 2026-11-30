# Roadmap

Design notes, completed milestones, and open work for `texspace`.

## Implemented

- **Spatial-first core (`crates/spatial`, `crates/text`, `crates/engine`):** S2 `CellUnion` footprints stored with sign-bit-flipped Hilbert keys in read-only mmap SQLite; contiguous `u64`-bitmask subsequence mapping; in-RAM galloping intersection DFS; focus-scoped lazy rescue for street typos, omitted suffixes, Double Metaphone phonetics, and local POIs.
- **4-tier address resolution (`crates/index/src/reader.rs`):** Situs parcel polygons (`parcels.db`), exact rooftop points (`addresses`), S2 Level-16 building-snapped interpolation (`buildings.db`), and curved polyline interpolation with outlier filtering.
- **Ranking & diagnostics (`crates/engine/src/ranker.rs`, `gbdt_model.rs`):** Compiled depth-3 GBDT ranker with Platt confidence calibration, selectable ranking profiles (`balanced`, `delivery`, `real_estate`, `consumer`, `emergency`), explicit `match_level`, and token conflict reporting.
- **Global sharded index (`crates/ingest`, `crates/index/src/shard.rs`):** 127 geographic shards behind `router.db` (`RoaringBitmap` shard postings, GeoNames population/Wikipedia prominence hints, global admin/landmark trigrams) built from Overture Maps, OSM, OpenAddresses/NAD/BAN/G-NAF/NAR, and GeoNames.
- **Query & server surface (`crates/cli`, `crates/ffi`):** Forward, structured, reverse, prefix autocomplete, relational `nearby`, parallel CSV/NDJSON batch, private overlay shards (`--overlay`), Pelias-compatible HTTP server + embedded MapLibre demo, stdio MCP server, C ABI, and Python ctypes bindings.
- **Offline mobile packs (`crates/index/src/mobile.rs`, `mobile/`):** Chord-thinned city/metro SQLite packs, S2-coarsened `world_base.db`, router-less `multi_pack` mode, built-in `ruzstd` decompression in `libtexspace_ffi`, geo-aware pack selection (`--near` / `ensureEngine`), iOS Swift Package, Android Kotlin/JNI library, and 51 pre-built packs on Cloudflare R2.

## In progress / open work

- **Real-world edge cases & international address quality:**
  - Continue tightening suburb/locality polygon hierarchy rules (e.g., `Macrohood` suburbs vs. regional LGA centroids) and postal/street conventions across non-US registries.
  - Expand romanization and transliteration coverage for native-script street records (CJK, Cyrillic, Arabic, Greek) that lack upstream `name:en` aliases.
  - Split remaining large engine modules (`resolve.rs`, `router.rs`) and replace ad-hoc heuristic penalties with cleaner general scoring features.
- **Multi-source entity conflation:**
  - Deterministic spatial + lexical deduplication across OSM, Overture, OpenAddresses, WOF, and GeoNames with stable canonical IDs and merged source provenance.
- **Incremental freshness:**
  - Automated monthly shard builds (`vYYYY.MM`) tracking upstream Overture Maps and OSM snapshots, plus binary diff updates for mobile packs.
- **Fuzzing & regression gates:**
  - Property-based fuzzing for worst-case DFS branching, malformed Unicode, and memory bounds, paired with automated CI regression gates.
- **Additional targets:**
  - Browser WASM build (`texspace-wasm`) against mobile packs.
  - Native DuckDB extension (`texspace_geocode(addr)`) for in-SQL batch geocoding.
  - Broader optional parcel sidecars (`parcels.db`) where open county/national cadastral data is available.
