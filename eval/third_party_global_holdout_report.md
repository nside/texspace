# Geocoder Competitor Benchmark Report

- **Benchmark:** Strictly independent third-party global civic geocoding holdout suite (seed=20261130, 440 queries across 9 countries & 5 continents, zero records from Overture/OSM/OpenAddresses/GeoNames)
- **Queries evaluated:** 440 (`top_k=3`)
- **Providers:** texspace_txg, google, arcgis, here, mapbox, pelias, photon

## Overall Summary (Standard Queries — Excluding APN/TMK)

| Provider | Queries | Top-1 Pass (95% CI) | Top-3 Pass | MRR | Miss | False Fallback (>2.5km) | p50 ms | p95 ms | Est. Cost / 1M |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace_txg** | 440 | 96.8% (94.7–98.1%) | 97.7% | 0.972 | 0.0% | n/a | 203.4 | 1740.6 | $0 (static CDN) |
| **google** | 440 | 93.9% (91.2–95.7%) | 94.1% | 0.940 | 0.0% | n/a | 174.6 | 262.9 | $5,000 |
| **arcgis** | 440 | 95.0% (92.5–96.7%) | 96.8% | 0.959 | 0.0% | n/a | 338.5 | 1028.0 | $40–$500 |
| **here** | 440 | 90.9% (87.9–93.3%) | 91.1% | 0.910 | 0.0% | n/a | 170.3 | 210.3 | $830 |
| **mapbox** | 440 | 87.0% (83.6–89.9%) | 89.5% | 0.883 | 0.0% | n/a | 196.1 | 371.7 | $750–$5,000 |
| **pelias** | 440 | 76.6% (72.4–80.3%) | 77.0% | 0.768 | 0.2% | n/a | 238.8 | 283.8 | $500–$1,000 |
| **photon** | 440 | 63.2% (58.6–67.6%) | 66.8% | 0.648 | 24.8% | n/a | 640.1 | 1016.5 | free / self-hosted |

## Spatial Error Distribution — CDF & Quantiles (Top-1, Standard Queries)

| Provider | ≤10m | ≤25m | ≤50m | ≤100m | ≤250m | ≤1km | ≤2.5km | Median (P50) | P75 | P90 | P95 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace_txg** | 45.5% | 62.3% | 81.1% | 90.9% | 96.6% | 99.3% | 99.5% | 14.0m | 39.4m | 96.5m | 168.3m |
| **google** | 30.7% | 57.0% | 76.8% | 86.6% | 93.2% | 98.0% | 99.3% | 20.4m | 44.1m | 164.2m | 398.4m |
| **arcgis** | 47.7% | 64.1% | 79.8% | 88.2% | 94.5% | 98.6% | 99.1% | 12.0m | 38.6m | 112.0m | 280.8m |
| **here** | 43.0% | 62.0% | 75.7% | 82.0% | 90.7% | 94.3% | 96.8% | 14.6m | 47.7m | 223.8m | 1.15km |
| **mapbox** | 37.5% | 57.0% | 69.8% | 78.0% | 85.2% | 91.8% | 93.9% | 19.5m | 71.3m | 561.3m | 6.07km |
| **pelias** | 35.0% | 50.9% | 65.2% | 72.3% | 76.6% | 80.7% | 90.7% | 23.4m | 141.6m | 2.30km | 20.1km |
| **photon** | 23.0% | 36.6% | 48.6% | 55.7% | 63.0% | 71.1% | 74.1% | 26.1m | 108.6m | 571.8m | 1.03km |

## Per-Slice Top-1 Accuracy (Within Target Error)

| Slice | Count | texspace_txg Top-1 | google Top-1 | arcgis Top-1 | here Top-1 | mapbox Top-1 | pelias Top-1 | photon Top-1 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `tp_au_civic` | 50 | 88.0% | 82.0% | 90.0% | 88.0% | 86.0% | 76.0% | 76.0% |
| `tp_br_saopaulo` | 50 | 92.0% | 92.0% | 92.0% | 86.0% | 88.0% | 44.0% | 28.0% |
| `tp_ca_vancouver` | 40 | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% | 95.0% |
| `tp_es_madrid` | 40 | 97.5% | 92.5% | 92.5% | 95.0% | 92.5% | 92.5% | 75.0% |
| `tp_fr_schools` | 50 | 96.0% | 100.0% | 100.0% | 98.0% | 96.0% | 96.0% | 92.0% |
| `tp_nl_kadaster` | 50 | 100.0% | 100.0% | 98.0% | 100.0% | 98.0% | 96.0% | 98.0% |
| `tp_tw_taipei_cjk` | 40 | 100.0% | 92.5% | 100.0% | 100.0% | 77.5% | 0.0% | 0.0% |
| `tp_uk_tfl_stations` | 40 | 100.0% | 95.0% | 87.5% | 45.0% | 35.0% | 75.0% | 7.5% |
| `tp_us_austin` | 40 | 100.0% | 87.5% | 95.0% | 97.5% | 95.0% | 90.0% | 65.0% |
| `tp_us_nyc` | 40 | 97.5% | 97.5% | 95.0% | 97.5% | 97.5% | 95.0% | 85.0% |

## Per-Slice <250m Accuracy (Top-1)

| Slice | Count | texspace_txg <250m | google <250m | arcgis <250m | here <250m | mapbox <250m | pelias <250m | photon <250m |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `tp_au_civic` | 50 | 86.0% | 80.0% | 88.0% | 86.0% | 84.0% | 76.0% | 76.0% |
| `tp_br_saopaulo` | 50 | 92.0% | 92.0% | 92.0% | 86.0% | 88.0% | 44.0% | 28.0% |
| `tp_ca_vancouver` | 40 | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% | 95.0% |
| `tp_es_madrid` | 40 | 97.5% | 92.5% | 92.5% | 95.0% | 92.5% | 92.5% | 75.0% |
| `tp_fr_schools` | 50 | 96.0% | 100.0% | 100.0% | 98.0% | 96.0% | 96.0% | 92.0% |
| `tp_nl_kadaster` | 50 | 100.0% | 100.0% | 98.0% | 100.0% | 98.0% | 96.0% | 98.0% |
| `tp_tw_taipei_cjk` | 40 | 100.0% | 87.5% | 100.0% | 100.0% | 77.5% | 0.0% | 0.0% |
| `tp_uk_tfl_stations` | 40 | 100.0% | 95.0% | 85.0% | 45.0% | 17.5% | 75.0% | 5.0% |
| `tp_us_austin` | 40 | 100.0% | 87.5% | 95.0% | 97.5% | 95.0% | 90.0% | 65.0% |
| `tp_us_nyc` | 40 | 97.5% | 97.5% | 95.0% | 97.5% | 97.5% | 95.0% | 85.0% |

## Structured Component Accuracy (CASS-Style) & Confidence Calibration

| Provider | House# Match | Locality Match | Postcode Match | ECE (↓ better) | Brier Score (↓ better) |
|---|---:|---:|---:|---:|---:|
| **texspace_txg** | 97.9% | 90.5% | 88.2% | 0.024 | 0.032 |
| **google** | 97.4% | 79.5% | 81.7% | 0.080 | 0.067 |
| **arcgis** | 96.2% | 74.1% | 82.8% | 0.040 | 0.047 |
| **here** | 92.9% | 79.8% | 84.5% | 0.050 | 0.065 |
| **mapbox** | 97.6% | 88.9% | 81.7% | 0.254 | 0.181 |
| **pelias** | 85.6% | 73.9% | 0.0% | 0.143 | 0.108 |
| **photon** | 69.7% | 60.5% | 67.9% | 0.000 | 0.000 |

## Head-to-Head vs `texspace_txg` (Standard Queries, Top-1 Pass + Exact McNemar Test)

| Competitor | Both Pass | `texspace_txg` Only Pass | Competitor Only Pass | Both Fail | McNemar p-value |
|---|---:|---:|---:|---:|---:|
| **google** | 411 | **15** | 2 | 12 | 0.0023 ** |
| **arcgis** | 415 | **11** | 3 | 11 | 0.0574 |
| **here** | 398 | **28** | 2 | 12 | 8.68e-07 *** |
| **mapbox** | 381 | **45** | 2 | 12 | 1.60e-11 *** |
| **pelias** | 335 | **91** | 2 | 12 | 8.83e-25 *** |
| **photon** | 276 | **150** | 2 | 12 | 4.07e-42 *** |
