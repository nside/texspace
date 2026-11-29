# Geocoder Competitor Benchmark Report

- **Benchmark:** Seeded California + Hawaii regression & competitor benchmark (seed=20261128, 480 queries)
- **Queries evaluated:** 60 (`top_k=3`)
- **Providers:** texspace, google, mapbox, pelias, arcgis, nominatim

## Overall Summary (Standard Queries — Excluding APN/TMK)

| Provider | Queries | Top-1 Pass | Top-3 Pass | <50m (Top-1) | <250m (Top-1) | MRR | Miss | False Fallback (>2.5km) | p50 ms | p95 ms |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace** | 54 | 100.0% | 100.0% | 96.3% | 96.3% | 1.000 | 0.0% | 0.0% | 19.4 | 49.1 |
| **google** | 54 | 98.1% | 98.1% | 87.0% | 92.6% | 0.981 | 0.0% | 0.0% | 160.6 | 217.1 |
| **mapbox** | 54 | 96.3% | 96.3% | 81.5% | 88.9% | 0.963 | 0.0% | 2.4% | 203.4 | 325.2 |
| **pelias** | 54 | 61.1% | 61.1% | 55.6% | 55.6% | 0.611 | 0.0% | 40.5% | 237.9 | 307.8 |
| **arcgis** | 54 | 94.4% | 98.1% | 81.5% | 88.9% | 0.963 | 0.0% | 2.4% | 247.0 | 1012.0 |
| **nominatim** | 54 | 55.6% | 55.6% | 42.6% | 48.1% | 0.556 | 40.7% | 4.8% | 490.9 | 829.4 |

## Per-Slice Top-1 Accuracy (Within Target Error)

| Slice | Count | texspace Top-1 | google Top-1 | mapbox Top-1 | pelias Top-1 | arcgis Top-1 | nominatim Top-1 |
|---|---:|---:|---:|---:|---:|---:|---:|
| `clean_address` | 6 | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% | 83.3% |
| `conflicting_city` | 6 | 100.0% | 83.3% | 83.3% | 0.0% | 83.3% | 0.0% |
| `cross_street` | 6 | 100.0% | 100.0% | 100.0% | 16.7% | 83.3% | 0.0% |
| `diacritics` | 6 | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% |
| `interpolation` | 6 | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% |
| `landmarks_disambig` | 6 | 100.0% | 100.0% | 83.3% | 66.7% | 83.3% | 83.3% |
| `light_typo` | 6 | 100.0% | 100.0% | 100.0% | 66.7% | 100.0% | 33.3% |
| `moderate_mutation` | 6 | 100.0% | 100.0% | 100.0% | 0.0% | 100.0% | 0.0% |
| `parcel_apn` | 6 | 100.0% | 0.0% | 0.0% | 0.0% | 0.0% | 0.0% |
| `parcel_exact` | 6 | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% |

## Per-Slice <250m Accuracy (Top-1)

| Slice | Count | texspace <250m | google <250m | mapbox <250m | pelias <250m | arcgis <250m | nominatim <250m |
|---|---:|---:|---:|---:|---:|---:|---:|
| `clean_address` | 6 | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% | 83.3% |
| `conflicting_city` | 6 | 100.0% | 83.3% | 83.3% | 0.0% | 83.3% | 0.0% |
| `cross_street` | 6 | 100.0% | 100.0% | 100.0% | 16.7% | 83.3% | 0.0% |
| `diacritics` | 6 | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% |
| `interpolation` | 6 | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% |
| `landmarks_disambig` | 6 | 66.7% | 50.0% | 16.7% | 16.7% | 33.3% | 16.7% |
| `light_typo` | 6 | 100.0% | 100.0% | 100.0% | 66.7% | 100.0% | 33.3% |
| `moderate_mutation` | 6 | 100.0% | 100.0% | 100.0% | 0.0% | 100.0% | 0.0% |
| `parcel_apn` | 6 | 100.0% | 0.0% | 0.0% | 0.0% | 0.0% | 0.0% |
| `parcel_exact` | 6 | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% | 100.0% |
