# Popular Place Shorthands, Metro Codes & Abbreviated-Context Report

- **Updated:** 2026-12-27 20:24 UTC
- **TXG Archive:** `data/txg_planet_v4.previous-20261223-1050`
- **Queries evaluated:** 97 (search + autocomplete, unfocused + out-of-viewport London focus)

## 1. Summary

| Engine | Queries | Top-1 Pass | p50 ms | p95 ms |
|---|---:|---:|---:|---:|
| **texspace_txg** | 97 | **95.9%** (93/97) | 59.7 | 315.3 |

## 2. Per-Slice Breakdown

| Slice | Passed | Total | Top-1 Pass | p50 ms |
|---|---:|---:|---:|---:|
| `shorthand_search` | 36 | 37 | 97.3% | 122.0 |
| `world_metros_search` | 15 | 16 | 93.8% | 67.6 |
| `abbrev_context` | 13 | 14 | 92.9% | 100.2 |
| `shorthand_autocomplete` | 15 | 16 | 93.8% | 15.1 |
| `iata_hub_guard` | 14 | 14 | 100.0% | 13.2 |

## 3. Failures

| Slice | Mode | Query | Focus | Top-1 Hit | Reason |
|---|---|---|---|---|---|
| `shorthand_search` | `search` | `sao` | none | São Paulo [region] (br_se) | dist=247.2km > 40.0km |
| `world_metros_search` | `search` | `São Paulo` | none | São Paulo [region] (br_se) | dist=247.2km > 40.0km |
| `abbrev_context` | `autocomplete` | `1600 Pennsylvania Ave NW, DC` | none | none | empty |
| `shorthand_autocomplete` | `autocomplete` | `hcmc` | none | Thành phố Hồ Chí Minh [region] (sea_th_vn) | dist=152.5km > 35.0km |
