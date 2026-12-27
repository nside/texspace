# ACL 2018 Toponym Resolution Corpora Report (`LGL`, `GeoVirus`, `TR-News`, `WikToR`)

- **Updated:** 2026-12-27 21:19 UTC
- **Source:** Gritta et al. (`milangritta/Pragmatic-Guide-to-Geoparsing-Evaluation`, ACL 2018)
- **TXG Archive:** `data/txg_planet_v4.previous-20261223-1050`
- **Evaluation mode:** Isolated context-free gazetteer lookup (no article prose context) via `texspace batch --limit 1 --compact` (3575 unique toponyms in 11.9s)

## 1. Per-Corpus Toponym Resolution

| Corpus | Toponyms | CRR | Acc@25km | Acc@161km | Median Err | AUC (↓) |
|---|---:|---:|---:|---:|---:|---:|
| `LGL` | 4462 | 99.8% | 32.6% | 50.2% | 150.03 km | 0.486 |
| `GeoVirus` | 2170 | 99.7% | 29.4% | 66.4% | 68.67 km | 0.440 |
| `TR-News` | 1275 | 99.6% | 32.2% | 53.2% | 103.57 km | 0.460 |
| `WikToR` | 5000 | 99.8% | 15.4% | 17.4% | 2621.21 km | 0.697 |
