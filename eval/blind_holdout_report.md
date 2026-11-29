# Geocoder Competitor Benchmark Report

- **Benchmark:** Strictly blind third-party CA+HI holdout benchmark (seed=20261129, 300 queries) — sourced from CDE Schools, LA Building Permits, DataSF Businesses, HI DOH OHCA & HI HHFDC (zero records ingested into texspace3)
- **Queries evaluated:** 300 (`top_k=3`)
- **Providers:** texspace, google, mapbox, pelias, arcgis

## Overall Summary (Standard Queries — Excluding APN/TMK)

| Provider | Queries | Top-1 Pass (95% CI) | Top-3 Pass | MRR | Miss | False Fallback (>2.5km) | p50 ms | p95 ms | Est. Cost / 1M |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 270 | 94.4% (91.0–96.6%) | 94.8% | 0.946 | 0.0% | 1.2% | 6.7 | 58.8 | $0 (self-hosted) |
| **google** | 270 | 90.0% (85.8–93.0%) | 90.4% | 0.902 | 0.0% | 2.0% | 143.9 | 195.7 | $5,000 |
| **mapbox** | 270 | 89.3% (85.0–92.4%) | 89.6% | 0.894 | 0.0% | 2.4% | 201.6 | 453.4 | $750–$5,000 |
| **pelias** | 270 | 64.4% (58.6–69.9%) | 64.4% | 0.644 | 1.9% | 21.2% | 232.0 | 283.9 | $500–$1,000 |
| **arcgis** | 270 | 95.2% (91.9–97.2%) | 95.6% | 0.954 | 0.0% | 0.4% | 196.5 | 1000.5 | $40–$500 |

## Spatial Error Distribution — CDF & Quantiles (Top-1, Standard Queries)

| Provider | ≤10m | ≤25m | ≤50m | ≤100m | ≤250m | ≤1km | ≤2.5km | Median (P50) | P75 | P90 | P95 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 31.1% | 52.6% | 65.9% | 83.7% | 93.7% | 97.0% | 97.8% | 21.8m | 71.7m | 161.6m | 360.4m |
| **google** | 30.0% | 48.9% | 63.0% | 80.7% | 90.0% | 92.6% | 97.0% | 27.3m | 76.0m | 247.6m | 2.05km |
| **mapbox** | 36.3% | 54.1% | 65.6% | 82.2% | 87.4% | 91.1% | 94.1% | 18.3m | 72.8m | 396.3m | 4.28km |
| **pelias** | 29.6% | 37.4% | 45.2% | 55.6% | 63.7% | 67.0% | 75.2% | 66.3m | 2.22km | 135.4km | 753.0km |
| **arcgis** | 56.3% | 72.2% | 80.7% | 90.7% | 94.8% | 96.7% | 98.5% | 7.7m | 32.7m | 90.2m | 404.9m |

## Per-Slice Top-1 Accuracy (Within Target Error)

| Slice | Count | texspace Top-1 | google Top-1 | mapbox Top-1 | pelias Top-1 | arcgis Top-1 |
|---|---:|---:|---:|---:|---:|---:|
| `blind_conflicting` | 30 | 100.0% | 80.0% | 96.7% | 26.7% | 100.0% |
| `blind_hawaii` | 40 | 100.0% | 95.0% | 100.0% | 87.5% | 100.0% |
| `blind_multi_unit` | 35 | 100.0% | 97.1% | 94.3% | 88.6% | 100.0% |
| `blind_noisy_messy` | 40 | 92.5% | 77.5% | 92.5% | 10.0% | 87.5% |
| `blind_poi_named` | 15 | 60.0% | 66.7% | 6.7% | 26.7% | 53.3% |
| `blind_rural_ca` | 35 | 97.1% | 100.0% | 97.1% | 85.7% | 100.0% |
| `blind_suburban_ca` | 35 | 91.4% | 94.3% | 88.6% | 80.0% | 97.1% |
| `blind_urban_ca` | 40 | 95.0% | 95.0% | 90.0% | 85.0% | 100.0% |

## Per-Slice <250m Accuracy (Top-1)

| Slice | Count | texspace <250m | google <250m | mapbox <250m | pelias <250m | arcgis <250m |
|---|---:|---:|---:|---:|---:|---:|
| `blind_conflicting` | 30 | 100.0% | 80.0% | 96.7% | 26.7% | 100.0% |
| `blind_hawaii` | 40 | 100.0% | 95.0% | 100.0% | 87.5% | 100.0% |
| `blind_multi_unit` | 35 | 100.0% | 97.1% | 94.3% | 88.6% | 100.0% |
| `blind_noisy_messy` | 40 | 92.5% | 77.5% | 92.5% | 10.0% | 87.5% |
| `blind_poi_named` | 15 | 60.0% | 66.7% | 6.7% | 20.0% | 53.3% |
| `blind_rural_ca` | 35 | 91.4% | 100.0% | 82.9% | 82.9% | 97.1% |
| `blind_suburban_ca` | 35 | 91.4% | 94.3% | 88.6% | 80.0% | 97.1% |
| `blind_urban_ca` | 40 | 95.0% | 95.0% | 90.0% | 85.0% | 100.0% |

## Structured Component Accuracy (CASS-Style) & Confidence Calibration

| Provider | House# Match | Locality Match | Postcode Match | ECE (↓ better) | Brier Score (↓ better) |
|---|---:|---:|---:|---:|---:|
| **texspace** | 92.6% | 84.8% | 93.7% | 0.033 | 0.036 |
| **google** | 90.4% | 88.1% | 95.3% | 0.128 | 0.072 |
| **mapbox** | 86.7% | 88.9% | 91.0% | 0.199 | 0.125 |
| **pelias** | 64.8% | 82.6% | 1.2% | 0.217 | 0.169 |
| **arcgis** | 96.3% | 84.1% | 93.3% | 0.029 | 0.037 |

## Negative / Unmatchable Slice (Abstention & Anti-Hallucination)

| Provider | Queries | Pure Abstain (0 res) | Honest Abstain/Coarse | Hallucination FPR (↓) | Gibberish Halluc. | Fake Street Halluc. | Impossible House# Halluc. |
|---|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 30 | 16.7% | 100.0% | 0.0% | 0.0% | 0.0% | 0.0% |
| **google** | 30 | 33.3% | 96.7% | 3.3% | 0.0% | 0.0% | 10.0% |
| **mapbox** | 30 | 10.0% | 96.7% | 3.3% | 10.0% | 0.0% | 0.0% |
| **pelias** | 30 | 26.7% | 96.7% | 3.3% | 10.0% | 0.0% | 0.0% |
| **arcgis** | 30 | 26.7% | 93.3% | 6.7% | 20.0% | 0.0% | 0.0% |

## Head-to-Head vs `texspace` (Standard Queries, Top-1 Pass + Exact McNemar Test)

| Competitor | Both Pass | `texspace` Only Pass | Competitor Only Pass | Both Fail | McNemar p-value |
|---|---:|---:|---:|---:|---:|
| **google** | 236 | **19** | 7 | 8 | 0.0290 * |
| **mapbox** | 236 | **19** | 5 | 10 | 0.0066 ** |
| **pelias** | 172 | **83** | 2 | 13 | 1.89e-22 *** |
| **arcgis** | 250 | **5** | 7 | 8 | 0.7744 |
