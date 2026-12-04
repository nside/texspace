# Geocoder Competitor Benchmark Report

- **Benchmark:** Strictly independent third-party global non-address geocoding dev suite (seed=20261203, 359 queries: civic POIs, commercial venues, airports/IATA, DOT street intersections, global postcodes, neighborhoods/admin, and realistic abstention)
- **Queries evaluated:** 359 (`top_k=3`)
- **Providers:** texspace, texspace_txg

## Overall Summary (Standard Queries — Excluding APN/TMK)

| Provider | Queries | Top-1 Pass (95% CI) | Top-3 Pass | MRR | Miss | False Fallback (>2.5km) | p50 ms | p95 ms | Est. Cost / 1M |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 319 | 73.7% (68.6–78.2%) | 76.2% | 0.748 | 0.0% | n/a | 96.9 | 721.6 | $0 (self-hosted) |
| **texspace_txg** | 319 | 74.0% (68.9–78.5%) | 78.1% | 0.760 | 0.0% | n/a | 95.4 | 465.9 | $0 (static CDN) |

## Spatial Error Distribution — CDF & Quantiles (Top-1, Standard Queries)

| Provider | ≤10m | ≤25m | ≤50m | ≤100m | ≤250m | ≤1km | ≤2.5km | Median (P50) | P75 | P90 | P95 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 21.9% | 27.6% | 33.2% | 39.2% | 48.6% | 67.1% | 75.9% | 276.0m | 2.29km | 22.8km | 822.8km |
| **texspace_txg** | 11.9% | 17.2% | 31.7% | 38.9% | 48.0% | 67.4% | 76.2% | 300.0m | 2.01km | 52.0km | 384.7km |

## Per-Slice Top-1 Accuracy (Within Target Error)

| Slice | Count | texspace Top-1 | texspace_txg Top-1 |
|---|---:|---:|---:|
| `na_airport_iata` | 40 | 92.5% | 90.0% |
| `na_airport_name` | 40 | 82.5% | 77.5% |
| `na_civic_pois` | 69 | 63.8% | 59.4% |
| `na_commercial_venues` | 38 | 10.5% | 18.4% |
| `na_global_postcodes` | 50 | 98.0% | 98.0% |
| `na_intersections` | 50 | 80.0% | 90.0% |
| `na_neighborhood_admin` | 32 | 87.5% | 84.4% |

## Per-Slice <250m Accuracy (Top-1)

| Slice | Count | texspace <250m | texspace_txg <250m |
|---|---:|---:|---:|
| `na_airport_iata` | 40 | 60.0% | 55.0% |
| `na_airport_name` | 40 | 55.0% | 52.5% |
| `na_civic_pois` | 69 | 58.0% | 52.2% |
| `na_commercial_venues` | 38 | 10.5% | 10.5% |
| `na_global_postcodes` | 50 | 28.0% | 28.0% |
| `na_intersections` | 50 | 80.0% | 90.0% |
| `na_neighborhood_admin` | 32 | 34.4% | 34.4% |

## Structured Component Accuracy (CASS-Style) & Confidence Calibration

| Provider | House# Match | Locality Match | Postcode Match | ECE (↓ better) | Brier Score (↓ better) |
|---|---:|---:|---:|---:|---:|
| **texspace** | n/a | 81.4% | 100.0% | 0.058 | 0.111 |
| **texspace_txg** | n/a | 66.7% | 100.0% | 0.117 | 0.127 |

## Negative / Unmatchable Slice (Abstention & Anti-Hallucination)

| Provider | Queries | Pure Abstain (0 res) | Honest Abstain/Coarse | Hallucination FPR (↓) | `fictional` Halluc. | `non_location` Halluc. | `person_name` Halluc. | `plausible_fake_street` Halluc. |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 40 | 0.0% | 82.5% | 17.5% | 10.0% | 0.0% | 60.0% | 0.0% |
| **texspace_txg** | 40 | 0.0% | 77.5% | 22.5% | 20.0% | 0.0% | 70.0% | 0.0% |

## Head-to-Head vs `texspace` (Standard Queries, Top-1 Pass + Exact McNemar Test)

| Competitor | Both Pass | `texspace` Only Pass | Competitor Only Pass | Both Fail | McNemar p-value |
|---|---:|---:|---:|---:|---:|
| **texspace_txg** | 219 | **16** | 17 | 67 | 1.0000 |
