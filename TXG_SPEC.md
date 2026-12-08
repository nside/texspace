# TXG — TEXSPACE GeoArchive Specification (v4)

**Status:** Stable v4 (`TXGR\x04` / `TXGS\x04`, clean breaking format replacing v2/v3) + Sidecar Archives (`TXGZ\x01` / `TXGL\x01` / `TXGO\x01`)  
**Goal:** Cloud-native, immutable, HTTP-Range-queryable binary geocoding, timezone, spatial-join, and private-overlay archives that serve planet-scale forward geocoding, address verification, autocomplete, reverse geocoding, point-in-polygon spatial joins, and relational nearby search directly from static object storage (S3, Cloudflare R2, GCS, or local disk) with **zero backend servers**.

---

## 1. Design Principles

1. **Minimize HTTP round-trips (2–3 RTTs cold, 1–2 RTTs warm):**
   Every lookup index uses a **single-level in-memory fence-key directory** embedded in the file's Root Block (`bytes 0..root_end`, typically `32–128 KB`). A client fetches the Root Block once per archive, caches it in memory/IndexedDB, and resolves every subsequent key directly to a single compressed leaf block (`16–32 KB`) with **zero intermediate B-tree hops**.
2. **Hilbert-clustered entity & address layout:**
   All entities inside a shard are assigned dense sequential IDs (`hilbert_id: u32`) ordered by `S2CellId(lat, lon)` at level 30. Nearby streets, POIs, and addresses share the same `32 KB` block, enabling:
   - Single-range reverse geocoding (`s2_cell` -> 1–2 `ENTS` blocks + `ADDR` block).
   - Single-range local fuzzy/typo rescue (fetch the S2 neighborhood's `ENTS` block and run Levenshtein/Metaphone in RAM instead of fetching global trigram lists over HTTP).
   - High-ratio delta-coordinate compression (`~4–6 bytes/rooftop` compressed).
3. **Deterministic, immutable byte ranges for CDN caching:**
   All leaf blocks have fixed byte offsets computed at build time. Every client querying `"san francisco"` or `"london"` requests the exact same `Range: bytes=start-end`, enabling high edge-cache hit ratios on Cloudflare / CloudFront / Fastly.
4. **Sans-I/O execution model:**
   Query planning and decoding are pure Rust (`no C/SQLite dependencies`, `wasm32-unknown-unknown` compatible). Callers supply any async or sync byte-range transport (`fetch()` in browsers/Workers, `reqwest`/HTTP in CLI, `pread`/`mmap` on disk).

---

## 2. Primitives & Framing

- **Endianness:** Little-endian for all fixed-width integers (`u16`, `u32`, `u64`, `i32`).
- **Varints:**
  - `uvarint`: unsigned LEB128 (`u64`).
  - `svarint`: ZigZag-encoded signed LEB128 (`i64`, `(v << 1) ^ (v >> 63)`).
- **Strings:** `uvarint(byte_len)` followed by UTF-8 bytes.
- **Coordinates:** Quantized WGS-84 degrees `lat_e7 = round(lat * 1e7) as i32`, `lon_e7 = round(lon * 1e7) as i32` (`~1.1 cm` precision).
- **Compression (`compression: u8`):**
  - `0`: Uncompressed raw bytes.
  - `1`: Raw DEFLATE (RFC 1951, CDN/browser default).
  - `3`: Pure-Rust LZ4 block compression (local NVMe `mmap` ultra-fast decode; lossless round-trip via `texspace repack-txg`).
- **Front-coded sorted strings:** Within a sorted leaf block, each key is stored as:
  `uvarint(shared_prefix_bytes) | uvarint(suffix_bytes) | suffix_utf8`
  relative to the immediately preceding key (`shared_prefix_bytes = 0` for the first entry).
- **Block reference:** `(offset: u64, comp_len: u32, raw_len: u32)` — absolute byte range `offset .. offset + comp_len` inside the archive.

---

## 3. Archive Type 1: Global Router (`router.txg`)

Maps normalized attribute strings across up to `65,535` geographic shards (`u16` shard IDs) and embeds boot-resident postal prefixes, top global places, popularity-tiered `HOT_PLACES`, full `ADMIN` blocks, and a lazy global `ADMIN_TRIGRAM` typo-recovery index.

### 3.1 Fixed 64-Byte Header (`bytes 0..64`)

| Offset | Size | Field | Description |
|---:|---:|---|---|
| `0` | 8 | `magic` | ASCII `TXGR` + version `\x04\x00\x00\x00` |
| `8` | 1 | `compression` | Block compression codec (`0` = None, `1` = Deflate, `2` = Zstd decode, `3` = LZ4) |
| `9` | 1 | `flags` | Bitmask (reserved, `0`) |
| `10` | 2 | `shard_count` | Number of shards in catalog (`u16`, up to `65,535`; `128` in planet build) |
| `12` | 4 | `reserved` | `0` |
| `16` | 8 | `root_offset` | Byte offset of Root Block (`64`) |
| `24` | 8 | `root_comp_len` | Compressed byte length of Root Block (`~376 KiB` in 128-shard planet build) |
| `32` | 8 | `root_raw_len` | Uncompressed byte length of Root Block (`~646 KiB`) |
| `40` | 8 | `total_attrs` | Total normalized routing attributes across all blocks (`~55.2M`) |
| `48` | 8 | `total_admins` | Total global admin entries across all blocks (`~7.4M`) |
| `56` | 8 | `created_unix` | Build timestamp (Unix seconds UTC) |

### 3.2 Router Root Block (compressed)

1. **Shard Catalog (`uvarint(shard_count)` entries):**
   - `shard_id: String` (e.g. `"us_ca"`)
   - `rel_path: String` (e.g. `"shards/us_ca.txg"`)
   - `min_lat_e7: i32, min_lon_e7: i32, max_lat_e7: i32, max_lon_e7: i32`
   - `entity_count: uvarint`, `address_count: uvarint`
   - `shard_root_end: uvarint` (exact byte length `HEADER_SIZE + root_comp_len + admin_names_comp_len` so clients fetch header, root, and `ADMIN_NAMES` in 1 Range read)
2. **Attribute-Shard Fence Directory (`attr_fences`, `uvarint(n_blocks)` entries):**
   - Front-coded `first_key: String` (lexicographically smallest `attr_norm` in block)
   - `offset_delta: svarint` (signed delta from previous block's `offset + comp_len`, base = `root_offset + root_comp_len`)
   - `comp_len: uvarint`, `raw_len: uvarint`
3. **Admin-Place Fence Directory (`admin_fences`):**
   - Same front-coded fence format over all global admin/landmark blocks (`~56 KiB` raw target).
4. **Popularity-Tiered `HOT_PLACES` Fence Directory (`hot_place_fences`):**
   - Same front-coded fence format over ~200k–300k prominent cities, boroughs, airports, campuses, and landmarks (`~32 KiB` raw target) so unfocused 4/6/8-char prefixes (`"San "`, `"New "`, `"Saint "`) never starve on alphabetical village blocks.
5. **Lazy Global `ADMIN_TRIGRAM` Fence Directory (`trigram_fences`):**
   - Same front-coded fence format over 3-char character trigrams (`~48 KiB` raw target). Fetched **only** on global char-0/1 typo misses (`"Kondon"`, `"Parys"`, `"Tokio"`): 0 bytes overhead on normal queries.
6. **Boot-Resident `postal_prefixes` Table (0 extra RTTs):**
   - `uvarint(n_prefixes)` front-coded 3-char unambiguous postal prefixes mapped to `uvarint(n_sids)` + `u16` shard IDs.
7. **Boot-Resident `top_admins` Block (0 extra RTTs):**
   - `uvarint(byte_len)` + encoded `RouterAdminRow` block of top global countries, regions, and major cities (`<= 4,000` rows) for 0-RTT routing and instant typeahead.

### 3.3 Attribute-Shard Leaf Blocks (`~96 KiB` raw / `~28 KiB` compressed)

- `uvarint(entry_count)`
- Sorted front-coded entries:
  - `shared_prefix: uvarint`, `suffix: String`
  - `shard_set: ShardSet` (variable-width `u16` shard set: sparse list for low cardinality or dense multi-word bitmask for high cardinality, scaling cleanly past 128 shards)
  - `n_top: u8` (`0..=3`) followed by `n_top` inline `(shard_id: u16, pop_q8: u8)` prominence hints for zero-extra-RTT shard ranking on ambiguous multi-shard places

### 3.4 Admin-Place, `HOT_PLACES`, and `ADMIN_TRIGRAM` Leaf Blocks

- **`ADMIN` & `HOT_PLACES` Blocks** (`uvarint(entry_count)`, sorted front-coded by `name_norm`):
  - `shared_prefix: uvarint`, `suffix: String` (normalized key)
  - `display_name: String` (empty means reuse `name_norm`)
  - `layer: u8`, `pop_q8: u8`, `shard_idx: u16`
  - `lat_e7: i32`, `lon_e7: i32`
- **`ADMIN_TRIGRAM` Blocks** (`uvarint(entry_count)`, sorted front-coded by 3-char `trigram`):
  - `shared_prefix: uvarint`, `suffix: String`
  - `uvarint(n_candidates)` (`<= 48`) tuples of `(shard_idx: u16, pop_q8: u8, name_norm: String)`

---

## 4. Archive Type 2: Spatial Shard (`<shard>.txg`)

Self-contained archive for one geographic shard (usable standalone or routed via `router.txg`).

### 4.1 Fixed 64-Byte Header (`bytes 0..64`)

| Offset | Size | Field | Description |
|---:|---:|---|---|
| `0` | 8 | `magic` | ASCII `TXGS` + version `\x04\x00\x00\x00` |
| `8` | 1 | `compression` | Block compression codec (`0` = None, `1` = Deflate, `2` = Zstd decode, `3` = LZ4) |
| `9` | 1 | `flags` | Bitmask (reserved, `0`) |
| `10` | 2 | `reserved_u16` | `0` |
| `12` | 4 | `entity_count` | Total Hilbert-ordered entities in shard |
| `16` | 8 | `root_offset` | Byte offset of Root Block (`64`) |
| `24` | 8 | `root_comp_len` | Compressed byte length of Root Block (`~121 KiB` median across 128 shards) |
| `32` | 8 | `root_raw_len` | Uncompressed byte length of Root Block |
| `40` | 8 | `address_count` | Total rooftop/parcel addresses in shard |
| `48` | 8 | `attr_count` | Total normalized attributes in shard |
| `56` | 8 | `created_unix` | Build timestamp (Unix seconds UTC) |

### 4.2 Shard Root Block (compressed)

1. **Shard Metadata:** `shard_id: String`, `min_lat_e7..max_lon_e7: 4×i32`, `admin_names_block: (rel_offset, comp_len, raw_len)`.
2. **`MACRO_POLY` Fence Directory (`macro_poly_fences`):** `(first_admin_idx, last_admin_idx, min_lat_e7..max_lon_e7, BlockRef)` — partitioned `~24 KiB` polygon blocks replacing legacy monolithic `ADMIN_MACRO` blobs.
3. **`ATTR` Fence Directory (`attr_fences`):** front-coded `first_attr_norm` + `BlockRef` (zero separate `POST_dir` in `ShardRoot`).
4. **`ENTS` Hilbert Fence Directory (`ent_fences`):** `(first_hilbert_id: u32, first_s2_cell: u64, last_s2_cell: u64, BlockRef)`.
5. **`ADDR` Fence Directory (`addr_fences`):** `(first_street_hilbert_id: u32, first_hn_key: u64, BlockRef)`.
6. **`ADMIN` Local Fence Directory (`admin_fences`):** `(first_s2_cell: u64, last_s2_cell: u64, BlockRef)`.
7. **`RGEO` Hilbert Reverse Fence Directory (`rgeo_fences`):** `(first_s2_cell: u64, last_s2_cell: u64, BlockRef)`.
8. **`POIS` Hilbert POI Fence Directory (`poi_fences`):** `(first_s2_cell: u64, last_s2_cell: u64, BlockRef)`.
9. **`POI_TOK` Inverted Token Fence Directory (`poi_tok_fences`):** front-coded distinctive POI token -> `BlockRef`.
10. **`ST_TOK` Inverted Street-Token Fence Directory (`st_tok_fences`):** front-coded distinctive street token -> `BlockRef`.

### 4.3 Contiguous `ADMIN_NAMES` & Partitioned `MACRO_POLY`

- **`ADMIN_NAMES`** is written immediately after `ShardRoot` so a single `0..shard_root_end` HTTP Range probe boots the shard with all macro admin `(layer, pop_q8, front_coded name)` strings in RAM.
- **`MACRO_POLY`** partitions macro admin geometries (`Country`, `Region`, `County`, `Locality`) into `~24 KiB` bbox-fenced blocks. Supports both `O(log B)` single-Range lookup by `admin_idx` (bare-place coordinates/GeoJSON) and union-bbox point filtering for reverse PIP without downloading multi-megabyte country polygons.

### 4.4 Section 1 & 2 — `ATTR` Leaf Blocks & Bucketed `POST` Pages

Sorted by `attr_norm`. Each `AttrRow` stores:
- Front-coded `attr_norm`, `idf_q8: u8`, `entity_count: uvarint`
- `footprint_cell_count: uvarint` + sorted S2 CellUnion cell IDs (`first` raw `u64`, subsequent `uvarint` deltas)
- `posting_mode: u8`:
  - `0` (`Inline`, `pair_count <= 64`): `uvarint(pair_count)` + sorted `(s2_cell_delta, hilbert_id)` pairs
  - `1` (`SpilledPages`): `uvarint(n_pages)` direct page descriptors `(first_s2_cell: u64, last_s2_cell: u64, rel_offset: uvarint, comp_len: uvarint, raw_len: uvarint, sub_idx: uvarint)` pointing straight into bucketed `POST` pages (up to 128 small spilled lists packed per `~32 KiB` page; zero `POST_dir` overhead in `ShardRoot`).

### 4.5 Section 3 — SoA Columnar `ENTS` Blocks (`~32 KB` compressed)

Entities sorted by `(s2_cell_l30(lat, lon), layer, original_entity_id)` and stored in Structure-of-Arrays (SoA) columnar layout for higher compression and cache locality:
- `uvarint(n)`, then contiguous columns: `s2_cell` deltas, `layer: [u8]`, `source: [u8]`, `pop_q8: [u8]`, `flags: [u8]`, `lat_e7` `svarint` deltas, `lon_e7` `svarint` deltas, 5-slot `parent_admins` (`pmask: u8` + present `uvarint` indices for `[country, region, county, locality, sublocality]`, elided in 0 bytes when `ENT_FLAG_SAME_PARENTS = 0x04`), `names: [String]`, and multi-segment delta-e7 `polylines` (when `ENT_FLAG_HAS_POLYLINE = 0x02`).
- Pack-time 5-slot parent resolution promotes canonical megacities (`London`, `Tokyo`, `Brisbane`) over LGA/borough wrappers while preserving sub-locality in slot `4`.

### 4.6 Section 4 — SoA Columnar `ADDR` Blocks (`~16 KB` compressed)

Sorted by `(street_hilbert_id, hn_sort_key)`. Begins with a mini postcode dictionary (`uvarint(n_pcs)` + strings) and `uvarint(n)`, followed by SoA columns:
- `street_hilbert_id` deltas, `addr_flags: [u8]`, `postcode_idx` (`uvarint`), `lat_e7` & `lon_e7` `svarint` deltas, front-coded `housenumber` strings, then sparse tail columns for flagged rows:
  - `addr_flags & 0x01` (`ADDR_FLAG_IS_PARCEL`): cadastral parcel APN string
  - `addr_flags & 0x02` (`ADDR_FLAG_CUSTOM_LOCALITY`): `uvarint(locality_macro_idx)` cross-border arterial override
  - `addr_flags & 0x04` (`ADDR_FLAG_HAS_RANGE`): `uvarint(to_hn)` upper bound for ranged addresses/parcels
  - `addr_flags & 0x08` (`ADDR_FLAG_RANGE_ANCHOR`): interpolated road-segment range endpoint (e.g. TIGER/NRN)

### 4.7 Sections 5–9 — `ADMIN`, `RGEO`, `POIS`, `POI_TOK`, and `ST_TOK`

- **`ADMIN` Local Blocks (`admin_fences`):** `Macrohood`, `Neighbourhood`, and `PostalCode` entities sorted by `s2_cell_l30` for fine-grained reverse geocoding and display labels.
- **`RGEO` Hilbert Reverse Tiles (`rgeo_fences`):** `~16 KiB` raw spatial tiles indexing rooftops & parcels directly by `s2_cell_l30` with street names and 5-slot parents for 1-RTT global reverse geocoding (`2.6 m` median error across 120 global points).
- **`POIS` Category-Tagged Hilbert Spatial Blocks (`poi_fences`):** `~24 KiB` raw SoA blocks containing `LAYER_CAMPUS | LAYER_LANDMARK | LAYER_VENUE` entities with 5-slot parents and a pack-time `category_bits: u16` bitmask (16 categories: `TRANSIT`, `HOSPITAL`, `PARK`, `MUSEUM`, `LIBRARY`, `SCHOOL`, `HOTEL`, `AIRPORT`, `COFFEE`, `RESTAURANT`, `GROCERY`, `PHARMACY`, `BANK`, `STADIUM`, `CIVIC`, `ATTRACTION`) for high-precision multilingual serverless `nearby` search.
- **`POI_TOK` & `ST_TOK` Inverted Token Blocks (`poi_tok_fences`, `st_tok_fences`):** Front-coded distinctive token -> delta-encoded `hilbert_id` postings for fast sub-name POI matching and partial/surname street rescue inside a focus shard.
- **Lossless Codec Repacking:** `texspace repack-txg` transcodes every block losslessly between `deflate` (CDN/WASM default, `17.9 GB` full planet), `lz4` (local NVMe `mmap` fast decode), and `none`.

---

## 5. Archive Type 3: Timezone Archive (`tz.txg`, magic `TXGZ`)

Packs all 444 IANA timezone polygon boundaries plus RFC 8536 TZif v2/v3 DST rule blobs into a single static HTTP-Range file (`~4.6 MB`).

### 5.1 Fixed 32-Byte Header (`bytes 0..32`)

| Offset | Size | Field | Description |
|---:|---:|---|---|
| `0` | 8 | `magic` | ASCII `TXGZ` + version `\x01\x00\x00\x00` |
| `8` | 1 | `compression` | Block compression codec (`1` = Deflate) |
| `9` | 3 | `reserved` | `0` |
| `12` | 8 | `root_offset` | Byte offset of Root Block (`32`) |
| `20` | 4 | `root_comp_len` | Compressed byte length of Root Block (`~22 KB`) |
| `24` | 4 | `root_raw_len` | Uncompressed byte length of Root Block |
| `28` | 4 | `reserved` | `0` |

### 5.2 Root & Data Blocks

- **Initial Probe (`64 KiB`):** Fetches the header and complete Root Block in 1 RTT (`zones: Vec<(tzid, tzif_block)>` + `polys: Vec<(zone_idx, bbox_e7, poly_block)>`).
- **Polygon Blocks:** Delta-E7 exterior ring + hole rings compressed with Deflate; only `1–2` bbox-overlapping polygons and their tiny TZif rule blobs are fetched in Round 2.
- **Ocean fallback:** Coordinates matching zero polygons resolve in 0 extra RTTs to nautical `Etc/GMT±N`.

---

## 6. Archive Type 4: Polygon Spatial-Join Layer (`*.txg`, magic `TXGL`)

"PMTiles for Point-in-Polygon" — packs any GeoJSON `FeatureCollection` or `.geojsonl` of `Polygon` / `MultiPolygon` features with arbitrary JSON properties (`texspace pack-layer`) into a single immutable HTTP-Range file.

### 6.1 Fixed 32-Byte Header (`bytes 0..32`)

| Offset | Size | Field | Description |
|---:|---:|---|---|
| `0` | 8 | `magic` | ASCII `TXGL` + version `\x01\x00\x00\x00` |
| `8` | 1 | `compression` | Block compression codec (`1` = Deflate) |
| `9` | 3 | `reserved` | `0` |
| `12` | 4 | `feature_count` | Total polygon/multipolygon features |
| `16` | 4 | `root_comp_len` | Compressed byte length of Root Block (at offset `32`) |
| `20` | 4 | `root_raw_len` | Uncompressed byte length of Root Block |
| `24` | 8 | `created_unix` | Build timestamp (Unix seconds UTC) |

### 6.2 Root Directory & Bundled Feature Blocks

- **Root Block (`bytes 32 .. 32 + root_comp_len`, written via two-pass exact reservation):**
  - `layer_name: String`, `description: String`, `uvarint(feature_count)`
  - Entries sorted **smallest bbox area first** (nested enclaves match ahead of enclosing zones):
    `id: String | 4×i32 (min_lat_e7..max_lon_e7) | BlockRef(offset, comp_len, raw_len)`
- **Feature Block (1 Range read fetches BOTH properties and geometry):**
  - `properties_json: String` (arbitrary JSON object preserved verbatim)
  - `uvarint(polygon_count)` → for each polygon: delta-E7 `exterior_ring` + `uvarint(hole_count)` + delta-E7 `hole_rings`
- **Single-RTT small archives:** Initial probe is `64 KiB` (`LAYER_INITIAL_PROBE_BYTES`); any `TXGL` archive `<= 64 KiB` serves header, root, and all feature blocks from a single HTTP 206 read.

---

## 7. Archive Type 5: Private Overlay Archive (`*.txg`, magic `TXGO`)

Packs private CSV, TSV, or GeoJSON site catalogs (stores, warehouses, EV chargers, hubs; `texspace pack-overlay`) into a single S2 Hilbert-clustered + term-indexed static HTTP-Range archive that fuses seamlessly into `search`, `autocomplete`, `reverse`, and `nearby`.

### 7.1 Fixed 32-Byte Header (`bytes 0..32`)

| Offset | Size | Field | Description |
|---:|---:|---|---|
| `0` | 8 | `magic` | ASCII `TXGO` + version `\x01\x00\x00\x00` |
| `8` | 1 | `compression` | Block compression codec (`1` = Deflate) |
| `9` | 3 | `reserved` | `0` |
| `12` | 4 | `site_count` | Total Hilbert-ordered private sites |
| `16` | 4 | `root_comp_len` | Compressed byte length of Root Block (at offset `32`) |
| `20` | 4 | `root_raw_len` | Uncompressed byte length of Root Block |
| `24` | 8 | `created_unix` | Build timestamp (Unix seconds UTC) |

### 7.2 Root Directory, Site Blocks & Term Blocks

- **Root Block:** `name: String`, `description: String`, `bbox_e7: 4×i32`, `site_count: uvarint`,
  - `site_fences: Vec<(first_site_idx, last_site_idx, first_s2, last_s2, BlockRef)>` (128 S2-sorted sites/block — enables both O(1) ID lookup and S2 cap `nearby` scans)
  - `term_fences: Vec<StrFence>` (256 alphabetically sorted terms/block — supports exact, prefix, and bounded Damerau-Levenshtein fuzzy lookup in RAM)
- **Site Blocks:** Delta `site_idx`, `s2_cell_l30: u64`, `lat_e7: i32`, `lon_e7: i32`, `id`, `name`, `category`, `address`, `properties_json`.
- **Term Blocks:** Sorted `(term: String, delta_encoded site_indices: Vec<u32>)`.

---

## 8. Query Execution & Wire Budget

| Operation | Typical RTTs (Cold / Warm) | Typical Wire Transfer |
|---|---:|---:|
| Boot (`router.txg` header + 376 KiB root via `512 KiB` probe) | **1** / 0 (cached) | `~376 KiB` once (cached across sessions) |
| Global Forward / Verify (440-query Third-Party Global Holdout) | 5–7 / **3–4 p50** | `~170–260 KB` warm session |
| Global Reverse (`37.72047, -122.43765`, Hilbert `RGEO` tiles) | 2–3 / **1** | `~25–64 KB` |
| Focused Autocomplete (`"4865 Miss"`) | 2–4 / 1 | `~32–80 KB` |
| Timezone (`tz.txg`) or Spatial Join (`TXGL`) | **1–2** / 0–1 | `~64 KB` probe (+ 1–2 feature blocks if `> 64 KB`) |
| Parallel `enrich()` (Reverse + TZ + Spatial + 2 `TXGL` layers) | **3–4** / 1–2 | Coalesced across all archives in parallel `Promise.all` rounds |
| Private Overlay (`TXGO` <= 64 KB) / In-Memory `mountGeoJSON` | **1** / **0** | `<= 64 KB` once (or `0 B` in RAM) |
