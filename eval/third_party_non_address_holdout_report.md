# Geocoder Competitor Benchmark Report

- **Benchmark:** Strictly independent third-party global non-address geocoding holdout suite (seed=20261203, 359 queries: civic POIs, commercial venues, airports/IATA, DOT street intersections, global postcodes, neighborhoods/admin, and realistic abstention)
- **Queries evaluated:** 359 (`top_k=3`)
- **Providers:** texspace, texspace_txg, google, mapbox, pelias, arcgis

## Overall Summary (Standard Queries — Excluding APN/TMK)

| Provider | Queries | Top-1 Pass (95% CI) | Top-3 Pass | MRR | Miss | False Fallback (>2.5km) | p50 ms | p95 ms | Est. Cost / 1M |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 319 | 74.3% (69.2–78.8%) | 77.7% | 0.758 | 0.0% | n/a | 14.9 | 160.9 | $0 (self-hosted) |
| **texspace_txg** | 319 | 76.2% (71.2–80.5%) | 80.6% | 0.782 | 0.0% | n/a | 52.9 | 286.1 | $0 (static CDN) |
| **google** | 319 | 85.3% (81.0–88.7%) | 85.6% | 0.854 | 4.4% | n/a | 156.6 | 247.4 | $5,000 |
| **mapbox** | 319 | 33.2% (28.3–38.6%) | 37.6% | 0.352 | 0.6% | n/a | 161.0 | 290.0 | $750–$5,000 |
| **pelias** | 319 | 60.2% (54.7–65.4%) | 63.6% | 0.618 | 5.3% | n/a | 283.4 | 384.4 | $500–$1,000 |
| **arcgis** | 319 | 77.4% (72.5–81.7%) | 81.8% | 0.795 | 0.0% | n/a | 386.3 | 1105.1 | $40–$500 |

## Spatial Error Distribution — CDF & Quantiles (Top-1, Standard Queries)

| Provider | ≤10m | ≤25m | ≤50m | ≤100m | ≤250m | ≤1km | ≤2.5km | Median (P50) | P75 | P90 | P95 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 17.6% | 26.6% | 34.2% | 41.7% | 50.5% | 67.7% | 75.2% | 238.7m | 1.94km | 24.4km | 822.0km |
| **texspace_txg** | 7.5% | 16.9% | 34.2% | 41.4% | 50.8% | 69.0% | 76.2% | 238.7m | 1.53km | 25.2km | 444.2km |
| **google** | 18.5% | 28.2% | 36.7% | 45.5% | 54.9% | 74.6% | 85.3% | 126.2m | 784.1m | 2.67km | 5.81km |
| **mapbox** | 5.0% | 6.9% | 9.1% | 11.3% | 17.2% | 32.6% | 38.9% | 7.12km | 312.6km | 7804.4km | 10591.2km |
| **pelias** | 8.2% | 11.6% | 18.2% | 22.6% | 29.8% | 49.8% | 61.1% | 824.9m | 10.1km | 6723.5km | 8962.8km |
| **arcgis** | 19.7% | 29.5% | 37.9% | 44.2% | 51.1% | 66.8% | 75.9% | 217.8m | 2.31km | 28.7km | 5635.1km |

## Per-Slice Top-1 Accuracy (Within Target Error)

| Slice | Count | texspace Top-1 | texspace_txg Top-1 | google Top-1 | mapbox Top-1 | pelias Top-1 | arcgis Top-1 |
|---|---:|---:|---:|---:|---:|---:|---:|
| `na_airport_iata` | 40 | 95.0% | 92.5% | 55.0% | 2.5% | 57.5% | 45.0% |
| `na_airport_name` | 40 | 85.0% | 85.0% | 97.5% | 12.5% | 90.0% | 82.5% |
| `na_civic_pois` | 69 | 68.1% | 66.7% | 85.5% | 26.1% | 36.2% | 81.2% |
| `na_commercial_venues` | 38 | 10.5% | 15.8% | 57.9% | 2.6% | 15.8% | 26.3% |
| `na_global_postcodes` | 50 | 86.0% | 84.0% | 100.0% | 66.0% | 78.0% | 98.0% |
| `na_intersections` | 50 | 86.0% | 96.0% | 96.0% | 38.0% | 68.0% | 100.0% |
| `na_neighborhood_admin` | 32 | 87.5% | 93.8% | 100.0% | 90.6% | 90.6% | 96.9% |

## Per-Slice <250m Accuracy (Top-1)

| Slice | Count | texspace <250m | texspace_txg <250m | google <250m | mapbox <250m | pelias <250m | arcgis <250m |
|---|---:|---:|---:|---:|---:|---:|---:|
| `na_airport_iata` | 40 | 62.5% | 60.0% | 12.5% | 0.0% | 25.0% | 22.5% |
| `na_airport_name` | 40 | 50.0% | 47.5% | 37.5% | 0.0% | 45.0% | 40.0% |
| `na_civic_pois` | 69 | 65.2% | 60.9% | 82.6% | 11.6% | 29.0% | 76.8% |
| `na_commercial_venues` | 38 | 5.3% | 5.3% | 44.7% | 0.0% | 13.2% | 26.3% |
| `na_global_postcodes` | 50 | 28.0% | 26.0% | 26.0% | 32.0% | 8.0% | 26.0% |
| `na_intersections` | 50 | 86.0% | 96.0% | 96.0% | 38.0% | 68.0% | 100.0% |
| `na_neighborhood_admin` | 32 | 37.5% | 43.8% | 62.5% | 37.5% | 12.5% | 37.5% |

## Structured Component Accuracy (CASS-Style) & Confidence Calibration

| Provider | House# Match | Locality Match | Postcode Match | ECE (↓ better) | Brier Score (↓ better) |
|---|---:|---:|---:|---:|---:|
| **texspace** | n/a | 86.9% | 98.0% | 0.081 | 0.115 |
| **texspace_txg** | n/a | 75.1% | 98.0% | 0.101 | 0.110 |
| **google** | n/a | 77.6% | 100.0% | 0.273 | 0.202 |
| **mapbox** | n/a | 59.5% | 98.0% | 0.199 | 0.254 |
| **pelias** | n/a | 53.6% | 86.0% | 0.308 | 0.301 |
| **arcgis** | n/a | 39.7% | 100.0% | 0.199 | 0.189 |

## Negative / Unmatchable Slice (Abstention & Anti-Hallucination)

| Provider | Queries | Pure Abstain (0 res) | Honest Abstain/Coarse | Hallucination FPR (↓) | `fictional` Halluc. | `non_location` Halluc. | `person_name` Halluc. | `plausible_fake_street` Halluc. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 40 | 0.0% | 90.0% | 10.0% | 20.0% | 0.0% | 20.0% | 0.0% |
| **texspace_txg** | 40 | 0.0% | 87.5% | 12.5% | 20.0% | 0.0% | 30.0% | 0.0% |
| **google** | 40 | 70.0% | 100.0% | 0.0% | 0.0% | 0.0% | 0.0% | 0.0% |
| **mapbox** | 40 | 0.0% | 77.5% | 22.5% | 70.0% | 10.0% | 0.0% | 10.0% |
| **pelias** | 40 | 25.0% | 52.5% | 47.5% | 80.0% | 20.0% | 90.0% | 0.0% |
| **arcgis** | 40 | 12.5% | 37.5% | 62.5% | 90.0% | 70.0% | 90.0% | 0.0% |

## Head-to-Head vs `texspace` (Standard Queries, Top-1 Pass + Exact McNemar Test)

| Competitor | Both Pass | `texspace` Only Pass | Competitor Only Pass | Both Fail | McNemar p-value |
|---|---:|---:|---:|---:|---:|
| **texspace_txg** | 223 | **14** | 20 | 62 | 0.3915 |
| **google** | 212 | **25** | 60 | 22 | 1.87e-04 *** |
| **mapbox** | 92 | **145** | 14 | 68 | 1.27e-28 *** |
| **pelias** | 164 | **73** | 28 | 54 | 8.64e-06 *** |
| **arcgis** | 206 | **31** | 41 | 41 | 0.2888 |
