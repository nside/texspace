# Geocoder Competitor Benchmark Report

- **Benchmark:** Strictly independent third-party global civic geocoding holdout suite (seed=20261130, 440 queries across 9 countries & 5 continents, zero records from Overture/OSM/OpenAddresses/GeoNames)
- **Queries evaluated:** 440 (`top_k=3`)
- **Providers:** texspace, texspace_txg, google, arcgis, here, mapbox, pelias, photon

## Overall Summary (Standard Queries — Excluding APN/TMK)

| Provider | Queries | Top-1 Pass (95% CI) | Top-3 Pass | MRR | Miss | False Fallback (>2.5km) | p50 ms | p95 ms | Est. Cost / 1M |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 440 | 95.7% (93.4–97.2%) | 96.6% | 0.961 | 0.0% | n/a | 18.4 | 86.2 | $0 (self-hosted) |
| **texspace_txg** | 440 | 94.5% (92.0–96.3%) | 95.9% | 0.952 | 0.0% | n/a | 8.1 | 29.6 | $0 (static CDN) |
| **google** | 440 | 93.6% (91.0–95.6%) | 93.9% | 0.938 | 0.0% | n/a | 170.7 | 266.3 | $5,000 |
| **arcgis** | 440 | 95.0% (92.5–96.7%) | 96.8% | 0.959 | 0.0% | n/a | 269.2 | 1000.8 | $40–$500 |
| **here** | 440 | 90.9% (87.9–93.3%) | 91.1% | 0.910 | 0.0% | n/a | 173.3 | 203.9 | $830 |
| **mapbox** | 440 | 87.5% (84.1–90.3%) | 90.0% | 0.887 | 0.0% | n/a | 206.0 | 359.4 | $750–$5,000 |
| **pelias** | 440 | 76.6% (72.4–80.3%) | 77.0% | 0.768 | 0.2% | n/a | 258.2 | 318.6 | $500–$1,000 |
| **photon** | 440 | 63.2% (58.6–67.6%) | 66.6% | 0.647 | 24.8% | n/a | 813.5 | 1081.0 | free / self-hosted |

## Spatial Error Distribution — CDF & Quantiles (Top-1, Standard Queries)

| Provider | ≤10m | ≤25m | ≤50m | ≤100m | ≤250m | ≤1km | ≤2.5km | Median (P50) | P75 | P90 | P95 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 45.5% | 63.4% | 80.2% | 89.3% | 95.5% | 98.9% | 99.1% | 13.4m | 39.9m | 105.4m | 195.9m |
| **texspace_txg** | 43.6% | 61.1% | 78.9% | 89.1% | 94.3% | 98.4% | 99.1% | 15.6m | 43.2m | 105.4m | 287.7m |
| **google** | 30.0% | 56.6% | 76.1% | 86.4% | 93.0% | 97.7% | 99.3% | 20.9m | 45.6m | 166.1m | 424.2m |
| **arcgis** | 47.7% | 64.1% | 79.8% | 88.2% | 94.5% | 98.6% | 99.1% | 12.0m | 38.6m | 112.0m | 280.8m |
| **here** | 43.0% | 62.0% | 75.7% | 82.0% | 90.7% | 94.3% | 96.8% | 14.6m | 47.7m | 223.8m | 1.15km |
| **mapbox** | 37.5% | 56.8% | 69.8% | 78.2% | 85.7% | 91.8% | 93.9% | 19.6m | 71.0m | 561.3m | 5.30km |
| **pelias** | 35.0% | 50.9% | 65.2% | 72.3% | 76.6% | 80.7% | 90.7% | 23.4m | 141.6m | 2.30km | 20.1km |
| **photon** | 22.5% | 36.1% | 48.4% | 55.7% | 63.0% | 71.1% | 74.1% | 27.1m | 108.6m | 577.8m | 1.04km |

## Per-Slice Top-1 Accuracy (Within Target Error)

| Slice | Count | texspace Top-1 | texspace_txg Top-1 | google Top-1 | arcgis Top-1 | here Top-1 | mapbox Top-1 | pelias Top-1 | photon Top-1 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `tp_au_civic` | 50 | 88.0% | 88.0% | 82.0% | 90.0% | 88.0% | 86.0% | 76.0% | 76.0% |
| `tp_br_saopaulo` | 50 | 90.0% | 90.0% | 92.0% | 92.0% | 86.0% | 90.0% | 44.0% | 32.0% |
| `tp_ca_vancouver` | 40 | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% | 92.5% |
| `tp_es_madrid` | 40 | 95.0% | 95.0% | 92.5% | 92.5% | 95.0% | 92.5% | 92.5% | 75.0% |
| `tp_fr_schools` | 50 | 92.0% | 90.0% | 100.0% | 100.0% | 98.0% | 96.0% | 96.0% | 90.0% |
| `tp_nl_kadaster` | 50 | 100.0% | 100.0% | 100.0% | 98.0% | 100.0% | 100.0% | 96.0% | 98.0% |
| `tp_tw_taipei_cjk` | 40 | 100.0% | 100.0% | 92.5% | 100.0% | 100.0% | 77.5% | 0.0% | 0.0% |
| `tp_uk_tfl_stations` | 40 | 100.0% | 97.5% | 92.5% | 87.5% | 45.0% | 35.0% | 75.0% | 7.5% |
| `tp_us_austin` | 40 | 97.5% | 90.0% | 87.5% | 95.0% | 97.5% | 97.5% | 90.0% | 65.0% |
| `tp_us_nyc` | 40 | 97.5% | 97.5% | 97.5% | 95.0% | 97.5% | 95.0% | 95.0% | 85.0% |

## Per-Slice <250m Accuracy (Top-1)

| Slice | Count | texspace <250m | texspace_txg <250m | google <250m | arcgis <250m | here <250m | mapbox <250m | pelias <250m | photon <250m |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `tp_au_civic` | 50 | 86.0% | 86.0% | 80.0% | 88.0% | 86.0% | 84.0% | 76.0% | 76.0% |
| `tp_br_saopaulo` | 50 | 90.0% | 90.0% | 92.0% | 92.0% | 86.0% | 90.0% | 44.0% | 32.0% |
| `tp_ca_vancouver` | 40 | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% | 92.5% |
| `tp_es_madrid` | 40 | 95.0% | 95.0% | 92.5% | 92.5% | 95.0% | 92.5% | 92.5% | 75.0% |
| `tp_fr_schools` | 50 | 92.0% | 90.0% | 100.0% | 100.0% | 98.0% | 96.0% | 96.0% | 90.0% |
| `tp_nl_kadaster` | 50 | 100.0% | 100.0% | 100.0% | 98.0% | 100.0% | 100.0% | 96.0% | 98.0% |
| `tp_tw_taipei_cjk` | 40 | 100.0% | 100.0% | 87.5% | 100.0% | 100.0% | 77.5% | 0.0% | 0.0% |
| `tp_uk_tfl_stations` | 40 | 100.0% | 97.5% | 92.5% | 85.0% | 45.0% | 17.5% | 75.0% | 5.0% |
| `tp_us_austin` | 40 | 97.5% | 90.0% | 87.5% | 95.0% | 97.5% | 97.5% | 90.0% | 65.0% |
| `tp_us_nyc` | 40 | 97.5% | 97.5% | 97.5% | 95.0% | 97.5% | 95.0% | 95.0% | 85.0% |

## Structured Component Accuracy (CASS-Style) & Confidence Calibration

| Provider | House# Match | Locality Match | Postcode Match | ECE (↓ better) | Brier Score (↓ better) |
|---|---:|---:|---:|---:|---:|
| **texspace** | 94.7% | 95.0% | 88.7% | 0.018 | 0.037 |
| **texspace_txg** | 96.5% | 89.3% | 85.6% | 0.038 | 0.050 |
| **google** | 97.4% | 79.3% | 82.0% | 0.078 | 0.067 |
| **arcgis** | 96.2% | 74.1% | 82.8% | 0.040 | 0.047 |
| **here** | 92.9% | 79.8% | 84.5% | 0.050 | 0.065 |
| **mapbox** | 96.8% | 88.9% | 82.0% | 0.262 | 0.184 |
| **pelias** | 85.6% | 73.9% | 0.0% | 0.143 | 0.108 |
| **photon** | 69.4% | 60.5% | 67.9% | 0.000 | 0.000 |

## Head-to-Head vs `texspace` (Standard Queries, Top-1 Pass + Exact McNemar Test)

| Competitor | Both Pass | `texspace` Only Pass | Competitor Only Pass | Both Fail | McNemar p-value |
|---|---:|---:|---:|---:|---:|
| **texspace_txg** | 413 | **8** | 3 | 16 | 0.2266 |
| **google** | 406 | **15** | 6 | 13 | 0.0784 |
| **arcgis** | 410 | **11** | 8 | 11 | 0.6476 |
| **here** | 393 | **28** | 7 | 12 | 5.08e-04 *** |
| **mapbox** | 381 | **40** | 4 | 15 | 1.71e-08 *** |
| **pelias** | 332 | **89** | 5 | 14 | 5.86e-21 *** |
| **photon** | 272 | **149** | 6 | 13 | 7.96e-37 *** |
