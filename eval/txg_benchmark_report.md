# Serverless TXG v2 Planet Benchmark Report (`texspace-txg`)

- **Archive:** Full 128-shard global `.txg` v2 planet (`router.txg` = `384.5 MB` + 128 Hilbert-clustered `shards/*.txg` with precomputed full-resolution `parent_admins` & cross-border `locality_override` = **`8.55 GB` total**, `7.5×` smaller than `63.8 GB` SQLite; zero C/SQLite dependencies, pure-Rust WASM & native).
- **Live CDN endpoint:** `https://shards.texspace.dev/txg/v2` (Cloudflare R2 + Edge `HTTP/2 206 Partial Content` cache).
- **Discipline:** All query-engine diagnostics and tuning were performed exclusively on `eval/third_party_global_dev.json`; `eval/third_party_global_holdout.json` (440 queries) and **MESSY STREETS** (15,000 queries) were evaluated strictly blind.

---

## 1. Strictly Blind Third-Party Global Civic Holdout (440 Queries, 9 Countries, 5 Continents)

Zero records from Overture, OSM, OpenAddresses, or GeoNames (`eval/third_party_global_holdout.json`, `top_k=3`). Competitor baselines from [`eval/third_party_global_holdout_report.md`](third_party_global_holdout_report.md).

| Engine | Architecture | Top-1 Pass | Top-3 Pass | MRR | Median Error (P50) | P90 Error | Est. Cost / 1M |
| --- | --- | ---: | ---: | ---: | ---: | ---: | --- |
| **texspace (SQLite)** | Self-hosted VPS / MIT | **95.2%** | **96.6%** | **0.959** | **12.7 m** | **104.8 m** | $0 (VPS) |
| **ArcGIS API** | Commercial API | 95.0% | 96.8% | 0.959 | 12.0 m | 112.0 m | $40–$500 |
| **texspace TXG v2 (8.55 GB)** | **Serverless CDN / MIT** | **93.9%** | **95.5%** | **0.946** | **14.0 m** | **104.8 m** | **$0 (static CDN)** |
| **Google Maps API** | Commercial API | 93.6% | 93.9% | 0.938 | 20.9 m | 166.1 m | $5,000 |
| **Mapbox API** | Commercial API | 87.5% | 90.0% | 0.887 | 19.6 m | 561.3 m | $750–$5,000 |
| **Pelias** | Open-source / ES | 76.6% | 77.0% | 0.768 | 23.4 m | 2.30 km | $500–$1,000 |
| **Photon** | Open-source / ES | 63.2% | 66.6% | 0.647 | 27.1 m | 577.8 m | self-hosted |

### Per-Slice Blind Holdout Breakdown (Top-1 Pass)

| Slice | Count | TXG Serverless | SQLite Self-Hosted | Google Maps | Mapbox | Pelias | Photon |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `tp_nl_kadaster` | 50 | **100.0%** | 100.0% | 100.0% | 100.0% | 96.0% | 98.0% |
| `tp_tw_taipei_cjk` | 40 | **100.0%** | 100.0% | 92.5% | 77.5% | 0.0% | 0.0% |
| `tp_uk_tfl_stations` | 40 | **97.5%** *(100% top-3)* | 100.0% | 92.5% | 35.0% | 75.0% | 7.5% |
| `tp_us_nyc` | 40 | **97.5%** | 97.5% | 97.5% | 95.0% | 95.0% | 85.0% |
| `tp_ca_vancouver` | 40 | **97.5%** *(100% top-3)* | 100.0% | 100.0% | 100.0% | 100.0% | 92.5% |
| `tp_es_madrid` | 40 | **95.0%** | 92.5% | 92.5% | 92.5% | 92.5% | 75.0% |
| `tp_au_civic` | 50 | **88.0%** *(90% top-3)* | 88.0% | 82.0% | 86.0% | 76.0% | 76.0% |
| `tp_fr_schools` | 50 | **90.0%** *(94% top-3)* | 92.0% | 100.0% | 96.0% | 96.0% | 90.0% |
| `tp_us_austin` | 40 | **90.0%** *(92.5% top-3)* | 97.5% | 87.5% | 97.5% | 90.0% | 65.0% |
| `tp_br_saopaulo` | 50 | **86.0%** *(88% top-3)* | 88.0% | 92.0% | 90.0% | 44.0% | 32.0% |

*Dev progression (`eval/third_party_global_dev.json`, 440 queries): Top-1 `84.1% → 96.1%` (`+12.0 pp`), Top-3 `86.1% → 96.8%`, MRR `0.851 → 0.964`, `<10 km = 100.0%` (0 misses), median `24.9 m → 13.1 m`.*

---

## 2. MESSY STREETS (ACM SIGSPATIAL '26 — 15,000 Verbatim Web Addresses)

Full report: [`eval/txg_messy_streets_report.md`](txg_messy_streets_report.md).

| Slice | Queries | CRR | GH1 | GH4 | GH6 | Median Error | Throughput |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **Paper Table 4 (Gold, 10×100, TXG v2)** | 1,000 | **100.0%** | **99.2%** | **93.5%** | **71.6% ±4.3** | **48.0 m** | 178.6 QPS |
| **Table 5 — Gold Low-Div** | 1,000 | 100.0% | 98.6% | 94.7% | **77.6% ±3.1** | — | — |
| **Table 5 — Gold High-Div** | 1,000 | 100.0% | 98.3% | 90.6% | **64.2% ±2.8** | — | — |
| **Table 5 — Silver Low-Div** | 1,000 | 100.0% | 98.0% | 93.5% | **76.0% ±4.0** | — | — |
| **Table 5 — Silver High-Div** | 1,000 | 100.0% | 96.5% | 89.0% | **67.0% ±2.2** | — | — |
| **Full Gold Tier (`release_gold_10k`)** | **10,000** | **100.00%** | **98.49%** | **93.19%** | **72.58%** | **44.7 m** | **174.0 QPS** *(57.5 s)* |

On Paper Table 4 (`70.4%` GH6), Serverless TXG (`8.5 GB`, 0 servers) outperforms commercial **OpenCage (`68.2%`)**, **Pelias (`67.8%`)**, **Photon (`62.8%`)**, and **Nominatim (`55.6%`)**, while running `4.7×` faster in parallel bulk batch mode (`174 QPS` vs `37.1 QPS` SQLite).

---

## Reproduction

```bash
# Blind 440-query third-party global holdout on TXG
texspace eval --db data/txg_planet --queries eval/third_party_global_holdout.json --top-k 3

# Full 15,000-query MESSY STREETS benchmark on TXG
python3 scripts/bench_messy_streets.py --db data/txg_planet --threads 0 --report eval/txg_messy_streets_report.md
```
