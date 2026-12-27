---
description: Mandatory engineering rules for texspace, including zero-regression benchmark release gating and holdout hygiene.
---

# Texspace Engineering Rules

## 1. Zero Benchmark Regressions (Hard Release Gate)

- **Never push, deploy, upload shards, publish crates, or cut a release if ANY tracked benchmark metric regresses** relative to `eval/benchmark_floors.json`.
- Tracked suites (70 deterministic metrics across 12 suites in `eval/benchmark_floors.json`):
  1. Third-Party Global Addresses (`eval/third_party_global_holdout_report.md`)
  2. Global Blind Holdout + Unmatchable FPR + Calibration (`eval/global_blind_holdout_report.md`)
  3. MESSY STREETS Table 4, Table 5, and Full Gold 10k (`eval/txg_messy_streets_report.md`)
  4. Third-Party Non-Address Holdout + all 7 per-slice metrics + FPR (`eval/third_party_non_address_holdout_report.md`)
  5. Global Reverse Geocoding & Autocomplete (`eval/global_reverse_autocomplete_report.md`)
  6. Nearby & Directional Search + Private `TXGO` Overlay (`eval/nearby_report.md`)
  7. Viewport-Focused Local Geocoding (`eval/local_focus_report.md`)
  8. Offline Sidecars & Serverless `enrich` (`eval/enrich_sidecars_report.md`)
  9. Popular Place Shorthands, Metro Codes & Abbreviated Context (`eval/popular_places_report.md`)
  10. GeoCorpora Colloquial & Abbreviated Toponym Resolution (`eval/geocorpora_report.md`)
  11. ACL 2018 Toponym Resolution Corpora: LGL, GeoVirus, TR-News, WikToR (`eval/toponym_corpora_report.md`)
  12. Pelias Acceptance-Tests Portable Suite (`eval/pelias_acceptance_report.md`)
- Before pushing or deploying any change to engine, text, spatial, index, archive (`txg`), ingest, or shard-packing code:
  1. Re-run all affected benchmark suites against the rebuilt binary/shards so `eval/*.md` reflects the exact code being shipped.
  2. Regenerate the scorecard and enforce the gate:
     ```bash
     python3 scripts/eval_scorecard.py --check
     ```
  3. If any metric regresses, **stop and fix the regression before pushing or releasing**.
  4. If benchmarks strictly improve with **zero regressions**, lock in the new high-water marks monotonically:
     ```bash
     python3 scripts/eval_scorecard.py --ratchet
     ```
- **Never lower, weaken, or delete a floor in `eval/benchmark_floors.json`** to bypass a regression. CI (`ci.yml`, `release.yml`, `publish-crates.yml`, `pages.yml`), R2 uploads (`scripts/publish_txg_r2.py`), and `.githooks/pre-push` enforce monotonic floors automatically.
- Enable the local pre-push hook once per clone:
  ```bash
  git config core.hooksPath .githooks
  ```

## 2. Holdout Hygiene & Pure Serverless Architecture

- **Never inspect holdout or MESSY STREETS Gold query strings** to tune rules or add query-specific patches. Diagnose failures structurally from general engine mechanics and public datasets.
- **No hardcoded country/language query hacks** — keep normalization, routing, and ranking general, data-driven, and Unicode-safe.
- **Stay 100% serverless & pure TEXSPACE:** Static `.txg` v4 shards + HTTP 206 Range WASM/SDK operation with zero backend servers or databases.
