# Reverse Geocoding & Autocomplete Benchmark (`texspace3` Native FFI)

Index: `data/index` | In-process native Rust FFI (`libtexspace_ffi` + `python/texspace`)

## 1. Reverse Geocoding (4-Tier: Parcel PIP -> Address -> POI/Street -> WOF)

| Metric | Value |
|---|---:|
| Coordinates tested | 200 |
| Top-1 <= 50m | **73.5%** |
| Top-1 <= 150m | **96.5%** |
| Label token agreement | **97.0%** |
| Parcel-zone PIP hit rate (28 SF/Honolulu pts) | **21.4%** |
| Median distance error | 23.9 m |
| p50 / p95 / p99 latency | **0.74 ms** / 1.32 ms / 1.85 ms |

Tier distribution: `{'address': 120, 'poi': 74, 'parcel': 6}`

## 2. Incremental Typeahead / Autocomplete (Viewport-Biased Top-5)

Queries tested: **160** | Mean Keystrokes Saved (on Top-5 hits): **78.1%** | Overall p50/p95: **2.41 ms / 8.20 ms**

| Prefix Length | Top-5 Recall | p50 Latency | p95 Latency |
|---:|---:|---:|---:|
| 4 chars | **5.6%** | 1.19 ms | 2.58 ms |
| 6 chars | **22.5%** | 1.43 ms | 7.00 ms |
| 8 chars | **70.0%** | 5.21 ms | 8.45 ms |
| 12 chars | **82.5%** | 4.32 ms | 10.05 ms |
