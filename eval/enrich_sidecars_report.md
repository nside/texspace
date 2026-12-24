# Sidecars & Serverless `enrich` Benchmark (Timezone, TXGL Spatial Joins, GeoIP)

- **Coordinates evaluated:** 114 (34 curated border/DST/enclave/ocean edge cases + 80 global holdout points across 9 countries)

## 1. IANA Timezone (`tz.db` SQLite vs `tz.txg` Serverless)

| Metric | Result |
|---|---:|
| Curated edge-case TZID accuracy (`tz.db` SQLite) | **100.0%** (34/34) |
| Curated edge-case TZID accuracy (`tz.txg` TXG v2) | **100.0%** (34/34) |
| SQLite vs TXG v2 exact TZID parity (all 114 pts) | **100.0%** (114/114) |
| Python `zoneinfo` UTC/DST offset exact match (winter + summer) | **100.0%** (228/228) |
| SQLite `tz.db` internal latency p50 / p95 | **0.057 ms** / 0.477 ms |
| TXG `tz.txg` cold CLI latency p50 / p95 | **13.7 ms** / 38.0 ms |

## 2. Serverless `TXGL` Spatial Joins & Combined `enrich`

| Metric | Result |
|---|---:|
| `world_countries.txg` exact country match | **100.0%** (109/109) |
| `us_states.txg` exact US state/DC match | **100.0%** (27/27) |
| Open-ocean zero false polygon match | **100.0%** (5/5) |
| Spatial grid encodings (S2 + H3 + Geohash + Plus Code) | **100.0%** (114/114) |
| Combined `enrich` cold CLI latency p50 / p95 | **30.2 ms** / 48.8 ms |

## 3. Offline GeoIP (`geoip.db`)

| Metric | Result |
|---|---:|
| Public IPv4/IPv6 found | **100.0%** (15/15) |
| Public ASN populated | **100.0%** (15/15) |
| Fixed-country IP accuracy | **83.3%** (10/12) |
| Private/loopback bogon detection | **100.0%** (5/5) |
| Internal lookup latency p50 / p95 | **0.564 ms** / 0.947 ms |

GeoIP mismatches:
- `2001:4860:4860::8888`: expected US, got CA
- `196.216.2.1`: expected MU, got ZA
