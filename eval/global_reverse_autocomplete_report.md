# Global Planet Reverse Geocoding & Autocomplete Benchmark (sqlite, txg_v2, google, arcgis, mapbox, pelias, photon)

- **Reverse set:** 120 coordinates (100 across 9 countries from `eval/third_party_global_holdout.json` + 20 non-address civic POIs)
- **Autocomplete set:** 57 queries (27 global addresses + 30 non-address POIs/airports/neighborhoods) × 4 prefix lengths (`4, 6, 8, 12`) × 2 modes (`focused`, `unfocused`)
- **Note:** Google Places Autocomplete API is not enabled on the Geocoding key (`REQUEST_DENIED`), so Google is evaluated on Reverse Geocoding and Forward Geocoding.

## 1. Global Reverse Geocoding

| Engine | Coords | Top-1 ≤50m | Top-1 ≤150m | Top-1 ≤500m | Locality Match | Median Err | P90 Err | p50 / p95 ms |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **sqlite** | 120 | 95.0% | 99.2% | 100.0% | 95.0% | 8.8m | 39.5m | 4.3 / 8.1 |
| **txg_v2** | 120 | 90.8% | 99.2% | 100.0% | 91.7% | 9.3m | 46.2m | 19.9 / 55.0 |
| **google** | 120 | 90.8% | 100.0% | 100.0% | 90.8% | 10.0m | 43.9m | 156.9 / 256.5 |
| **arcgis** | 120 | 99.2% | 100.0% | 100.0% | 87.5% | 4.7m | 20.0m | 678.1 / 1849.1 |
| **mapbox** | 120 | 96.7% | 99.2% | 100.0% | 99.2% | 10.3m | 32.1m | 75.0 / 118.6 |
| **pelias** | 120 | 97.5% | 99.2% | 100.0% | 82.5% | 2.6m | 22.9m | 271.4 / 286.3 |
| **photon** | 120 | 91.7% | 100.0% | 100.0% | 98.3% | 6.1m | 42.4m | 734.2 / 786.5 |

Reverse breakdown by point type (Top-1 ≤150m / Median Error):
- `address_holdout` (n=100): sqlite **99.0%** (med 9.2m) · txg_v2 **99.0%** (med 10.3m) · google **100.0%** (med 8.6m) · arcgis **100.0%** (med 4.5m) · mapbox **99.0%** (med 10.2m) · pelias **99.0%** (med 2.0m) · photon **100.0%** (med 5.0m)
- `non_address_poi` (n=20): sqlite **100.0%** (med 3.4m) · txg_v2 **100.0%** (med 0.0m) · google **100.0%** (med 15.7m) · arcgis **100.0%** (med 7.8m) · mapbox **100.0%** (med 14.0m) · pelias **100.0%** (med 8.0m) · photon **100.0%** (med 18.3m)

## 2. Global Autocomplete / Typeahead (Top-5 Recall)

### Focus-Biased (~1.5 km viewport focus)

| Engine | 4 chars (Addr/NA) | 6 chars (Addr/NA) | 8 chars (Addr/NA) | 12 chars (Addr/NA) | p50 ms |
|---|---:|---:|---:|---:|---:|
| **sqlite** | **68.4%** (33.3%/100.0%) | **68.4%** (40.7%/93.3%) | **82.5%** (66.7%/96.7%) | **80.7%** (66.7%/93.3%) | 10.4 |
| **txg_v2** | **56.1%** (29.6%/80.0%) | **66.7%** (44.4%/86.7%) | **80.7%** (66.7%/93.3%) | **77.2%** (81.5%/73.3%) | 11.0 |
| **arcgis** | **1.8%** (0.0%/3.3%) | **8.8%** (3.7%/13.3%) | **21.1%** (3.7%/36.7%) | **57.9%** (51.9%/63.3%) | 211.7 |
| **mapbox** | **50.9%** (40.7%/60.0%) | **64.9%** (70.4%/60.0%) | **73.7%** (81.5%/66.7%) | **68.4%** (81.5%/56.7%) | 152.2 |
| **pelias** | **54.4%** (22.2%/83.3%) | **82.5%** (70.4%/93.3%) | **91.2%** (88.9%/93.3%) | **93.0%** (92.6%/93.3%) | 289.8 |

### Unfocused (Global Cold Typeahead, No Focus Point)

| Engine | 4 chars (Addr/NA) | 6 chars (Addr/NA) | 8 chars (Addr/NA) | 12 chars (Addr/NA) | p50 ms |
|---|---:|---:|---:|---:|---:|
| **sqlite** | **3.5%** (0.0%/6.7%) | **17.5%** (3.7%/30.0%) | **21.1%** (7.4%/33.3%) | **40.4%** (18.5%/60.0%) | 6.4 |
| **txg_v2** | **14.0%** (3.7%/23.3%) | **21.1%** (11.1%/30.0%) | **31.6%** (11.1%/50.0%) | **38.6%** (14.8%/60.0%) | 10.3 |
| **arcgis** | **0.0%** (0.0%/0.0%) | **3.5%** (0.0%/6.7%) | **17.5%** (0.0%/33.3%) | **33.3%** (11.1%/53.3%) | 223.8 |
| **mapbox** | **17.5%** (3.7%/30.0%) | **26.3%** (11.1%/40.0%) | **29.8%** (18.5%/40.0%) | **40.4%** (33.3%/46.7%) | 133.8 |
| **pelias** | **10.5%** (3.7%/16.7%) | **21.1%** (7.4%/33.3%) | **28.1%** (18.5%/36.7%) | **52.6%** (40.7%/63.3%) | 279.8 |

