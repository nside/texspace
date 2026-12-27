# GeoCorpora Third-Party Toponym Resolution Report

- **Updated:** 2026-12-27 21:19 UTC
- **Dataset:** Penn State GeoVISTA GeoCorpora (`geocorpora_1544784178012.tsv`, MIT, Wallgrün et al. IJGIS 2018)
- **TXG Archive:** `data/txg_planet_v4.previous-20261223-1050`
- **Evaluation mode:** Verbatim isolated surface strings via `texspace batch --limit 1 --compact` (1227 unique strings in 3.5s)

## 1. GeoCorpora Toponym Resolution Summary

| Slice | Mentions | CRR | Acc@25km | Acc@161km | Median Err |
|---|---:|---:|---:|---:|---:|
| `all_mentions` | 2864 | 99.5% | 35.2% | 57.5% | 77.16 km |
| `non_canonical` | 1613 | 99.1% | 20.9% | 45.5% | 166.32 km |
| `short_abbrev_le4` | 544 | 98.7% | 19.3% | 33.3% | 166.32 km |
| `unique_mentions` | 1186 | 98.7% | 42.4% | 55.4% | 59.61 km |
