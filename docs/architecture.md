---
title: Architecture & Spatial-First Geocoding
description: How texspace achieves higher geocoding accuracy than parse-first geocoders while running purely from static Hilbert-clustered byte-range files in WebAssembly.
eyebrow: Internals · Architecture
section: internals
order: 1
---

# Architecture & Spatial-First Geocoding

This document explains **why** `texspace` achieves higher accuracy than parse-first geocoders while running purely from static byte-range files in WebAssembly. Looking for the interactive S2 Hilbert-curve & rooftop snapping visual walkthrough? See [texspace.dev/how-it-works](https://texspace.dev/how-it-works). For the byte-level archive layouts (`TXGR`, `TXGS`, `TXGZ`, `TXGL`, `TXGO`), see [`TXG_SPEC.md`](../TXG_SPEC.md).

---

## 1. Spatial-First Intersection vs. Parse-First Geocoders

Traditional open-source geocoders (`libpostal` / Pelias / Nominatim) follow a **parse-first** pipeline:
1. Run an NLP tagger to guess `{housenumber, street, city, state, postcode}`.
2. Issue structured queries against Elasticsearch or PostgreSQL using those guessed labels.

When a user enters a swapped field, an ambiguous city/street collision (`"Washington St, Lincoln"`), a wrong city alongside a valid ZIP (`"4865 Mission St Apt 4B 94112 Sacramento"`), or messy scraped web text, an early tagging mistake cascades into a complete miss or false city fallback.

`texspace` implements **TEXSPACE** (*Robust Location Search from Text Queries*, Sengar et al., ACMGIS '07): **intersect spatial footprints first, classify fields second**:

```text
raw query
  ├─ 0-RTT fast path: direct coords, DMS/DDM, S2, H3, Slippy z/x/y, Quadkey, Geohash, Plus Code, WKT, geo:, map URLs
  ├─ normalize text + extract sub-premise/unit/PO Box + mask parentheticals + non-Latin romanization
  ├─ Stage 1 (router.txg, 376 KiB root cached in 1 RTT):
  │    boot-resident postal prefixes + top admins + popularity-tiered HOT_PLACES + lazy global ADMIN_TRIGRAM typo rescue
  ├─ Stage 2-3 (selected shard(s) in parallel):
  │    1-RTT boot (ShardRoot + contiguous ADMIN_NAMES) + ATTR leaf blocks + lazy 24 KiB MACRO_POLY (and any mounted TXGO private overlays)
  ├─ Stage 4 (in-RAM S2 CellUnion DFS):
  │    galloping S2 CellUnion intersection across non-overlapping query token spans -> top compact spatial focuses
  ├─ Stage 5-6 (Hilbert-clustered ENTS + ADDR + POI_TOK / ST_TOK + local ADMIN):
  │    focus-scoped Hilbert & token expansion + 4-tier address precision: parcel -> rooftop -> building-snapped -> parity-aware interpolation
  └─ Stage 7 (GBDT Ranker + Platt Calibration):
       score coverage, compactness, directional/postcode/admin concordance, focus proximity -> calibrated confidence
```

Because `"4865 Mission St"`, `"94112"`, and `"San Francisco"` share an S2 spatial intersection while `"Sacramento"` does not overlap `"94112"`, the engine cleanly pins the exact parcel `6272-015B` and reports `conflicting_tokens: ["sacramento"]` — without relying on fragile regex grammar rules.

---

## 2. Hilbert-Clustered Static Archives (`TXG` v4)

All 102.8M entities and 529.8M rooftops across 128 geographic shards are sorted by **S2 Level-30 Hilbert Cell ID** (`s2_cell_l30(lat, lon)`), with route codes, transit synonyms, directional/ordinal aliases, and collinear corridors indexed once at **pack time** rather than expanded heuristically at query time:

- **Single-hop fence directories:** Every `router.txg` (`TXGR\x04`) and `<shard>.txg` (`TXGS\x04`) embeds a compressed Root Block (`bytes 0..root_end`) mapping alphabetically sorted fence keys and Hilbert cell ranges directly to fixed byte offsets. Once the root is cached, every lookup resolves straight to a `16–32 KB` leaf block with **zero intermediate B-tree RTTs**.
- **Precomputed 5-slot full-resolution admin hierarchy (`ENT_FLAG_SAME_PARENTS`):** At pack time, full-resolution point-in-polygon admin containment (`[country, region, county, locality, sublocality]`) is precomputed onto every entity and cross-border rooftop (`ADDR_FLAG_CUSTOM_LOCALITY`), promoting canonical megacities over LGA/borough wrappers. Along the Hilbert curve, ~98% of consecutive entities inherit their predecessor's parent vector in 0 bytes — guaranteeing that cross-border arterials like Mission St (San Francisco / Daly City) never suffer polygon-simplification drift.
- **Partitioned `MACRO_POLY`, 1-RTT Hilbert `RGEO`, category-tagged `POIS`, & `POI_TOK`/`ST_TOK`:** Macro polygons are split into lazy `24 KiB` bbox-fenced blocks instead of multi-megabyte blobs; dedicated `RGEO` tiles serve global reverse lookups in 1 warm RTT (`2.6 m` median); `POIS` blocks carry pack-time `u16` category bitmasks for serverless nearby search; and inverted `POI_TOK`/`ST_TOK` blocks accelerate focus-scoped POI and partial-street rescue.
- **High-ratio columnar SoA encoding:** Quantizing WGS84 coordinates to `i32` (`round(deg * 1e7)`, ~1.1 cm resolution) and ZigZag-varint delta encoding along Hilbert order packs the full 529.8M-rooftop planet (with `HOT_PLACES`, `ADMIN_TRIGRAM`, `RGEO`, `POIS`, `POI_TOK`, and `ST_TOK`) into **`18 GB`** Deflate.

---

## 3. Pure-Rust Fuzzy Typo Tolerance (Zero Trigram Server)

Standard trigram indexes explode wire transfer over HTTP Range. Instead, `texspace-txg` exploits the **sorted alphabetical layout** of `ATTR` and `ADMIN` leaf blocks (`crates/txg/src/query/fuzzy.rs`):

1. **Zero overhead on clean queries:** An `exact_covered_mask` tracks which query tokens already matched verbatim; fuzzy probes never fire on already-covered spans.
2. **In-block & adjacent-fence bounded Damerau-Levenshtein:** When a non-numeric, non-postal token (`>= 5` chars) misses exact lookup, the engine scans already-loaded blocks + up to 2 adjacent alphabetical neighbor fences in RAM (`max_dist = 1` for 5–7 chars, `max_dist = 2` for 8+ chars), preserving exact street suffixes (`"mision st"` → `"mission st"`) and breaking distance ties by shard count / entity count (`"california"` beats obscure `"californian"`).
3. **Early-character transposition probes:** Swaps characters `(0, 1)` and `(1, 2)` to catch leading-letter typos crossing alphabetical boundaries (`"lnodon"` → `"london"`, `"dwoning st"` → `"downing st"`).
4. **Standalone major-place admin rescue:** If a bare place query verbatim-matches only an obscure low-prominence village (`pop_q8 < 175`, e.g. `"San Fransisco"` in Ecuador), `router.txg` probes adjacent `ADMIN` prominence blocks (50× denser than `ATTR`) and elevates the matching high-prominence city (`"San Francisco"`, `us_ca`) into the ranker.

---

## 4. Non-Latin Scripts & Multilingual Normalization

- **Automatic deterministic romanization (`crates/text/src/romanize.rs`):** Chinese Hanzi (Pinyin), Japanese Kana (Hepburn), Korean Hangul, Cyrillic, Greek, Hebrew, Arabic, and Thai are romanized at index build time and focus-scoped query time.
- **CJK & European street handling:** Native CJK address tokenization (`114臺北市內湖區瑞光路192號10樓`), Germanic street decompounding (`Friedrichstraße` ↔ `Friedrich Strasse`), Romance article normalization (`Rue de la Paix`), UK/Canadian/Dutch fine-unit postal codes (`SW1A 2AA`, `H3B 2Y5`, `1012 JS`), and US highway / frontage-road aliases (`E US 290 Hwy` ↔ `East United States Highway 290`).

---

## 5. Direct Zero-Network Spatial Formats

Both `search()` and `autocomplete()` (as well as `parseDirect()`) resolve all of the following in **0 Range requests**:

| Format | Examples |
|---|---|
| Decimal coordinates | `37.7749, -122.4194` |
| DMS / DDM | `37°46'29.6"N 122°25'09.8"W` |
| S2 Cell Token / ID | `s2:8085808c` |
| H3 Hex Index | `h3:8928308280fffff` |
| Slippy Map Tile | `14/2621/6331` |
| Bing Quadkey | `qk:023010203330` |
| Geohash | `gh:9q8yyk8y` |
| Open Location Code (Plus Code) | `849VQHFQ+5W` |
| WKT Point / Polygon | `POINT(-122.4194 37.7749)` |
| `geo:` URI | `geo:37.7749,-122.4194` |
| Map URLs | OpenStreetMap & Google Maps coordinate URLs |

---

## 6. Verified Accuracy & Performance

Evaluated on the strictly independent **440-query, 9-country, 5-continent Third-Party Global Civic Holdout** ([`eval/third_party_global_holdout_report.md`](../eval/third_party_global_holdout_report.md), zero records sampled from Overture/OSM/OpenAddresses) — see [`eval/COMPETITOR_SCORECARD.md`](../eval/COMPETITOR_SCORECARD.md) for all 8 benchmark suites (global blind, reverse, autocomplete, non-address, local focus, nearby, and MESSY STREETS):

| Engine | Mode | Top-1 Pass | Top-3 Pass | Median Error | Misses | Latency (p50) | Cost / 1M |
|---|---|---:|---:|---:|---:|---:|---:|
| **`texspace` (`.txg` v4, 18 GB)** | **0 servers / HTTP 206 or mmap** | **96.8%** | **97.7%** | **14.0 m** | **0.0%** | **22.1 ms** *(Deflate mmap; LZ4 sub-10 ms; 0-server HTTP 206 CDN)* | **$0** |
| ArcGIS | Paid API | 95.0% | 96.8% | 12.0 m | 0.0% | 338.5 ms | $40–$500 |
| Google Maps | Paid API | 93.9% | 94.1% | 20.4 m | 0.0% | 174.6 ms | $5,000 |
| HERE v7 | Paid API | 90.9% | 91.1% | 14.6 m | 0.0% | 170.3 ms | $830 |
| Mapbox v6 | Paid API | 87.0% | 89.5% | 19.5 m | 0.0% | 196.1 ms | $750–$5,000 |
| Pelias / Geocode Earth | Paid / Self-hosted | 76.6% | 77.0% | 23.4 m | 0.2% | 238.8 ms | $500–$1,000 |
| Photon | Self-hosted | 63.2% | 66.8% | 26.1 m | 24.8% | 640.1 ms | Free |
