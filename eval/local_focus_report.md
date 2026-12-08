# Viewport-Focused Local Geocoding Benchmark (sqlite, txg_v2, google, arcgis, here, mapbox, pelias)

- **Focus-biased cases:** 84 queries across 8 global metros (`30` ambiguous streets + `30` homonym neighborhoods/landmarks + `24` major chains), each queried *without* a city using viewport `focus_point` / `bounds`
- **Relational `<category> in <place>` via `nearby`:** 6 metro queries (`parks in San Francisco`, `museums in Madrid`, `stations in London`, `hospitals in Chicago`, `libraries in Madrid`, `parks in Brisbane`)

## 1. Overall Viewport-Focused Geocoding

| Engine | Queries | Top-1 Pass | Top-3 Pass | Streets (30) | Homonyms (30) | Chains (24) | Median Dist | P90 Dist | p50 ms |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **sqlite** | 84 | **96.4%** | 96.4% | 100.0% | 93.3% | 95.8% | 275m | 2.4km | 34.9 |
| **txg_v2** | 84 | **100.0%** | 100.0% | 100.0% | 100.0% | 100.0% | 187m | 2.2km | 100.3 |
| **google** | 84 | **63.1%** | 64.3% | 83.3% | 86.7% | 8.3% | 170m | 228.9km | 159.7 |
| **arcgis** | 84 | **95.2%** | 95.2% | 100.0% | 96.7% | 87.5% | 70m | 0.7km | 227.5 |
| **here** | 84 | **86.9%** | 88.1% | 83.3% | 90.0% | 87.5% | 314m | 12.6km | 147.0 |
| **mapbox** | 84 | **60.7%** | 65.5% | 86.7% | 73.3% | 12.5% | 871m | 5286.1km | 163.8 |
| **pelias** | 84 | **39.3%** | 48.8% | 63.3% | 36.7% | 12.5% | 842388m | 10752.4km | 264.6 |

## 2. Relational `<category> in <place>` via `nearby`

| Engine | Queries Passing (Anchor + ≥3 hits) | Total Hits | Radius Invariant (≤4km) | Category Precision |
|---|---:|---:|---:|---:|
| **sqlite** | **66.7%** (4/6) | 36 | 100.0% | 88.9% |
| **txg_v2** | **100.0%** (6/6) | 60 | 100.0% | 100.0% |
