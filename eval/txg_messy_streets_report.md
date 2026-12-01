# MESSY STREETS Benchmark Report (`texspace` Serverless TXG v1)

- **Archive:** `data/txg_planet` (`8.52 GB` static `.txg` v1 — `router.txg` + 128 Hilbert-clustered shards, zero SQLite / zero server)
- **Benchmark:** [MESSY STREETS](https://github.com/EdGaere/MessyStreets) (Edward Gaere & Florian von Wangenheim, ACM SIGSPATIAL '26, `doi:10.1145/3841645.3843362`)
- **Protocol:** Verbatim web addresses from the 2024 Web Data Commons corpus submitted out-of-the-box with zero preprocessing or tuning (`texspace batch --db data/txg_planet --limit 1`). Strict exact geohash cell matching (no neighbor forgiveness).
- **Baselines:** Paper Table 4 & Table 5 published baselines (`mean ± 2 SEM` over 10 runs × 100 addresses) loaded directly from `EdGaere/MessyStreets/artifact/data/expected/table{4,5}.json`.

## Paper Table 4 — Gold Tier (10 runs × 100 = 1,000 verbatim web addresses)

| Geocoder | Type | CRR (Found) | GH1 (±2,500 km) | GH4 (±20 km) | GH6 (±0.6 km) |
|---|---|---:|---:|---:|---:|
| Google Maps API v3 | Commercial API | 100.0% ±0.0 | 100.0% ±0.0 | 98.6% ±0.7 | 88.3% ±2.0 |
| ArcGIS API | Commercial API | 99.8% ±0.3 | 99.8% ±0.3 | 97.9% ±1.3 | 85.3% ±2.8 |
| Here API v7 | Commercial API | 99.1% ±0.6 | 99.0% ±0.5 | 97.6% ±0.5 | 85.1% ±2.0 |
| MapQuest API | Commercial API | 100.0% ±0.0 | 98.5% ±0.5 | 97.1% ±0.5 | 84.0% ±1.5 |
| Azure Maps API | Commercial API | 97.2% ±0.8 | 97.1% ±0.9 | 94.8% ±1.5 | 81.3% ±3.7 |
| Mapbox API | Commercial API | 99.1% ±0.5 | 98.6% ±0.7 | 95.1% ±1.5 | 81.0% ±2.9 |
| TomTom API | Commercial API | 94.0% ±1.3 | 93.9% ±1.4 | 91.8% ±1.7 | 79.4% ±3.6 |
| Geoapify API | Commercial API | 99.7% ±0.4 | 99.2% ±0.5 | 96.3% ±1.2 | 79.1% ±3.7 |
| **texspace TXG (serverless, 8.5 GB)** | Serverless CDN / MIT | **100.0% ±0.0** | **98.6% ±0.8** | **92.8% ±1.5** | **70.4% ±4.0** |
| OpenCage API | Commercial API | 98.4% ±1.0 | 97.4% ±1.0 | 90.2% ±1.8 | 68.2% ±2.9 |
| Pelias API | Open-source / ES | 96.6% ±1.8 | 94.1% ±2.5 | 85.9% ±3.3 | 67.8% ±4.4 |
| Komoot Photon API | Open-source / ES | 88.1% ±1.0 | 88.0% ±1.1 | 84.9% ±1.1 | 62.8% ±2.5 |
| Nominatim API | Open-source / PG | 68.2% ±4.3 | 68.2% ±4.3 | 66.6% ±4.7 | 55.6% ±3.6 |

*`texspace` Table 4 spatial distance quantiles (1,000 queries): median **52.8 m**, P75 311.9 m, P90 3.17 km, P95 9.12 km; wall 5.9 s (168.8 QPS parallel across all cores).*

*Note: For additional open-source context, `open-geocode` (`og`, opengeocode.com) separately self-reports Gold-tier MESSY STREETS scores of `100.0%` CRR / `99.1%` GH1 / `93.9%` GH4 / `78.0%` GH6.*

## Paper Table 5 — Surface-Form Divergence & Component Verification (4 × 1,000 queries)

| Geocoder | Gold Low-Div CRR | Gold Low-Div GH6 | Gold High-Div CRR | Gold High-Div GH6 | Silver Low-Div CRR | Silver Low-Div GH6 | Silver High-Div CRR | Silver High-Div GH6 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **texspace TXG (serverless, 8.5 GB)** | **100.0% ±0.0** | **77.6% ±3.1** | **100.0% ±0.0** | **64.2% ±2.8** | **100.0% ±0.0** | **76.0% ±4.0** | **100.0% ±0.0** | **67.0% ±2.2** |
| Google Maps API v3 | 100.0% ±0.0 | 90.8% ±1.1 | 100.0% ±0.0 | 84.5% ±1.8 | 100.0% ±0.0 | 89.8% ±1.8 | 100.0% ±0.0 | 81.4% ±1.5 |
| Komoot Photon API | 94.2% ±1.4 | 70.5% ±3.8 | 81.4% ±1.7 | 54.9% ±2.3 | 94.2% ±1.0 | 72.3% ±3.4 | 80.2% ±2.7 | 50.7% ±2.9 |
| Nominatim API | 75.9% ±3.1 | 64.4% ±2.6 | 59.3% ±2.4 | 47.5% ±3.3 | 75.8% ±3.1 | 64.4% ±3.0 | 51.3% ±3.2 | 38.9% ±3.2 |
| Pelias API | 98.2% ±0.9 | 74.2% ±3.9 | 95.3% ±1.5 | 59.4% ±3.1 | 99.3% ±0.6 | 76.1% ±3.4 | 95.5% ±1.3 | 57.0% ±3.5 |

## Full Gold Tier (`release_gold_10k_final.jsonl.gz` — all 10,000 verbatim web addresses)

| Metric | Value |
|---|---:|
| Queries evaluated | 10,000 |
| Candidate Return Rate (CRR) | **100.00%** |
| Geohash 1 (±2,500 km) | **98.49%** |
| Geohash 4 (±20 km) | **93.19%** |
| Geohash 6 (±0.6 km) | **72.58%** |
| Within ≤50 m / ≤250 m / ≤1 km / ≤2.5 km | 51.8% / 73.4% / 84.0% / 89.2% |
| Median / P75 / P90 / P95 error | 44.7 m / 296.8 m / 2.87 km / 10.06 km |
| Parallel wall time & throughput | 57.5 s (174.0 QPS across all cores) |

## Reproduction

```bash
python3 scripts/bench_messy_streets.py --db data/txg_planet --threads 0 --report eval/txg_messy_streets_report.md
```

## Citation & Data Attribution

> Edward Gaere and Florian von Wangenheim. 2026. *MESSY STREETS: A Benchmark for Geocoding Real-World Addresses.* Proceedings of the 34th ACM International Conference on Advances in Geographic Information Systems (SIGSPATIAL '26), `https://doi.org/10.1145/3841645.3843362`.

Benchmark records originate from the 2024 Web Data Commons corpus verified against OpenStreetMap (© OpenStreetMap contributors, ODbL 1.0) and OpenAddresses (see `EdGaere/MessyStreets/artifact/LICENSE-DATA`).
