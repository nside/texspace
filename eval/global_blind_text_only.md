# Geocoder Competitor Benchmark Report

- **Benchmark:** Global 6-continent benchmark (gblind, seed=20261201, 470 queries across 30+ countries)
- **Queries evaluated:** 446 (`top_k=3`)
- **Providers:** texspace, google, mapbox, arcgis

## Overall Summary (Standard Queries — Excluding APN/TMK)

| Provider | Queries | Top-1 Pass (95% CI) | Top-3 Pass | MRR | Miss | False Fallback (>2.5km) | p50 ms | p95 ms | Est. Cost / 1M |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 416 | 96.6% (94.4–98.0%) | 97.1% | 0.969 | 0.0% | 2.3% | 13.1 | 53.4 | $0 (self-hosted) |
| **google** | 416 | 93.3% (90.4–95.3%) | 94.0% | 0.936 | 0.0% | 5.7% | 90.8 | 119.7 | $5,000 |
| **mapbox** | 416 | 90.9% (87.7–93.3%) | 93.3% | 0.920 | 0.0% | 4.8% | 173.7 | 307.8 | $750–$5,000 |
| **arcgis** | 416 | 95.2% (92.7–96.9%) | 97.4% | 0.963 | 0.0% | 4.0% | 215.3 | 999.2 | $40–$500 |

## Spatial Error Distribution — CDF & Quantiles (Top-1, Standard Queries)

| Provider | ≤10m | ≤25m | ≤50m | ≤100m | ≤250m | ≤1km | ≤2.5km | Median (P50) | P75 | P90 | P95 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 83.9% | 86.1% | 87.0% | 88.7% | 91.1% | 94.2% | 95.7% | 0.0m | 0.0m | 179.8m | 1.80km |
| **google** | 63.5% | 77.6% | 82.5% | 85.1% | 88.7% | 91.3% | 94.5% | 4.7m | 18.7m | 428.3m | 3.18km |
| **mapbox** | 67.3% | 74.5% | 78.6% | 80.5% | 82.9% | 87.5% | 91.3% | 1.3m | 25.9m | 1.51km | 6.76km |
| **arcgis** | 69.5% | 76.4% | 81.7% | 84.6% | 87.7% | 91.6% | 94.5% | 0.3m | 18.4m | 758.6m | 2.57km |

## Per-Slice Top-1 Accuracy (Within Target Error)

| Slice | Count | texspace Top-1 | google Top-1 | mapbox Top-1 | arcgis Top-1 |
|---|---:|---:|---:|---:|---:|
| `global_americas_rooftop` | 45 | 100.0% | 88.9% | 95.6% | 97.8% |
| `global_asia_oceania_rooftop` | 35 | 94.3% | 91.4% | 91.4% | 91.4% |
| `global_eu_rooftop` | 85 | 97.6% | 90.6% | 91.8% | 92.9% |
| `global_landmark` | 42 | 90.5% | 100.0% | 59.5% | 92.9% |
| `global_messy_typo` | 65 | 92.3% | 84.6% | 93.8% | 90.8% |
| `global_multilingual` | 9 | 100.0% | 100.0% | 77.8% | 100.0% |
| `global_postal_conflict` | 17 | 100.0% | 88.2% | 100.0% | 94.1% |
| `global_prominence` | 13 | 92.3% | 100.0% | 100.0% | 100.0% |
| `global_uk_postcode` | 35 | 100.0% | 100.0% | 100.0% | 100.0% |
| `global_us_rooftop` | 70 | 100.0% | 100.0% | 95.7% | 100.0% |

## Per-Slice <250m Accuracy (Top-1)

| Slice | Count | texspace <250m | google <250m | mapbox <250m | arcgis <250m |
|---|---:|---:|---:|---:|---:|
| `global_americas_rooftop` | 45 | 100.0% | 86.7% | 95.6% | 97.8% |
| `global_asia_oceania_rooftop` | 35 | 94.3% | 77.1% | 82.9% | 80.0% |
| `global_eu_rooftop` | 85 | 97.6% | 90.6% | 91.8% | 92.9% |
| `global_landmark` | 42 | 59.5% | 81.0% | 26.2% | 57.1% |
| `global_messy_typo` | 65 | 92.3% | 83.1% | 93.8% | 90.8% |
| `global_multilingual` | 9 | 66.7% | 88.9% | 11.1% | 66.7% |
| `global_postal_conflict` | 17 | 100.0% | 88.2% | 100.0% | 94.1% |
| `global_prominence` | 13 | 38.5% | 76.9% | 23.1% | 30.8% |
| `global_uk_postcode` | 35 | 100.0% | 100.0% | 100.0% | 100.0% |
| `global_us_rooftop` | 70 | 100.0% | 100.0% | 95.7% | 100.0% |

## Structured Component Accuracy (CASS-Style) & Confidence Calibration

| Provider | House# Match | Locality Match | Postcode Match | ECE (↓ better) | Brier Score (↓ better) |
|---|---:|---:|---:|---:|---:|
| **texspace** | 98.7% | 75.7% | 98.2% | 0.042 | 0.029 |
| **google** | 96.0% | 82.9% | 80.4% | 0.191 | 0.122 |
| **mapbox** | 98.2% | 91.4% | 81.3% | 0.321 | 0.226 |
| **arcgis** | 98.7% | 92.9% | 81.8% | 0.034 | 0.042 |

## Negative / Unmatchable Slice (Abstention & Anti-Hallucination)

| Provider | Queries | Pure Abstain (0 res) | Honest Abstain/Coarse | Hallucination FPR (↓) | Gibberish Halluc. | Fake Street Halluc. | Impossible House# Halluc. |
|---|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 30 | 3.3% | 100.0% | 0.0% | 0.0% | n/a | n/a |
| **google** | 30 | 23.3% | 100.0% | 0.0% | 0.0% | n/a | n/a |
| **mapbox** | 30 | 3.3% | 93.3% | 6.7% | 8.3% | n/a | n/a |
| **arcgis** | 30 | 10.0% | 70.0% | 30.0% | 75.0% | n/a | n/a |

## Head-to-Head vs `texspace` (Standard Queries, Top-1 Pass + Exact McNemar Test)

| Competitor | Both Pass | `texspace` Only Pass | Competitor Only Pass | Both Fail | McNemar p-value |
|---|---:|---:|---:|---:|---:|
| **google** | 378 | **24** | 10 | 4 | 0.0243 * |
| **mapbox** | 370 | **32** | 8 | 6 | 1.82e-04 *** |
| **arcgis** | 386 | **16** | 10 | 4 | 0.3269 |
