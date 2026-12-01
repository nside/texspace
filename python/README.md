# texspace

Sub-2ms offline spatial geocoding, address verification, reverse geocoding, GeoIP, and IANA timezone lookups in Python — backed by a native Rust + S2 + mmap SQLite engine (`libtexspace_ffi`).

- **427M+ global rooftop & interpolated addresses** across 128 S2 planet shards (`1.1 MB` per city pack to `~75 GB` full planet)
- **Zero external network calls** once local shards are pulled (`texspace pull us_ca --with-geoip --with-tz`)
- **Zero Python runtime dependencies** (uses standard library `ctypes` against the bundled `libtexspace_ffi`)

## Quickstart

```python
from texspace import TexspaceEngine

with TexspaceEngine("/path/to/texspace_shards") as geo:
    res = geo.search("4865 Mission St, San Francisco 94112", limit=3)
    print(res["results"][0])

    rev = geo.reverse(37.72047, -122.43765, limit=1)
    print(rev["results"][0])

    tz = geo.timezone(37.72047, -122.43765)
    print(tz)
```

For full documentation, shard presets, CLI, HTTP API, DuckDB extension, and Browser WASM packs, see [texspace.dev](https://texspace.dev) and [github.com/nside/texspace](https://github.com/nside/texspace).
