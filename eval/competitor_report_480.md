# Geocoder Competitor Benchmark Report

- **Benchmark:** Seeded California + Hawaii regression & competitor benchmark (seed=20261128, 480 queries)
- **Queries evaluated:** 480 (`top_k=3`)
- **Providers:** texspace, google, mapbox, pelias, arcgis

## Overall Summary (Standard Queries — Excluding APN/TMK)

| Provider | Queries | Top-1 Pass (95% CI) | Top-3 Pass | MRR | Miss | False Fallback (>2.5km) | p50 ms | p95 ms | Est. Cost / 1M |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 450 | 98.7% (97.1–99.4%) | 99.3% | 0.990 | 0.0% | 0.0% | 5.1 | 27.3 | $0 (self-hosted) |
| **google** | 450 | 92.4% (89.6–94.5%) | 92.4% | 0.924 | 0.0% | 1.5% | 145.5 | 191.3 | $5,000 |
| **mapbox** | 450 | 94.2% (91.7–96.0%) | 95.3% | 0.948 | 0.0% | 1.0% | 205.6 | 361.3 | $750–$5,000 |
| **pelias** | 450 | 62.9% (58.3–67.2%) | 63.3% | 0.631 | 1.3% | 28.5% | 233.6 | 307.8 | $500–$1,000 |
| **arcgis** | 450 | 96.4% (94.3–97.8%) | 97.8% | 0.971 | 0.0% | 1.0% | 233.2 | 1001.7 | $40–$500 |

## Spatial Error Distribution — CDF & Quantiles (Top-1, Standard Queries)

| Provider | ≤10m | ≤25m | ≤50m | ≤100m | ≤250m | ≤1km | ≤2.5km | Median (P50) | P75 | P90 | P95 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 81.8% | 89.8% | 93.3% | 95.6% | 96.4% | 98.2% | 98.7% | 0.1m | 6.5m | 25.7m | 74.5m |
| **google** | 60.4% | 75.3% | 81.1% | 83.8% | 86.4% | 92.9% | 96.4% | 6.7m | 23.9m | 496.5m | 1.64km |
| **mapbox** | 61.6% | 75.3% | 83.6% | 87.1% | 88.7% | 92.9% | 96.2% | 5.8m | 24.7m | 404.8m | 1.90km |
| **pelias** | 43.6% | 52.0% | 58.0% | 59.1% | 60.2% | 64.7% | 71.3% | 21.6m | 3.00km | 474.5km | 3752.3km |
| **arcgis** | 60.0% | 76.4% | 83.8% | 87.3% | 90.0% | 94.7% | 98.0% | 7.4m | 22.3m | 240.1m | 1.13km |

## Per-Slice Top-1 Accuracy (Within Target Error)

| Slice | Count | texspace Top-1 | google Top-1 | mapbox Top-1 | pelias Top-1 | arcgis Top-1 |
|---|---:|---:|---:|---:|---:|---:|
| `clean_address` | 80 | 97.5% | 95.0% | 97.5% | 97.5% | 96.2% |
| `conflicting_city` | 35 | 100.0% | 94.3% | 97.1% | 22.9% | 97.1% |
| `cross_street` | 40 | 97.5% | 87.5% | 90.0% | 47.5% | 90.0% |
| `diacritics` | 30 | 96.7% | 90.0% | 93.3% | 96.7% | 93.3% |
| `interpolation` | 40 | 100.0% | 92.5% | 92.5% | 97.5% | 97.5% |
| `landmarks_disambig` | 30 | 93.3% | 93.3% | 63.3% | 63.3% | 93.3% |
| `light_typo` | 70 | 100.0% | 90.0% | 97.1% | 37.1% | 98.6% |
| `moderate_mutation` | 65 | 100.0% | 87.7% | 98.5% | 7.7% | 96.9% |
| `parcel_apn` | 30 | 100.0% | 0.0% | 0.0% | 0.0% | 0.0% |
| `parcel_exact` | 60 | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% |

## Per-Slice <250m Accuracy (Top-1)

| Slice | Count | texspace <250m | google <250m | mapbox <250m | pelias <250m | arcgis <250m |
|---|---:|---:|---:|---:|---:|---:|
| `clean_address` | 80 | 97.5% | 95.0% | 97.5% | 97.5% | 96.2% |
| `conflicting_city` | 35 | 100.0% | 94.3% | 97.1% | 22.9% | 97.1% |
| `cross_street` | 40 | 97.5% | 87.5% | 90.0% | 47.5% | 90.0% |
| `diacritics` | 30 | 90.0% | 56.7% | 53.3% | 90.0% | 56.7% |
| `interpolation` | 40 | 100.0% | 92.5% | 92.5% | 97.5% | 97.5% |
| `landmarks_disambig` | 30 | 66.7% | 36.7% | 20.0% | 30.0% | 33.3% |
| `light_typo` | 70 | 100.0% | 90.0% | 97.1% | 37.1% | 98.6% |
| `moderate_mutation` | 65 | 100.0% | 87.7% | 98.5% | 7.7% | 96.9% |
| `parcel_apn` | 30 | 100.0% | 0.0% | 0.0% | 0.0% | 0.0% |
| `parcel_exact` | 60 | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% |

## Structured Component Accuracy (CASS-Style) & Confidence Calibration

| Provider | House# Match | Locality Match | Postcode Match | ECE (↓ better) | Brier Score (↓ better) |
|---|---:|---:|---:|---:|---:|
| **texspace** | n/a | n/a | n/a | 0.044 | 0.020 |
| **google** | n/a | n/a | n/a | n/a | n/a |
| **mapbox** | n/a | n/a | n/a | n/a | n/a |
| **pelias** | n/a | n/a | n/a | 0.000 | 0.000 |
| **arcgis** | n/a | n/a | n/a | n/a | n/a |

## Head-to-Head vs `texspace` (Standard Queries, Top-1 Pass + Exact McNemar Test)

| Competitor | Both Pass | `texspace` Only Pass | Competitor Only Pass | Both Fail | McNemar p-value |
|---|---:|---:|---:|---:|---:|
| **google** | 412 | **32** | 4 | 2 | 1.94e-06 *** |
| **mapbox** | 420 | **24** | 4 | 2 | 1.80e-04 *** |
| **pelias** | 280 | **164** | 3 | 3 | 8.30e-45 *** |
| **arcgis** | 429 | **15** | 5 | 1 | 0.0414 * |
