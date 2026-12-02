# CLI, HTTP API & MCP Server Reference

---

## 1. CLI Subcommands (`texspace`)

Install via `cargo install texspace` or download pre-built binaries from [GitHub Releases](https://github.com/nside/texspace/releases).

### Serverless TXG Commands (Zero Local Index Required)

#### `texspace txg` — Query Local or Remote `.txg` Archives over HTTP Range
```bash
texspace txg --txg <PATH_OR_URL> --mode <MODE> [OPTIONS] [QUERY]
```
| Flag | Default | Description |
|---|---|---|
| `--txg <SPEC>` | required | Local directory, single `.txg` file, or `https://...` base URL (e.g. `https://shards.texspace.dev/txg/v2`). |
| `--mode <MODE>` | `search` | `search` \| `verify` \| `autocomplete` \| `reverse` \| `timezone` \| `layer` \| `enrich` \| `nearby`. |
| `--lat <F64>`, `--lon <F64>` | — | Target coordinate (`reverse`, `timezone`, `layer`, `enrich`, or coordinate `nearby`). |
| `--focus-lat`, `--focus-lon` | — | Soft proximity focus bias. |
| `--radius <METERS>` | `2000` | Radius in meters for `--mode nearby`. |
| `--category <STR>` | — | Category filter for `--mode nearby` (`station`, `warehouse`, `charger`, `park`, etc.). |
| `--layers <PATHS>` | — | Comma-separated or repeatable `TXGL` paths/URLs for `--mode layer` / `--mode enrich`. |
| `--overlays <PATHS>` | — | Comma-separated or repeatable `TXGO` overlay paths/URLs fused into `search`, `autocomplete`, `reverse`, `nearby`. |
| `--spatial` | `false` | Include S2/H3/Geohash/Plus Code encodings in `--mode enrich`. |
| `--geometry` | `false` | Include compact GeoJSON polygon geometry in `--mode layer` / `--mode enrich`. |
| `--no-reverse`, `--no-timezone` | `false` | Skip reverse or timezone lookup in `--mode enrich`. |
| `--limit <N>` | `5` | Max results returned. |
| `--json` | `false` | Emit raw pretty-printed JSON. |

#### `texspace pack-layer` — Pack GeoJSON Polygons into Static `TXGL`
```bash
texspace pack-layer -i zones.geojson --name delivery_zones --id-prop zone_id --simplify 0.0005 -o zones.txg
```

#### `texspace pack-overlay` — Pack CSV / TSV / GeoJSON Sites into Static `TXGO`
```bash
texspace pack-overlay -i stores.csv --name acme_stores --description "Global stores" -o stores.txg
```

#### `texspace pack-txg` / `pack-tz-txg` / `pack-wasm` / `pack-mobile`
```bash
texspace pack-txg --from data/global --out data/txg_v2 --jobs 8
texspace pack-tz-txg --from data/global/tz.db --out data/txg_v2/tz.txg
texspace pack-wasm --from data/global --id sf_city --name "San Francisco, CA" --bbox 37.70,-122.52,37.82,-122.35 -o sf_city.txw.zst
texspace pack-mobile metro --from data/global --id sf_bay --bbox 37.18,-122.55,38.05,-121.65 -o sf_bay.db
texspace pack-mobile world-base --from data/global -o world_base.db
```

### Data Management & Live Sync Commands

| Command | Purpose |
|---|---|
| `texspace pull --list` | List all available server shard presets (`us_ca`, `us`, `eu`, `apac`, `americas`, `planet`) and sizes. |
| `texspace pull <TARGET> -o <DIR> [--with-buildings] [--with-parcels] [--with-geoip] [--with-tz] [--with-all]` | Download pre-built SQLite shards & sidecars from Cloudflare R2 CDN. |
| `texspace pull --mobile <PACKS\|--near lat,lon> -o <DIR>` | Download compact mobile offline packs (`world_base`, `sf_city`, `london`, etc.). |
| `texspace update --db <DIR> [--check] [--prune-delta]` | Incremental SHA-256 diff upgrade + atomic shard swap. |
| `texspace sync-osm --db <DIR> --source minute\|hour\|day [--watch]` | Live OSM `.osc.gz` replication into `<db>/osm_delta.db`. |
| `texspace apply-osc --db <DIR> diff1.osc.gz ...` | Apply local `.osc` / `.osc.gz` changefiles offline. |
| `texspace audit --db <DIR> [--check]` | Verify shard integrity, entity counts, and data-hygiene assertions. |

### Local Engine Query & Build Commands

| Command | Example |
|---|---|
| `texspace query` | `texspace query --db data/global "2750 Middlefield Rd, Palo Alto, CA 94306" --profile delivery --compact` |
| `texspace structured` | `texspace structured --db data/global --housenumber 4865 --street "Mission St" --postalcode 94112` |
| `texspace reverse` | `texspace reverse --db data/global --lat 37.72047 --lon -122.43765 --limit 3` |
| `texspace autocomplete` | `texspace autocomplete --db data/global "4865 Miss" --focus-lat 37.72 --focus-lon -122.44` |
| `texspace nearby` | `texspace nearby --db data/global "hospitals within 3km of SFO"` |
| `texspace geoip` | `texspace geoip --db data/global 8.8.8.8 2606:4700:4700::1111 --json` |
| `texspace timezone` | `texspace timezone --db data/global --lat 37.7749 --lon -122.4194 --json` |
| `texspace batch` | `texspace batch --db data/global --input in.csv --output out.csv --threads 0` |
| `texspace serve` | `texspace serve --db data/global --port 4000 --osm-sync minute` |
| `texspace mcp` | `texspace mcp --db data/global` |
| `texspace build*` | `build`, `build-router`, `build-parcels`, `build-buildings`, `build-overlay`, `build-geoip`, `build-tz` |

---

## 2. HTTP REST API (`texspace serve`)

`texspace serve` exposes Pelias-compatible GeoJSON endpoints by default, plus `?format=compact` (~70% smaller JSON for APIs and AI agents), live OpenAPI 3.1 (`/openapi.json`), and agent discovery (`/llms.txt`).

### Endpoint Summary

| Method & Path | Description | Key Parameters |
|---|---|---|
| `GET /v1/search` | Freeform geocoding (addresses, APNs, intersections, POIs, coords) | `text`, `size`, `profile`, `focus.point.lat`, `focus.point.lon`, `focus.ip`, `boundary.rect.*`, `format=compact` |
| `GET \| POST /v1/search/structured` | Field-level geocoding with `field_conflicts` | `housenumber`, `street`, `unit`, `locality`, `region`, `postalcode`, `apn`, `address`, `profile`, `format` |
| `GET \| POST /v1/verify` | Address verification, deliverability, formatted lines & corrections | `text` (or JSON `{ "query": "..." }`), `focus.point.lat/lon`, `focus.ip` |
| `GET /v1/autocomplete` | Sub-5ms checkout typeahead with `highlights` & `components` | `text`, `size`, `focus.point.lat`, `focus.point.lon`, `focus.ip`, `format=compact` |
| `GET /v1/reverse` | 4-tier reverse geocoding (`Parcel -> Rooftop -> POI/Street -> Admin`) | `point.lat`, `point.lon`, `size`, `boundary.circle.radius`, `format=compact` |
| `GET \| POST /v1/nearby` | Relational proximity & directional search (`within 2km of`, `200m north of`) | `q`, `what`, `anchor`, `point.lat`, `point.lon`, `radius_m`, `direction`, `size`, `format=compact` |
| `POST /v1/batch` | Rayon-parallel bulk geocoding (up to 10,000 queries/request) | JSON `{ "queries": [...], "limit": 1, "profile": "balanced", "focus_ip": "auto" \| "off" \| "<ip>" }` |
| `GET /v1/geoip` | Sub-0.05ms offline IPv4/IPv6 + ASN + timezone lookup | `ip` (omit to geolocate request IP via `CF-Connecting-IP` / `X-Forwarded-For` / socket) |
| `POST /v1/geoip/batch` | Parallel bulk offline GeoIP | JSON `{ "ips": ["8.8.8.8", "1.1.1.1"] }` |
| `GET /v1/timezone` | Offline IANA timezone + DST + local time | `lat` & `lon` (or `point.lat`/`point.lon` or `location=lat,lon`), optional `timestamp` |
| `POST /v1/timezone/batch` | Parallel bulk offline timezone lookup | JSON `{ "points": [{ "lat": 37.77, "lon": -122.42 }] }` |
| `GET /v1/meta` | Active shards, entity/parcel counts, bounding boxes, reload telemetry | — |
| `GET /health` | Liveness & loaded shard health check | — |
| `GET /openapi.json` | Machine-readable OpenAPI 3.1 specification | — |
| `GET /llms.txt` | Concise agent discovery prompt | — |

### Ranking Profiles (`profile=`)

| Profile | Behavior |
|---|---|
| `balanced` *(default)* | Calibrated GBDT ranker balancing precision, coverage, and prominence. |
| `delivery` | Strongly prioritizes deliverable rooftop, parcel, and building pins; penalizes broad city/ZIP fallbacks. |
| `real_estate` | Boosts cadastral parcel polygons and APN/TMK matches. |
| `consumer` | Boosts popular landmarks, campuses, venues, and localities. |
| `emergency` | Prioritizes exact street intersections, addresses, and directional concordance. |

### Origin-IP Proximity Focus (`focus.ip`)

When `geoip.db` is loaded, `/v1/search`, `/v1/autocomplete`, and `/v1/nearby` bias results toward the caller's city automatically:
- Override per request with explicit `focus.point.lat` & `focus.point.lon`, `focus.ip=<ip>`, or `focus.ip=off`.
- Disable server-wide via `--no-ip-focus` / `--ip-focus false` / `TEXSPACE_IP_FOCUS=false`.

---

## 3. Model Context Protocol (MCP) Server (`texspace mcp`)

Run a zero-latency pure-Rust stdio JSON-RPC 2.0 MCP server (`protocolVersion: "2024-11-05"`) for Claude Desktop, Cursor, Windsurf, or Antigravity:

```json
{
  "mcpServers": {
    "texspace": {
      "command": "texspace",
      "args": ["mcp", "--db", "/path/to/texspace_data"]
    }
  }
}
```

### Exposed MCP Tools (9 Read-Only Tools)

| Tool | Description |
|---|---|
| `geocode_search` | Freeform addresses, APNs/TMKs, intersections, POIs, typos, conflicting cities (`query`, `limit`, `profile`, `focus_lat`, `focus_lon`) |
| `geocode_structured` | Fielded address lookup with `field_conflicts` (`housenumber`, `street`, `unit`, `locality`, `region`, `postalcode`, `apn`) |
| `geocode_reverse` | Reverse geocode `(lat, lon)` to parcel/rooftop/POI/street/admin |
| `geocode_autocomplete` | Partial address prefix completion with `highlights` and `components` |
| `geocode_nearby` | Natural-language relational & directional proximity (`"hospitals within 2km of SFO"`, `"200m north of Market and Castro"`) |
| `geocode_batch` | Parallel multi-address batch geocoding |
| `geocode_geoip` | Offline IPv4/IPv6 + ASN geolocation |
| `geocode_timezone` | Offline IANA timezone, UTC/DST offset, and local time |
| `index_info` | Inspect mounted shards, coverage bounding boxes, and entity/parcel counts |
