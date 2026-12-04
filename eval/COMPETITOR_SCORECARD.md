# Texspace Unified Competitor Evaluation Scorecard

- **Updated:** 2026-12-04 03:09 UTC
- **Engines tracked:** `texspace` (SQLite), `texspace_txg` (Serverless TXG v2), `google`, `arcgis`, `mapbox`, `pelias`, `photon` (+ 12 published MESSY STREETS baselines)
- **Cost:** `texspace` & `texspace_txg` = `$0` self-hosted / static CDN vs `$40–$5,000 / 1M` commercial APIs

## Cross-Suite Head-to-Head Matrix

| Benchmark / Metric | **texspace (SQLite)** | **texspace (TXG v2)** | Google Maps | ArcGIS World | Mapbox v6 | Pelias (Geocode.earth) | Photon (OSM) | Report |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| **Third-Party Global Addresses** (440, Top-1) | 95.2% | 94.3% | 93.6% | 95.0% | 87.5% | 76.6% | 63.2% | [third_party_global_holdout_report.md](third_party_global_holdout_report.md) |
| **Global Blind Holdout** (440 mixed, Top-1) | 96.4% | 95.2% | 92.5% | 91.6% | 85.9% | — | — | [global_blind_holdout_report.md](global_blind_holdout_report.md) |
| ↳ Global Blind Unmatchable FPR (↓) | 0.0% | 3.3% | 0.0% | 30.0% | 6.7% | — | — | [global_blind_holdout_report.md](global_blind_holdout_report.md) |
| **MESSY STREETS Gold** (1,000 web, GH6 ±0.6km) | 75.8% | 72.3% | 88.3% | 85.3% | 81.0% | 67.8% | 62.8% | [messy_streets_report.md](messy_streets_report.md) |
| **Third-Party Non-Address Holdout** (319, Top-1) | 73.4% | 75.9% | 85.3% | 77.4% | 33.2% | 60.2% | — | [third_party_non_address_holdout_report.md](third_party_non_address_holdout_report.md) |
| ↳ Non-Address Unmatchable FPR (↓) | 7.5% | 5.0% | 0.0% | 62.5% | 22.5% | 47.5% | — | [third_party_non_address_holdout_report.md](third_party_non_address_holdout_report.md) |
| **Global Reverse Geocoding** (120 pts, ≤150m) | 99.2% | 99.2% | 100.0% | 100.0% | 99.2% | 99.2% | 100.0% | [global_reverse_autocomplete_report.md](global_reverse_autocomplete_report.md) |
| ↳ Global Reverse Median Error (↓) | 9.0m | 12.3m | 10.0m | 4.7m | 10.3m | 2.6m | 6.1m | [global_reverse_autocomplete_report.md](global_reverse_autocomplete_report.md) |
| **Focused Autocomplete** (8 chars, Top-5) | 78.9% | 78.9% | — | 21.1% | 73.7% | 91.2% | — | [global_reverse_autocomplete_report.md](global_reverse_autocomplete_report.md) |
| **Focused Autocomplete** (12 chars, Top-5) | 80.7% | 80.7% | — | 57.9% | 68.4% | 93.0% | — | [global_reverse_autocomplete_report.md](global_reverse_autocomplete_report.md) |
| **Unfocused Autocomplete** (12 chars, Top-5) | 36.8% | 47.4% | — | 33.3% | 40.4% | 52.6% | — | [global_reverse_autocomplete_report.md](global_reverse_autocomplete_report.md) |
| **Nearby Search** — Radius Invariant (18 cases) | 100.0% | 100.0% | — | 100.0% | 95.8% | 84.3% | — | [nearby_report.md](nearby_report.md) |
| **Nearby Search** — Category Precision | 98.8% | 92.2% | — | 100.0% | 100.0% | 100.0% | — | [nearby_report.md](nearby_report.md) |
| **Nearby Search** — Third-Party Recall@15 | 37.7% | 30.9% | — | 24.5% | 2.9% | 33.3% | — | [nearby_report.md](nearby_report.md) |
| **Viewport-Focused Local Geocoding** (84, Top-1) | 83.3% | 81.0% | 63.1% | 95.2% | 60.7% | — | — | [local_focus_report.md](local_focus_report.md) |
| ↳ Ambiguous Streets / Homonyms / Chains | 100.0% / 93.3% / 50.0% | 93.3% / 93.3% / 50.0% | 83.3% / 86.7% / 8.3% | 100.0% / 96.7% / 87.5% | 86.7% / 73.3% / 12.5% | — / — / — | — / — / — | [local_focus_report.md](local_focus_report.md) |

## Non-Address Holdout Per-Slice Breakdown (319 Queries)

| Slice | **texspace (SQLite)** | **texspace (TXG v2)** | Google Maps | ArcGIS World | Mapbox v6 | Pelias (Geocode.earth) | Photon (OSM) |
|---|---:|---:|---:|---:|---:|---:|---:|
| `na_airport_iata` | 92.5% | 92.5% | 55.0% | 45.0% | 2.5% | 57.5% | — |
| `na_airport_name` | 82.5% | 90.0% | 97.5% | 82.5% | 12.5% | 90.0% | — |
| `na_civic_pois` | 62.3% | 66.7% | 85.5% | 81.2% | 26.1% | 36.2% | — |
| `na_commercial_venues` | 10.5% | 13.2% | 57.9% | 26.3% | 2.6% | 15.8% | — |
| `na_global_postcodes` | 86.0% | 84.0% | 100.0% | 98.0% | 66.0% | 78.0% | — |
| `na_intersections` | 86.0% | 96.0% | 96.0% | 100.0% | 38.0% | 68.0% | — |
| `na_neighborhood_admin` | 96.9% | 87.5% | 100.0% | 96.9% | 90.6% | 90.6% | — |

## Offline Sidecars & Serverless `enrich` (Texspace-Native)

- **Curated edge-case TZID accuracy (`tz.db` SQLite):** 100.0% (34/34)
- **Curated edge-case TZID accuracy (`tz.txg` TXG v2):** 100.0% (34/34)
- **SQLite vs TXG v2 exact TZID parity (all 114 pts):** 100.0% (114/114)
- **Python `zoneinfo` UTC/DST offset exact match (winter + summer):** 100.0% (228/228)
- **SQLite `tz.db` internal latency p50 / p95:** 0.050 ms / 0.078 ms
- **TXG `tz.txg` cold CLI latency p50 / p95:** 6.1 ms / 9.0 ms
- **`world_countries.txg` exact country match:** 100.0% (109/109)
- **`us_states.txg` exact US state/DC match:** 100.0% (27/27)
- **Open-ocean zero false polygon match:** 100.0% (5/5)
- **Spatial grid encodings (S2 + H3 + Geohash + Plus Code):** 100.0% (114/114)
- **Combined `enrich` cold CLI latency p50 / p95:** 22.8 ms / 48.0 ms

## Re-run Scorecard

```bash
python3 scripts/eval_scorecard.py
```
