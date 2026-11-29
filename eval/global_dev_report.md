# Geocoder Competitor Benchmark Report

- **Benchmark:** Global 6-continent benchmark (gdev, seed=20261130, 479 queries across 30+ countries)
- **Queries evaluated:** 479 (`top_k=3`)
- **Providers:** texspace

## Overall Summary (Standard Queries — Excluding APN/TMK)

| Provider | Queries | Top-1 Pass (95% CI) | Top-3 Pass | MRR | Miss | False Fallback (>2.5km) | p50 ms | p95 ms | Est. Cost / 1M |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 449 | 98.4% (96.8–99.2%) | 98.7% | 0.986 | 0.0% | 0.6% | 15.8 | 78.4 | $0 (self-hosted) |

## Spatial Error Distribution — CDF & Quantiles (Top-1, Standard Queries)

| Provider | ≤10m | ≤25m | ≤50m | ≤100m | ≤250m | ≤1km | ≤2.5km | Median (P50) | P75 | P90 | P95 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 86.0% | 89.1% | 90.9% | 92.0% | 93.3% | 95.8% | 98.2% | 0.0m | 0.0m | 30.8m | 604.2m |

## Per-Slice Top-1 Accuracy (Within Target Error)

| Slice | Count | texspace Top-1 |
|---|---:|---:|
| `global_americas_rooftop` | 45 | 100.0% |
| `global_asia_oceania_rooftop` | 35 | 100.0% |
| `global_coordinate` | 10 | 100.0% |
| `global_eu_rooftop` | 85 | 97.6% |
| `global_landmark` | 39 | 100.0% |
| `global_messy_typo` | 65 | 95.4% |
| `global_multilingual` | 12 | 91.7% |
| `global_plus_code` | 14 | 100.0% |
| `global_postal_conflict` | 25 | 100.0% |
| `global_prominence` | 14 | 92.9% |
| `global_uk_postcode` | 35 | 100.0% |
| `global_us_rooftop` | 70 | 100.0% |

## Per-Slice <250m Accuracy (Top-1)

| Slice | Count | texspace <250m |
|---|---:|---:|
| `global_americas_rooftop` | 45 | 100.0% |
| `global_asia_oceania_rooftop` | 35 | 97.1% |
| `global_coordinate` | 10 | 100.0% |
| `global_eu_rooftop` | 85 | 97.6% |
| `global_landmark` | 39 | 76.9% |
| `global_messy_typo` | 65 | 95.4% |
| `global_multilingual` | 12 | 41.7% |
| `global_plus_code` | 14 | 100.0% |
| `global_postal_conflict` | 25 | 100.0% |
| `global_prominence` | 14 | 42.9% |
| `global_uk_postcode` | 35 | 100.0% |
| `global_us_rooftop` | 70 | 100.0% |

## Structured Component Accuracy (CASS-Style) & Confidence Calibration

| Provider | House# Match | Locality Match | Postcode Match | ECE (↓ better) | Brier Score (↓ better) |
|---|---:|---:|---:|---:|---:|
| **texspace** | 99.6% | 64.3% | 97.3% | 0.059 | 0.026 |

## Negative / Unmatchable Slice (Abstention & Anti-Hallucination)

| Provider | Queries | Pure Abstain (0 res) | Honest Abstain/Coarse | Hallucination FPR (↓) | Gibberish Halluc. | Fake Street Halluc. | Impossible House# Halluc. |
|---|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 30 | 10.0% | 100.0% | 0.0% | 0.0% | n/a | n/a |
