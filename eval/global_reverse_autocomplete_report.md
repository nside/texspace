# Global Planet Reverse Geocoding & Autocomplete Benchmark (sqlite, txg_v2, google, arcgis, here, mapbox, pelias)

- **Reverse set:** 120 coordinates (100 across 9 countries from `eval/third_party_global_holdout.json` + 20 non-address civic POIs)
- **Autocomplete set:** 57 queries (27 global addresses + 30 non-address POIs/airports/neighborhoods) × 4 prefix lengths (`4, 6, 8, 12`) × 2 modes (`focused`, `unfocused`)
- **Note:** Google Places Autocomplete API is not enabled on the Geocoding key (`REQUEST_DENIED`), so Google is evaluated on Reverse Geocoding and Forward Geocoding.

## 1. Global Reverse Geocoding

| Engine | Coords | Top-1 ≤50m | Top-1 ≤150m | Top-1 ≤500m | Locality Match | Median Err | P90 Err | p50 / p95 ms |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **sqlite** | 120 | 98.3% | 100.0% | 100.0% | 94.2% | 3.3m | 22.6m | 27.8 / 49.3 |
| **txg_v2** | 120 | 98.3% | 100.0% | 100.0% | 95.8% | 2.6m | 19.1m | 13.8 / 24.2 |
| **google** | 120 | 90.8% | 100.0% | 100.0% | 90.8% | 10.0m | 43.9m | 156.9 / 256.5 |
| **arcgis** | 120 | 99.2% | 100.0% | 100.0% | 87.5% | 4.7m | 20.0m | 678.1 / 1849.1 |
| **here** | 120 | 95.8% | 100.0% | 100.0% | 82.5% | 4.6m | 32.3m | 118.6 / 125.7 |
| **mapbox** | 120 | 96.7% | 99.2% | 100.0% | 99.2% | 10.3m | 32.1m | 75.0 / 118.6 |
| **pelias** | 120 | 97.5% | 99.2% | 100.0% | 82.5% | 2.6m | 22.9m | 271.4 / 286.3 |

Reverse breakdown by point type (Top-1 ≤150m / Median Error):
- `address_holdout` (n=100): sqlite **100.0%** (med 3.3m) · txg_v2 **100.0%** (med 2.3m) · google **100.0%** (med 8.6m) · arcgis **100.0%** (med 4.5m) · here **100.0%** (med 4.4m) · mapbox **99.0%** (med 10.2m) · pelias **99.0%** (med 2.0m)
- `non_address_poi` (n=20): sqlite **100.0%** (med 2.9m) · txg_v2 **100.0%** (med 2.9m) · google **100.0%** (med 15.7m) · arcgis **100.0%** (med 7.8m) · here **100.0%** (med 6.8m) · mapbox **100.0%** (med 14.0m) · pelias **100.0%** (med 8.0m)

## 2. Global Autocomplete / Typeahead (Top-5 Recall)

### Focus-Biased (~1.5 km viewport focus)

| Engine | 4 chars (Addr/NA) | 6 chars (Addr/NA) | 8 chars (Addr/NA) | 12 chars (Addr/NA) | p50 ms |
|---|---:|---:|---:|---:|---:|
| **sqlite** | **73.7%** (44.4%/100.0%) | **82.5%** (63.0%/100.0%) | **91.2%** (85.2%/96.7%) | **94.7%** (88.9%/100.0%) | 69.2 |
| **txg_v2** | **78.9%** (55.6%/100.0%) | **86.0%** (70.4%/100.0%) | **96.5%** (92.6%/100.0%) | **98.2%** (96.3%/100.0%) | 65.3 |
| **arcgis** | **1.8%** (0.0%/3.3%) | **8.8%** (3.7%/13.3%) | **21.1%** (3.7%/36.7%) | **57.9%** (51.9%/63.3%) | 211.7 |
| **here** | **77.2%** (55.6%/96.7%) | **82.5%** (63.0%/100.0%) | **91.2%** (81.5%/100.0%) | **96.5%** (92.6%/100.0%) | 166.0 |
| **mapbox** | **50.9%** (40.7%/60.0%) | **64.9%** (70.4%/60.0%) | **73.7%** (81.5%/66.7%) | **68.4%** (81.5%/56.7%) | 152.2 |
| **pelias** | **54.4%** (22.2%/83.3%) | **82.5%** (70.4%/93.3%) | **91.2%** (88.9%/93.3%) | **93.0%** (92.6%/93.3%) | 289.8 |

### Unfocused (Global Cold Typeahead, No Focus Point)

| Engine | 4 chars (Addr/NA) | 6 chars (Addr/NA) | 8 chars (Addr/NA) | 12 chars (Addr/NA) | p50 ms |
|---|---:|---:|---:|---:|---:|
| **sqlite** | **7.0%** (3.7%/10.0%) | **22.8%** (7.4%/36.7%) | **38.6%** (14.8%/60.0%) | **52.6%** (40.7%/63.3%) | 47.9 |
| **txg_v2** | **12.3%** (0.0%/23.3%) | **31.6%** (7.4%/53.3%) | **42.1%** (18.5%/63.3%) | **70.2%** (51.9%/86.7%) | 20.1 |
| **arcgis** | **0.0%** (0.0%/0.0%) | **3.5%** (0.0%/6.7%) | **17.5%** (0.0%/33.3%) | **33.3%** (11.1%/53.3%) | 223.8 |
| **here** | **8.8%** (0.0%/16.7%) | **24.6%** (11.1%/36.7%) | **42.1%** (29.6%/53.3%) | **57.9%** (55.6%/60.0%) | 164.1 |
| **mapbox** | **17.5%** (3.7%/30.0%) | **26.3%** (11.1%/40.0%) | **29.8%** (18.5%/40.0%) | **40.4%** (33.3%/46.7%) | 133.8 |
| **pelias** | **10.5%** (3.7%/16.7%) | **21.1%** (7.4%/33.3%) | **28.1%** (18.5%/36.7%) | **52.6%** (40.7%/63.3%) | 279.8 |

