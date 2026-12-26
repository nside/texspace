# `texspace` Mobile Offline SDKs (iOS & Android)

Embed planet-ready offline rooftop geocoding inside iOS and Android apps in **4.5 MB** of native Rust code (`libtexspace_ffi`, with built-in pure-Rust zstd) and **9.8 MB peak dirty memory** (`25.0 MB` RSS across 3 mounted packs) via memory-mapped SQLite packs.

## Hybrid Pack Architecture (OsmAnd / Organic Maps Model)

Instead of bundling 105 GB into an App Store binary, `texspace` mobile apps mount **1..N standalone SQLite packs** directly from a folder (`Documents/texspace_packs/`) with **zero `router.db` rebuild on device**:

1. **`world_base.db`** (**`20.5 MB` zstd download** / `62.1 MB` raw): All 253 countries, 3.4k regions, 41k counties, 53k+ populated cities/towns, 17,957 IATA airports, and iconic world landmarks—bundled or fetched once for worldwide offline search.
2. **50 Pre-Built Global Metro Packs (`4.2–54.9 MB` zstd download each):** Compact city/metro packs built with parity-aware chord-deviation rooftop thinning (`<= 15 m` max deviation, ~55–70% smaller than raw address tables) streamed live on demand from:
   **`https://shards.texspace.dev/mobile/latest.json`**

Calling `TexspaceEngine(path: packsDir)` or `TexspaceEngine(packs: [worldBaseURL, sfBayURL])` automatically mounts all downloaded packs in parallel (`multi_pack` mode)—local addresses resolve to exact rooftops in `1–5 ms`, while worldwide cities/airports/landmarks fall through seamlessly to `world_base.db` (`0.28–3.8 ms`).

### Live Mobile Pack Catalog (`v2026.12` — 51 Packs)

Test any pack immediately from the CLI with `texspace pull --mobile --list` or `texspace pull --mobile world_base,sf_city -o data/mobile`:

| Pack ID | zstd Download | On Disk | Entities | Rooftops | Region |
|---|---:|---:|---:|---:|---|
| `world_base` | **20.5 MB** | 62.1 MB | 80,328 | — | Global Base Gazetteer (All Countries, Regions, Counties, 53k+ Cities, IATA Airports & Iconic Landmarks) |
| `sf_bay` | **26.0 MB** | 82.2 MB | 118,857 | 775,690 | San Francisco Bay Area, US |
| `sf_city` | **4.2 MB** | 15.1 MB | 10,944 | 244,720 | San Francisco City, US |
| `nyc_metro` | **24.5 MB** | 79.3 MB | 97,172 | 735,335 | New York City Metro, US |
| `la_metro` | **33.9 MB** | 112.8 MB | 131,341 | 1,189,006 | Greater Los Angeles, US |
| `chicago` | **16.7 MB** | 56.1 MB | 58,554 | 571,962 | Greater Chicago, US |
| `seattle` | **10.0 MB** | 32.9 MB | 29,691 | 362,119 | Seattle & Puget Sound, US |
| `austin` | **9.0 MB** | 27.5 MB | 33,256 | 306,692 | Austin Metro, US |
| `miami` | **13.0 MB** | 44.7 MB | 44,705 | 407,083 | Greater Miami, US |
| `honolulu` | **4.9 MB** | 15.3 MB | 16,276 | 195,780 | Oahu & Honolulu, US |
| `boston` | **10.8 MB** | 32.5 MB | 46,652 | 315,311 | Greater Boston, US |
| `dc_metro` | **13.7 MB** | 43.1 MB | 51,731 | 419,386 | Washington, D.C. Metro, US |
| `philadelphia` | **11.4 MB** | 35.9 MB | 44,607 | 347,358 | Greater Philadelphia, US |
| `atlanta` | **12.0 MB** | 35.9 MB | 50,205 | 273,222 | Metro Atlanta, US |
| `dallas_ftw` | **24.0 MB** | 75.4 MB | 98,963 | 772,025 | Dallas-Fort Worth, US |
| `houston` | **21.4 MB** | 68.4 MB | 84,587 | 713,866 | Greater Houston, US |
| `denver` | **10.6 MB** | 33.7 MB | 33,239 | 344,605 | Denver Metro, US |
| `phoenix` | **14.5 MB** | 48.2 MB | 41,173 | 479,485 | Greater Phoenix, US |
| `san_diego` | **9.2 MB** | 28.7 MB | 37,948 | 282,601 | San Diego Metro, US |
| `portland` | **10.1 MB** | 32.6 MB | 32,041 | 336,975 | Portland Metro, US |
| `minneapolis` | **9.8 MB** | 32.8 MB | 33,411 | 334,874 | Minneapolis-St. Paul, US |
| `toronto` | **20.2 MB** | 73.5 MB | 122,414 | 583,160 | Greater Toronto, CA |
| `vancouver` | **10.6 MB** | 40.0 MB | 72,093 | 230,632 | Metro Vancouver, CA |
| `montreal` | **17.2 MB** | 67.6 MB | 109,186 | 501,530 | Greater Montreal, CA |
| `london` | **47.7 MB** | 212.5 MB | 341,356 | 1,014,070 | Greater London, UK |
| `paris` | **21.4 MB** | 64.8 MB | 88,033 | 608,658 | Greater Paris, FR |
| `berlin` | **10.3 MB** | 32.1 MB | 34,078 | 351,128 | Berlin, DE |
| `amsterdam` | **10.6 MB** | 38.9 MB | 65,073 | 270,923 | Amsterdam & Randstad, NL |
| `munich` | **5.7 MB** | 17.6 MB | 19,664 | 168,498 | Greater Munich, DE |
| `madrid` | **9.5 MB** | 29.1 MB | 48,690 | 188,455 | Greater Madrid, ES |
| `barcelona` | **7.8 MB** | 24.3 MB | 41,325 | 168,422 | Barcelona Metro, ES |
| `rome` | **7.3 MB** | 21.3 MB | 36,935 | 135,969 | Rome Metro, IT |
| `milan` | **4.7 MB** | 14.7 MB | 27,365 | 35,349 | Greater Milan, IT |
| `zurich` | **4.7 MB** | 14.6 MB | 15,750 | 149,123 | Zurich Metro, CH |
| `vienna` | **5.3 MB** | 16.5 MB | 20,684 | 140,029 | Vienna Metro, AT |
| `dublin` | **4.8 MB** | 14.3 MB | 23,700 | 92,621 | Greater Dublin, IE |
| `stockholm` | **5.2 MB** | 18.6 MB | 23,082 | 94,716 | Greater Stockholm, SE |
| `warsaw` | **6.7 MB** | 22.2 MB | 28,683 | 184,112 | Warsaw Metro, PL |
| `tokyo` | **31.2 MB** | 135.2 MB | 105,510 | 392,504 | Greater Tokyo, JP |
| `osaka` | **29.6 MB** | 129.5 MB | 103,749 | 472,419 | Osaka-Kobe-Kyoto, JP |
| `seoul` | **17.0 MB** | 70.6 MB | 56,957 | 106,026 | Seoul Capital Area, KR |
| `taipei` | **19.2 MB** | 72.7 MB | 56,326 | 288,469 | Greater Taipei, TW |
| `hong_kong` | **9.8 MB** | 33.2 MB | 27,370 | 184,598 | Hong Kong SAR |
| `singapore` | **15.3 MB** | 119.3 MB | 145,327 | 140,052 | Singapore |
| `sydney` | **17.0 MB** | 50.3 MB | 61,673 | 636,375 | Greater Sydney, AU |
| `melbourne` | **21.3 MB** | 65.1 MB | 77,647 | 803,984 | Greater Melbourne, AU |
| `auckland` | **7.3 MB** | 20.4 MB | 18,367 | 364,018 | Auckland, NZ |
| `mexico_city` | **28.0 MB** | 90.3 MB | 120,305 | 841,936 | Mexico City Metro, MX |
| `sao_paulo` | **54.9 MB** | 225.3 MB | 236,844 | 1,943,989 | Greater Sao Paulo, BR |
| `buenos_aires` | **6.2 MB** | 22.2 MB | 33,274 | 0 | Greater Buenos Aires, AR |
| `dubai` | **29.8 MB** | 279.7 MB | 182,452 | 12,869 | Dubai & Sharjah, AE |

## iOS / macOS (Swift Package — Smart Geo-Download + Built-in Zstd)

Zero third-party dependencies (`libtexspace_ffi` ships a built-in pure-Rust `ruzstd` unpacker). Pass the device's current GPS coordinate (or a `CLLocation`) to automatically download only the pack covering the user's geo, skip already-current packs, auto-upgrade on new monthly releases, and LRU-evict old cities:

```swift
import Texspace

let manager = try TexspacePackManager(packsDirectory: packsDir)

// Option 1: 1-line smart download + open engine from GPS / CLLocation
// (Downloads sf_bay 26.0 MB + world_base 20.5 MB, or set .preferCompact + includeWorldBase: false for just 4.2 MB sf_city!)
let (engine, result) = try await manager.ensureEngine(
    forLat: 37.7749,
    lon: -122.4194,
    policy: .init(strategy: .preferMetro, includeWorldBase: true, maxInstalledMetros: 2)
)
let hits = try engine.search("4865 Mission St Apt 4B, San Francisco", options: .init(limit: 3))
let rev  = try engine.reverse(lat: 37.72047, lon: -122.43765)

// Option 2: Preview download size first (e.g., for cellular confirmation UI)
let catalog = try await manager.fetchCatalog()
let plan    = await manager.planSmartDownload(forLat: 37.7749, lon: -122.4194, catalog: catalog)
// plan.matchedMetro?.name == "San Francisco Bay Area, US", plan.totalDownloadBytes == 26_000_000
if !plan.isUpToDate {
    _ = try await manager.executeSmartDownload(plan)
}
```

Build the iOS device + simulator + macOS universal XCFramework:
```bash
rustup target add aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios aarch64-apple-darwin x86_64-apple-darwin
./mobile/ios/build_xcframework.sh
```

---

## Android (Kotlin + JNI — Smart Geo-Download + Built-in Zstd)

```kotlin
import dev.texspace.*

val manager = TexspacePackManager(File(context.filesDir, "texspace_packs"))

// Option 1: 1-line smart geo-download + open engine (zero external zstd dep!)
val (engine, result) = manager.ensureEngine(
    lat = location.latitude,
    lon = location.longitude,
    policy = SmartDownloadPolicy(
        strategy = PackSelectionStrategy.PREFER_METRO, // or PREFER_COMPACT (e.g. 4.2 MB sf_city)
        includeWorldBase = true,
        maxInstalledMetros = 2 // LRU eviction when user travels to new geos
    )
)
engine.use { geo ->
    val resp = geo.search("221B Baker St, London")
    val rev  = geo.reverse(51.52376, -0.15847)
}
```

Or test the exact same smart geo-resolver from the CLI:
```bash
# Auto-detect the pack covering a coordinate (or preview with --dry-run)
texspace pull --mobile --near 37.7749,-122.4194 -o data/mobile
texspace pull --mobile --near 37.7749,-122.4194 --compact-geo --no-world-base -o data/mobile  # 4.2 MB only!
```

Build native `.so` libraries (`arm64-v8a`, `armeabi-v7a`, `x86_64`):
```bash
cargo install cargo-ndk
rustup target add aarch64-linux-android armv7-linux-androideabi x86_64-linux-android
./mobile/android/build_android_libs.sh
```

---

## Building Custom Mobile Packs Yourself

Extract any custom city/metro bounding box directly from existing `texspace` shards in seconds (zero raw PBF/Parquet re-ingestion):

```bash
# Custom city/metro bbox pack (compact parity-aware rooftops, ~4.2-54.9 MB zstd)
texspace pack-mobile metro \
  --from data/global \
  --id sf_bay \
  --bbox 37.20,-122.60,38.05,-121.70 \
  --address-mode compact \
  --out mobile_packs/sf_bay.db

# Global base gazetteer (all countries, regions, cities, IATA airports, landmarks)
texspace pack-mobile world-base \
  --from data/global \
  --out mobile_packs/world_base.db
```
