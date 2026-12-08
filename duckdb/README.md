# texspace DuckDB Extension

Native DuckDB C-API loadable extension (`texspace.duckdb_extension`) for vectorized, multi-threaded offline geocoding, reverse geocoding, GeoIP, and IANA timezone lookups directly in SQL.

- **Zero external services or API fees:** runs in-process over mmap `.txg` v4 archives (`data/txg_planet_v4` or any single regional `.txg` shard / mobile pack).
- **Vectorized + Rayon-parallel:** geocodes entire 2,048-row DuckDB chunks across all CPU cores while caching open mmap index handles across queries.
- **Stable DuckDB C Extension ABI (`v1.2.0`):** compatible with DuckDB 1.2 through 1.5+ with zero C++ or `libduckdb` linking.

## Build

```bash
python3 duckdb/build.py
# -> target/release/texspace.duckdb_extension
```

## SQL Usage

Start DuckDB with `-unsigned` (or `config={'allow_unsigned_extensions': 'true'}` in Python):

```sql
LOAD 'target/release/texspace.duckdb_extension';

-- Vectorized batch geocoding returning a native DuckDB STRUCT
SELECT
  id,
  address,
  g.label,
  g.lat,
  g.lon,
  g.match_level,
  g.confidence,
  g.unit,
  g.apn
FROM (
  SELECT id, address, texspace_geocode('data/txg_planet_v4', address) AS g
  FROM read_csv('customers.csv')
);

-- Reverse geocoding, offline GeoIP, and IANA timezone (compact JSON)
SELECT texspace_reverse('data/txg_planet_v4', 48.8566, 2.3522);
SELECT texspace_geoip('data/txg_planet_v4', '8.8.8.8');
SELECT texspace_timezone('data/txg_planet_v4', 35.6762, 139.6503);
```

## Exported SQL Functions

| Function | Return Type | Description |
|---|---|---|
| `texspace_geocode(db_path, query)` | `STRUCT(label, lat, lon, match_level, confidence, housenumber, unit, apn)` | Vectorized Rayon top-1 forward geocoding |
| `texspace_geocode_json(db_path, query)` | `VARCHAR` (JSON) | Compact JSON search response (top-3 + conflict diagnostics) |
| `texspace_reverse(db_path, lat, lon)` | `VARCHAR` (JSON) | Offline reverse geocoding (parcel PIP -> rooftop -> street -> admin) |
| `texspace_geoip(db_path, ip)` | `VARCHAR` (JSON) | Offline IPv4/IPv6 geolocation + BGP ASN + IANA timezone |
| `texspace_timezone(db_path, lat, lon)` | `VARCHAR` (JSON) | Offline IANA timezone + UTC/DST offset + local RFC 3339 time |
| `texspace_version()` | `VARCHAR` | Extension / engine version string |
