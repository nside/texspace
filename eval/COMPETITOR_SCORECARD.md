# Texspace Unified Competitor Evaluation Scorecard

- **Updated:** 2026-12-27 21:19 UTC
- **Engines tracked:** `texspace` (`.txg` v4 static/mmap), `google`, `arcgis`, `here`, `mapbox`, `pelias`, `photon` (+ 12 published MESSY STREETS baselines)
- **Cost:** `texspace` = `$0` self-hosted / static CDN vs `$40–$5,000 / 1M` commercial APIs

## Cross-Suite Head-to-Head Matrix

| Benchmark / Metric | **texspace (.txg v4)** | Google Maps | ArcGIS World | HERE v7 | Mapbox v6 | Pelias (Geocode.earth) | Photon (OSM) | Report |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| **Third-Party Global Addresses** (440, Top-1) | 96.8% | 93.9% | 95.0% | 90.9% | 87.0% | 76.6% | 63.2% | [third_party_global_holdout_report.md](third_party_global_holdout_report.md) |
| **Global Blind Holdout** (440 mixed, Top-1) | 99.5% | 92.5% | 91.6% | 84.3% | 85.9% | 58.2% | — | [global_blind_holdout_report.md](global_blind_holdout_report.md) |
| ↳ Global Blind Unmatchable FPR (↓) | 0.0% | 0.0% | 30.0% | 0.0% | 6.7% | 0.0% | — | [global_blind_holdout_report.md](global_blind_holdout_report.md) |
| **MESSY STREETS Gold** (1,000 web, GH6 ±0.6km) | 82.9% | 88.3% | 85.3% | 85.1% | 81.0% | 67.8% | 62.8% | [txg_messy_streets_report.md](txg_messy_streets_report.md) |
| **Third-Party Non-Address Holdout** (319, Top-1) | 88.4% | 85.3% | 77.4% | 66.8% | 33.2% | 60.2% | — | [third_party_non_address_holdout_report.md](third_party_non_address_holdout_report.md) |
| ↳ Non-Address Unmatchable FPR (↓) | 0.0% | 0.0% | 62.5% | 27.5% | 22.5% | 47.5% | — | [third_party_non_address_holdout_report.md](third_party_non_address_holdout_report.md) |
| **Global Reverse Geocoding** (120 pts, ≤150m) | 100.0% | 100.0% | 100.0% | 100.0% | 99.2% | 99.2% | — | [global_reverse_autocomplete_report.md](global_reverse_autocomplete_report.md) |
| ↳ Global Reverse Median Error (↓) | 2.6m | 10.0m | 4.7m | 4.6m | 10.3m | 2.6m | — | [global_reverse_autocomplete_report.md](global_reverse_autocomplete_report.md) |
| **Focused Autocomplete** (8 chars, Top-5) | 96.5% | — | 21.1% | 91.2% | 73.7% | 91.2% | — | [global_reverse_autocomplete_report.md](global_reverse_autocomplete_report.md) |
| **Focused Autocomplete** (12 chars, Top-5) | 98.2% | — | 57.9% | 96.5% | 68.4% | 93.0% | — | [global_reverse_autocomplete_report.md](global_reverse_autocomplete_report.md) |
| **Unfocused Autocomplete** (12 chars, Top-5) | 70.2% | — | 33.3% | 57.9% | 40.4% | 52.6% | — | [global_reverse_autocomplete_report.md](global_reverse_autocomplete_report.md) |
| **Nearby Search** — Radius Invariant (18 cases) | 100.0% | — | 100.0% | 100.0% | 95.8% | 84.3% | — | [nearby_report.md](nearby_report.md) |
| **Nearby Search** — Category Precision | 98.9% | — | 100.0% | 98.8% | 100.0% | 100.0% | — | [nearby_report.md](nearby_report.md) |
| **Nearby Search** — Third-Party Recall@15 | 62.7% | — | 24.5% | 27.9% | 2.9% | 33.3% | — | [nearby_report.md](nearby_report.md) |
| **Viewport-Focused Local Geocoding** (84, Top-1) | 100.0% | 65.5% | 95.2% | 86.9% | 60.7% | 39.3% | — | [local_focus_report.md](local_focus_report.md) |
| ↳ Ambiguous Streets / Homonyms / Chains | 100.0% / 100.0% / 100.0% | 86.7% / 86.7% / 12.5% | 100.0% / 96.7% / 87.5% | 83.3% / 90.0% / 87.5% | 86.7% / 73.3% / 12.5% | 63.3% / 36.7% / 12.5% | — / — / — | [local_focus_report.md](local_focus_report.md) |
| **Popular Shorthands & Metro Codes** (97, Top-1) | 95.9% | — | — | — | — | — | — | [popular_places_report.md](popular_places_report.md) |
| **GeoCorpora** (2,864 mentions, Acc@161km) | 57.5% | — | — | — | — | — | — | [geocorpora_report.md](geocorpora_report.md) |
| ↳ GeoCorpora `<=4`-char Abbrevs (Acc@161km) | 33.3% | — | — | — | — | — | — | [geocorpora_report.md](geocorpora_report.md) |
| **Toponym Corpora** (LGL / GeoVirus / TR-News / WikToR) | 50.2% / 66.4% / 53.2% / 17.4% | — | — | — | — | — | — | [toponym_corpora_report.md](toponym_corpora_report.md) |
| **Pelias Acceptance Portable** (overall / abbrev+admin) | 51.8% / 34.3% | — | — | — | — | — | — | [pelias_acceptance_report.md](pelias_acceptance_report.md) |

## Non-Address Holdout Per-Slice Breakdown (319 Queries)

| Slice | **texspace (.txg v4)** | Google Maps | ArcGIS World | HERE v7 | Mapbox v6 | Pelias (Geocode.earth) | Photon (OSM) |
|---|---:|---:|---:|---:|---:|---:|---:|
| `na_airport_iata` | 97.5% | 55.0% | 45.0% | 17.5% | 2.5% | 57.5% | — |
| `na_airport_name` | 92.5% | 97.5% | 82.5% | 40.0% | 12.5% | 90.0% | — |
| `na_civic_pois` | 88.4% | 85.5% | 81.2% | 82.6% | 26.1% | 36.2% | — |
| `na_commercial_venues` | 44.7% | 57.9% | 26.3% | 47.4% | 2.6% | 15.8% | — |
| `na_global_postcodes` | 92.0% | 100.0% | 98.0% | 88.0% | 66.0% | 78.0% | — |
| `na_intersections` | 100.0% | 96.0% | 100.0% | 78.0% | 38.0% | 68.0% | — |
| `na_neighborhood_admin` | 100.0% | 100.0% | 96.9% | 100.0% | 90.6% | 90.6% | — |

## Offline Sidecars & Serverless `enrich` (Texspace-Native)

- **Curated edge-case TZID accuracy (`tz.db` SQLite):** 100.0% (34/34)
- **Curated edge-case TZID accuracy (`tz.txg` TXG v2):** 100.0% (34/34)
- **SQLite vs TXG v2 exact TZID parity (all 114 pts):** 100.0% (114/114)
- **Python `zoneinfo` UTC/DST offset exact match (winter + summer):** 100.0% (228/228)
- **SQLite `tz.db` internal latency p50 / p95:** 0.050 ms / 0.080 ms
- **TXG `tz.txg` cold CLI latency p50 / p95:** 6.1 ms / 9.7 ms
- **`world_countries.txg` exact country match:** 100.0% (109/109)
- **`us_states.txg` exact US state/DC match:** 100.0% (27/27)
- **Open-ocean zero false polygon match:** 100.0% (5/5)
- **Spatial grid encodings (S2 + H3 + Geohash + Plus Code):** 100.0% (114/114)
- **Combined `enrich` cold CLI latency p50 / p95:** 19.8 ms / 38.8 ms

## Re-run Scorecard & Regression Gate

```bash
python3 scripts/eval_scorecard.py --check
```
