# texspace

Offline spatial geocoding, address verification, reverse geocoding, GeoIP, and IANA timezone lookups in Python — backed by a native Rust + S2 + mmap `.txg` v4 engine (`libtexspace_ffi`).

- **529.8M global rooftops & 102.8M entities** across 128 static `.txg` v4 shards (`17.9 GB` full planet Deflate, or a single regional shard)
- **Zero external network calls** once local shards are present (`data/txg_planet_v4` or mobile packs)
- **Zero Python runtime dependencies** (uses standard library `ctypes` against the bundled `libtexspace_ffi`)

## Quickstart

```python
from texspace import TexspaceEngine

with TexspaceEngine("data/txg_planet_v4") as geo:
    res = geo.search("4865 Mission St, San Francisco 94112", limit=3)
    print(res["results"][0])

    rev = geo.reverse(37.72047, -122.43765, limit=1)
    print(rev["results"][0])

    tz = geo.timezone(37.72047, -122.43765)
    print(tz)
```

For full documentation, shard presets, CLI, HTTP API, DuckDB extension, and Browser WASM packs, see [texspace.dev](https://texspace.dev) and [github.com/nside/texspace](https://github.com/nside/texspace).
