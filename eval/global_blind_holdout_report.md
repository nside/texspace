# Geocoder Competitor Benchmark Report

- **Benchmark:** Global 6-continent benchmark (gblind, seed=20261201, 470 queries across 30+ countries)
- **Queries evaluated:** 470 (`top_k=3`)
- **Providers:** texspace, texspace_txg, google, arcgis, here, mapbox

## Overall Summary (Standard Queries — Excluding APN/TMK)

| Provider | Queries | Top-1 Pass (95% CI) | Top-3 Pass | MRR | Miss | False Fallback (>2.5km) | p50 ms | p95 ms | Est. Cost / 1M |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 440 | 98.2% (96.5–99.1%) | 98.4% | 0.983 | 0.0% | 1.7% | 11.3 | 59.5 | $0 (self-hosted) |
| **texspace_txg** | 440 | 97.0% (95.0–98.3%) | 97.7% | 0.973 | 0.0% | 1.7% | 10.7 | 163.2 | $0 (static CDN) |
| **google** | 440 | 92.5% (89.7–94.6%) | 93.2% | 0.928 | 1.1% | 5.7% | 90.8 | 121.8 | $5,000 |
| **arcgis** | 440 | 91.6% (88.6–93.8%) | 94.3% | 0.928 | 3.0% | 4.0% | 212.9 | 998.9 | $40–$500 |
| **here** | 440 | 84.3% (80.6–87.4%) | 86.6% | 0.854 | 5.7% | 8.2% | 163.7 | 198.3 | $830 |
| **mapbox** | 440 | 85.9% (82.3–88.9%) | 88.2% | 0.870 | 1.8% | 4.8% | 173.7 | 307.3 | $750–$5,000 |

## Spatial Error Distribution — CDF & Quantiles (Top-1, Standard Queries)

| Provider | ≤10m | ≤25m | ≤50m | ≤100m | ≤250m | ≤1km | ≤2.5km | Median (P50) | P75 | P90 | P95 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 84.1% | 86.6% | 88.9% | 90.0% | 91.8% | 95.9% | 96.8% | 0.0m | 1.4m | 82.6m | 757.1m |
| **texspace_txg** | 83.4% | 86.1% | 88.9% | 89.1% | 90.9% | 95.2% | 96.8% | 0.0m | 1.5m | 149.2m | 995.0m |
| **google** | 63.9% | 77.5% | 82.3% | 84.8% | 88.2% | 90.7% | 93.6% | 4.7m | 18.4m | 345.7m | 2.97km |
| **arcgis** | 67.3% | 73.9% | 78.9% | 81.6% | 84.5% | 88.2% | 90.9% | 0.4m | 19.8m | 778.7m | 3.24km |
| **here** | 53.4% | 64.5% | 69.1% | 72.7% | 76.6% | 81.6% | 84.3% | 6.6m | 61.6m | 3.01km | 6.95km |
| **mapbox** | 63.6% | 70.5% | 74.3% | 76.1% | 78.4% | 82.7% | 86.4% | 1.5m | 42.2m | 5.39km | 858.4km |

## Per-Slice Top-1 Accuracy (Within Target Error)

| Slice | Count | texspace Top-1 | texspace_txg Top-1 | google Top-1 | arcgis Top-1 | here Top-1 | mapbox Top-1 |
|---|---:|---:|---:|---:|---:|---:|---:|
| `global_americas_rooftop` | 45 | 100.0% | 97.8% | 88.9% | 97.8% | 88.9% | 95.6% |
| `global_asia_oceania_rooftop` | 35 | 100.0% | 97.1% | 91.4% | 91.4% | 91.4% | 91.4% |
| `global_coordinate` | 10 | 100.0% | 100.0% | 50.0% | 70.0% | 0.0% | 0.0% |
| `global_eu_rooftop` | 85 | 96.5% | 98.8% | 90.6% | 92.9% | 88.2% | 91.8% |
| `global_landmark` | 42 | 97.6% | 95.2% | 100.0% | 92.9% | 88.1% | 59.5% |
| `global_messy_typo` | 65 | 93.8% | 92.3% | 84.6% | 90.8% | 81.5% | 93.8% |
| `global_multilingual` | 9 | 100.0% | 88.9% | 100.0% | 100.0% | 66.7% | 77.8% |
| `global_plus_code` | 14 | 100.0% | 100.0% | 100.0% | 0.0% | 0.0% | 0.0% |
| `global_postal_conflict` | 17 | 100.0% | 94.1% | 88.2% | 94.1% | 88.2% | 100.0% |
| `global_prominence` | 13 | 100.0% | 100.0% | 100.0% | 100.0% | 92.3% | 100.0% |
| `global_uk_postcode` | 35 | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% |
| `global_us_rooftop` | 70 | 100.0% | 98.6% | 100.0% | 100.0% | 94.3% | 95.7% |

## Per-Slice <250m Accuracy (Top-1)

| Slice | Count | texspace <250m | texspace_txg <250m | google <250m | arcgis <250m | here <250m | mapbox <250m |
|---|---:|---:|---:|---:|---:|---:|---:|
| `global_americas_rooftop` | 45 | 100.0% | 97.8% | 86.7% | 97.8% | 88.9% | 95.6% |
| `global_asia_oceania_rooftop` | 35 | 97.1% | 97.1% | 77.1% | 80.0% | 80.0% | 82.9% |
| `global_coordinate` | 10 | 100.0% | 100.0% | 50.0% | 70.0% | 0.0% | 0.0% |
| `global_eu_rooftop` | 85 | 96.5% | 98.8% | 90.6% | 92.9% | 88.2% | 91.8% |
| `global_landmark` | 42 | 61.9% | 61.9% | 81.0% | 57.1% | 50.0% | 26.2% |
| `global_messy_typo` | 65 | 93.8% | 92.3% | 83.1% | 90.8% | 81.5% | 93.8% |
| `global_multilingual` | 9 | 66.7% | 44.4% | 88.9% | 66.7% | 44.4% | 11.1% |
| `global_plus_code` | 14 | 100.0% | 100.0% | 100.0% | 0.0% | 0.0% | 0.0% |
| `global_postal_conflict` | 17 | 100.0% | 94.1% | 88.2% | 94.1% | 88.2% | 100.0% |
| `global_prominence` | 13 | 30.8% | 30.8% | 76.9% | 30.8% | 0.0% | 23.1% |
| `global_uk_postcode` | 35 | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% |
| `global_us_rooftop` | 70 | 100.0% | 98.6% | 100.0% | 100.0% | 94.3% | 95.7% |

## Structured Component Accuracy (CASS-Style) & Confidence Calibration

| Provider | House# Match | Locality Match | Postcode Match | ECE (↓ better) | Brier Score (↓ better) |
|---|---:|---:|---:|---:|---:|
| **texspace** | 99.1% | 82.9% | 100.0% | 0.043 | 0.016 |
| **texspace_txg** | 100.0% | 62.9% | 98.7% | 0.010 | 0.023 |
| **google** | 96.0% | 82.9% | 80.4% | 0.193 | 0.120 |
| **arcgis** | 98.7% | 92.9% | 81.8% | 0.040 | 0.048 |
| **here** | 93.3% | 90.0% | 78.7% | 0.059 | 0.080 |
| **mapbox** | 98.2% | 91.4% | 81.3% | 0.285 | 0.224 |

## Negative / Unmatchable Slice (Abstention & Anti-Hallucination)

| Provider | Queries | Pure Abstain (0 res) | Honest Abstain/Coarse | Hallucination FPR (↓) | `fake_street` Halluc. | `gibberish` Halluc. |
|---|---:|---:|---:|---:|---:|---:|
| **texspace** | 30 | 3.3% | 100.0% | 0.0% | 0.0% | 0.0% |
| **texspace_txg** | 30 | 3.3% | 100.0% | 0.0% | 0.0% | 0.0% |
| **google** | 30 | 23.3% | 100.0% | 0.0% | 0.0% | 0.0% |
| **arcgis** | 30 | 10.0% | 70.0% | 30.0% | 0.0% | 75.0% |
| **here** | 30 | 36.7% | 100.0% | 0.0% | 0.0% | 0.0% |
| **mapbox** | 30 | 3.3% | 93.3% | 6.7% | 5.6% | 8.3% |

## Head-to-Head vs `texspace` (Standard Queries, Top-1 Pass + Exact McNemar Test)

| Competitor | Both Pass | `texspace` Only Pass | Competitor Only Pass | Both Fail | McNemar p-value |
|---|---:|---:|---:|---:|---:|
| **texspace_txg** | 423 | **9** | 4 | 4 | 0.2668 |
| **google** | 403 | **29** | 4 | 4 | 1.09e-05 *** |
| **arcgis** | 399 | **33** | 4 | 4 | 1.08e-06 *** |
| **here** | 368 | **64** | 3 | 5 | 6.80e-16 *** |
| **mapbox** | 375 | **57** | 3 | 5 | 6.25e-14 *** |
