# Geocoder Competitor Benchmark Report

- **Benchmark:** Strictly independent third-party global non-address geocoding holdout suite (seed=20261203, 359 queries: civic POIs, commercial venues, airports/IATA, DOT street intersections, global postcodes, neighborhoods/admin, and realistic abstention)
- **Queries evaluated:** 359 (`top_k=3`)
- **Providers:** texspace, texspace_txg, google, arcgis, here, mapbox, pelias

## Overall Summary (Standard Queries — Excluding APN/TMK)

| Provider | Queries | Top-1 Pass (95% CI) | Top-3 Pass | MRR | Miss | False Fallback (>2.5km) | p50 ms | p95 ms | Est. Cost / 1M |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 319 | 79.6% (74.9–83.7%) | 82.1% | 0.807 | 0.0% | n/a | 7.4 | 76.1 | $0 (self-hosted) |
| **texspace_txg** | 319 | 77.1% (72.2–81.4%) | 81.2% | 0.789 | 0.0% | n/a | 18.1 | 259.6 | $0 (static CDN) |
| **google** | 319 | 85.3% (81.0–88.7%) | 85.6% | 0.854 | 4.4% | n/a | 156.6 | 247.4 | $5,000 |
| **arcgis** | 319 | 77.4% (72.5–81.7%) | 81.8% | 0.795 | 0.0% | n/a | 386.3 | 1105.1 | $40–$500 |
| **here** | 319 | 66.8% (61.4–71.7%) | 70.8% | 0.685 | 3.4% | n/a | 159.6 | 214.5 | $830 |
| **mapbox** | 319 | 33.2% (28.3–38.6%) | 37.6% | 0.352 | 0.6% | n/a | 161.0 | 290.0 | $750–$5,000 |
| **pelias** | 319 | 60.2% (54.7–65.4%) | 63.6% | 0.618 | 5.3% | n/a | 283.4 | 384.4 | $500–$1,000 |

## Spatial Error Distribution — CDF & Quantiles (Top-1, Standard Queries)

| Provider | ≤10m | ≤25m | ≤50m | ≤100m | ≤250m | ≤1km | ≤2.5km | Median (P50) | P75 | P90 | P95 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 19.4% | 29.8% | 37.6% | 45.5% | 54.9% | 73.0% | 79.9% | 157.9m | 1.06km | 15.0km | 821.8km |
| **texspace_txg** | 7.5% | 17.2% | 34.5% | 41.7% | 51.1% | 70.5% | 78.1% | 234.0m | 1.35km | 16.2km | 427.5km |
| **google** | 18.5% | 28.2% | 36.7% | 45.5% | 54.9% | 74.6% | 85.3% | 126.2m | 784.1m | 2.67km | 5.81km |
| **arcgis** | 19.7% | 29.5% | 37.9% | 44.2% | 51.1% | 66.8% | 75.9% | 217.8m | 2.31km | 28.7km | 5635.1km |
| **here** | 13.5% | 20.4% | 28.5% | 33.9% | 43.3% | 60.8% | 71.5% | 400.8m | 3.35km | 5008.8km | 8791.8km |
| **mapbox** | 5.0% | 6.9% | 9.1% | 11.3% | 17.2% | 32.6% | 38.9% | 7.12km | 312.6km | 7804.4km | 10591.2km |
| **pelias** | 8.2% | 11.6% | 18.2% | 22.6% | 29.8% | 49.8% | 61.1% | 824.9m | 10.1km | 6723.5km | 8962.8km |

## Per-Slice Top-1 Accuracy (Within Target Error)

| Slice | Count | texspace Top-1 | texspace_txg Top-1 | google Top-1 | arcgis Top-1 | here Top-1 | mapbox Top-1 | pelias Top-1 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `na_airport_iata` | 40 | 95.0% | 92.5% | 55.0% | 45.0% | 17.5% | 2.5% | 57.5% |
| `na_airport_name` | 40 | 90.0% | 85.0% | 97.5% | 82.5% | 40.0% | 12.5% | 90.0% |
| `na_civic_pois` | 69 | 73.9% | 68.1% | 85.5% | 81.2% | 82.6% | 26.1% | 36.2% |
| `na_commercial_venues` | 38 | 10.5% | 15.8% | 57.9% | 26.3% | 47.4% | 2.6% | 15.8% |
| `na_global_postcodes` | 50 | 88.0% | 86.0% | 100.0% | 98.0% | 88.0% | 66.0% | 78.0% |
| `na_intersections` | 50 | 98.0% | 96.0% | 96.0% | 100.0% | 78.0% | 38.0% | 68.0% |
| `na_neighborhood_admin` | 32 | 100.0% | 96.9% | 100.0% | 96.9% | 100.0% | 90.6% | 90.6% |

## Per-Slice <250m Accuracy (Top-1)

| Slice | Count | texspace <250m | texspace_txg <250m | google <250m | arcgis <250m | here <250m | mapbox <250m | pelias <250m |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `na_airport_iata` | 40 | 62.5% | 60.0% | 12.5% | 22.5% | 0.0% | 0.0% | 25.0% |
| `na_airport_name` | 40 | 50.0% | 47.5% | 37.5% | 40.0% | 2.5% | 0.0% | 45.0% |
| `na_civic_pois` | 69 | 71.0% | 60.9% | 82.6% | 76.8% | 76.8% | 11.6% | 29.0% |
| `na_commercial_venues` | 38 | 5.3% | 5.3% | 44.7% | 26.3% | 42.1% | 0.0% | 13.2% |
| `na_global_postcodes` | 50 | 30.0% | 28.0% | 26.0% | 26.0% | 30.0% | 32.0% | 8.0% |
| `na_intersections` | 50 | 98.0% | 96.0% | 96.0% | 100.0% | 78.0% | 38.0% | 68.0% |
| `na_neighborhood_admin` | 32 | 46.9% | 43.8% | 62.5% | 37.5% | 43.8% | 37.5% | 12.5% |

## Structured Component Accuracy (CASS-Style) & Confidence Calibration

| Provider | House# Match | Locality Match | Postcode Match | ECE (↓ better) | Brier Score (↓ better) |
|---|---:|---:|---:|---:|---:|
| **texspace** | n/a | 86.1% | 100.0% | 0.078 | 0.086 |
| **texspace_txg** | n/a | 77.6% | 100.0% | 0.094 | 0.110 |
| **google** | n/a | 77.6% | 100.0% | 0.273 | 0.202 |
| **arcgis** | n/a | 39.7% | 100.0% | 0.199 | 0.189 |
| **here** | n/a | 62.9% | 96.0% | 0.214 | 0.196 |
| **mapbox** | n/a | 59.5% | 98.0% | 0.199 | 0.254 |
| **pelias** | n/a | 53.6% | 86.0% | 0.308 | 0.301 |

## Negative / Unmatchable Slice (Abstention & Anti-Hallucination)

| Provider | Queries | Pure Abstain (0 res) | Honest Abstain/Coarse | Hallucination FPR (↓) | `fictional` Halluc. | `non_location` Halluc. | `person_name` Halluc. | `plausible_fake_street` Halluc. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 40 | 0.0% | 90.0% | 10.0% | 20.0% | 0.0% | 20.0% | 0.0% |
| **texspace_txg** | 40 | 0.0% | 87.5% | 12.5% | 20.0% | 0.0% | 30.0% | 0.0% |
| **google** | 40 | 70.0% | 100.0% | 0.0% | 0.0% | 0.0% | 0.0% | 0.0% |
| **arcgis** | 40 | 12.5% | 37.5% | 62.5% | 90.0% | 70.0% | 90.0% | 0.0% |
| **here** | 40 | 25.0% | 72.5% | 27.5% | 40.0% | 0.0% | 70.0% | 0.0% |
| **mapbox** | 40 | 0.0% | 77.5% | 22.5% | 70.0% | 10.0% | 0.0% | 10.0% |
| **pelias** | 40 | 25.0% | 52.5% | 47.5% | 80.0% | 20.0% | 90.0% | 0.0% |

## Head-to-Head vs `texspace` (Standard Queries, Top-1 Pass + Exact McNemar Test)

| Competitor | Both Pass | `texspace` Only Pass | Competitor Only Pass | Both Fail | McNemar p-value |
|---|---:|---:|---:|---:|---:|
| **texspace_txg** | 237 | **17** | 9 | 56 | 0.1686 |
| **google** | 228 | **26** | 44 | 21 | 0.0414 * |
| **arcgis** | 219 | **35** | 28 | 37 | 0.4500 |
| **here** | 177 | **77** | 36 | 29 | 1.44e-04 *** |
| **mapbox** | 98 | **156** | 8 | 57 | 9.83e-37 *** |
| **pelias** | 171 | **83** | 21 | 44 | 6.68e-10 *** |
