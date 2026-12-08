# MESSY STREETS Benchmark Report (`texspace`)

- **Benchmark:** [MESSY STREETS](https://github.com/EdGaere/MessyStreets) (Edward Gaere & Florian von Wangenheim, ACM SIGSPATIAL '26, `doi:10.1145/3841645.3843362`)
- **Protocol:** Verbatim web addresses from the 2024 Web Data Commons corpus submitted out-of-the-box with zero preprocessing or tuning (`texspace batch --limit 1`, default `balanced` profile). Strict exact geohash cell matching (no neighbor forgiveness).
- **Baselines:** Paper Table 4 & Table 5 published baselines (`mean ± 2 SEM` over 10 runs × 100 addresses) loaded directly from `EdGaere/MessyStreets/artifact/data/expected/table{4,5}.json`.

## Paper Table 4 — Gold Tier (10 runs × 100 = 1,000 verbatim web addresses)

| Geocoder | Type | CRR (Found) | GH1 (±2,500 km) | GH4 (±20 km) | GH6 (±0.6 km) |
|---|---|---:|---:|---:|---:|
| Google Maps API v3 | Commercial API | 100.0% ±0.0 | 100.0% ±0.0 | 98.6% ±0.7 | 88.3% ±2.0 |
| ArcGIS API | Commercial API | 99.8% ±0.3 | 99.8% ±0.3 | 97.9% ±1.3 | 85.3% ±2.8 |
| Here API v7 | Commercial API | 99.1% ±0.6 | 99.0% ±0.5 | 97.6% ±0.5 | 85.1% ±2.0 |
| MapQuest API | Commercial API | 100.0% ±0.0 | 98.5% ±0.5 | 97.1% ±0.5 | 84.0% ±1.5 |
| **texspace (TXG v4)** | Self-hosted / MIT | **100.0% ±0.0** | **99.6% ±0.3** | **97.1% ±1.0** | **82.3% ±2.2** |
| Azure Maps API | Commercial API | 97.2% ±0.8 | 97.1% ±0.9 | 94.8% ±1.5 | 81.3% ±3.7 |
| Mapbox API | Commercial API | 99.1% ±0.5 | 98.6% ±0.7 | 95.1% ±1.5 | 81.0% ±2.9 |
| TomTom API | Commercial API | 94.0% ±1.3 | 93.9% ±1.4 | 91.8% ±1.7 | 79.4% ±3.6 |
| Geoapify API | Commercial API | 99.7% ±0.4 | 99.2% ±0.5 | 96.3% ±1.2 | 79.1% ±3.7 |
| OpenCage API | Commercial API | 98.4% ±1.0 | 97.4% ±1.0 | 90.2% ±1.8 | 68.2% ±2.9 |
| Pelias API | Open-source / ES | 96.6% ±1.8 | 94.1% ±2.5 | 85.9% ±3.3 | 67.8% ±4.4 |
| Komoot Photon API | Open-source / ES | 88.1% ±1.0 | 88.0% ±1.1 | 84.9% ±1.1 | 62.8% ±2.5 |
| Nominatim API | Open-source / PG | 68.2% ±4.3 | 68.2% ±4.3 | 66.6% ±4.7 | 55.6% ±3.6 |

*`texspace` Table 4 spatial distance quantiles (1,000 queries): median **26.7 m**, P75 119.5 m, P90 678.2 m, P95 3.02 km; wall 11.7 s (85.4 QPS parallel across all cores).*

*Note: For additional open-source context, `open-geocode` (`og`, opengeocode.com) separately self-reports Gold-tier MESSY STREETS scores of `100.0%` CRR / `99.1%` GH1 / `93.9%` GH4 / `78.0%` GH6.*

## Reproduction

```bash
python3 scripts/bench_messy_streets.py --db data/txg_planet_v4 --threads 0
```

## Citation & Data Attribution

> Edward Gaere and Florian von Wangenheim. 2026. *MESSY STREETS: A Benchmark for Geocoding Real-World Addresses.* Proceedings of the 34th ACM International Conference on Advances in Geographic Information Systems (SIGSPATIAL '26), `https://doi.org/10.1145/3841645.3843362`.

Benchmark records originate from the 2024 Web Data Commons corpus verified against OpenStreetMap (© OpenStreetMap contributors, ODbL 1.0) and OpenAddresses (see `EdGaere/MessyStreets/artifact/LICENSE-DATA`).
