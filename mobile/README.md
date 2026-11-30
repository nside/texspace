# `texspace` Mobile Offline SDKs (iOS & Android)

Embed planet-ready offline rooftop geocoding inside iOS and Android apps in **4.5 MB** of native Rust code (`libtexspace_ffi`, with built-in pure-Rust zstd) and **9.8 MB peak dirty memory** (`25.0 MB` RSS across 3 mounted packs) via memory-mapped SQLite packs.

## Hybrid Pack Architecture (OsmAnd / Organic Maps Model)

Instead of bundling 105 GB into an App Store binary, `texspace` mobile apps mount **1..N standalone SQLite packs** directly from a folder (`Documents/texspace_packs/`) with **zero `router.db` rebuild on device**:

1. **`world_base.db`** (**`31.7 MB` zstd download** / `91.7 MB` raw): All 253 countries, 3.4k regions, 41k counties, 53k+ populated cities/towns, 17,957 IATA airports, and iconic world landmarks—bundled or fetched once for worldwide offline search.
2. **50 Pre-Built Global Metro Packs (`3.5–57.0 MB` zstd download each):** Compact city/metro packs built with parity-aware chord-deviation rooftop thinning (`<= 15 m` max deviation, ~55–70% smaller than raw address tables) streamed live on demand from:
   **`https://shards.texspace.dev/mobile/latest.json`**

Calling `TexspaceEngine(path: packsDir)` or `TexspaceEngine(packs: [worldBaseURL, sfBayURL])` automatically mounts all downloaded packs in parallel (`multi_pack` mode)—local addresses resolve to exact rooftops in `1–5 ms`, while worldwide cities/airports/landmarks fall through seamlessly to `world_base.db` (`0.28–3.8 ms`).

### Live Mobile Pack Catalog (`v2026.11` — 51 Packs)

Test any pack immediately from the CLI with `texspace pull --mobile --list` or `texspace pull --mobile world_base,sf_city -o data/mobile`:

| Pack ID | zstd Download | On Disk | Entities | Rooftops | Region |
|---|---:|---:|---:|---:|---|
| `world_base` | **31.7 MB** | 91.7 MB | 108,898 | — | Global Base Gazetteer (All Countries, Regions, Counties, 53k+ Cities, IATA Airports & Iconic Landmarks) |
| `sf_bay` | **27.7 MB** | 86.8 MB | 119,367 | 775,648 | San Francisco Bay Area, US |
| `sf_city` | **5.2 MB** | 16.0 MB | 11,040 | 244,989 | San Francisco City, US |
| `nyc_metro` | **25.5 MB** | 82.7 MB | 97,281 | 707,284 | New York City Metro, US |
| `la_metro` | **35.7 MB** | 118.8 MB | 131,775 | 1,188,937 | Greater Los Angeles, US |
| `chicago` | **17.6 MB** | 59.3 MB | 58,753 | 571,978 | Greater Chicago, US |
| `seattle` | **10.5 MB** | 34.6 MB | 29,769 | 362,101 | Seattle & Puget Sound, US |
| `austin` | **9.4 MB** | 28.9 MB | 33,278 | 306,671 | Austin Metro, US |
| `miami` | **13.6 MB** | 46.8 MB | 44,274 | 406,871 | Greater Miami, US |
| `honolulu` | **5.1 MB** | 16.1 MB | 16,296 | 195,780 | Oahu & Honolulu, US |
| `boston` | **11.5 MB** | 34.5 MB | 47,062 | 315,028 | Greater Boston, US |
| `dc_metro` | **14.5 MB** | 46.0 MB | 52,212 | 419,397 | Washington, D.C. Metro, US |
| `philadelphia` | **10.1 MB** | 32.3 MB | 44,462 | 193,761 | Greater Philadelphia, US |
| `atlanta` | **11.5 MB** | 34.4 MB | 49,833 | 190,248 | Metro Atlanta, US |
| `dallas_ftw` | **25.2 MB** | 79.1 MB | 99,029 | 771,773 | Dallas-Fort Worth, US |
| `houston` | **22.5 MB** | 71.8 MB | 84,636 | 713,833 | Greater Houston, US |
| `denver` | **11.2 MB** | 35.4 MB | 33,308 | 343,629 | Denver Metro, US |
| `phoenix` | **15.3 MB** | 50.7 MB | 41,286 | 479,422 | Greater Phoenix, US |
| `san_diego` | **9.7 MB** | 30.2 MB | 37,980 | 282,540 | San Diego Metro, US |
| `portland` | **10.7 MB** | 34.3 MB | 32,156 | 336,963 | Portland Metro, US |
| `minneapolis` | **10.0 MB** | 33.7 MB | 33,140 | 315,992 | Minneapolis-St. Paul, US |
| `toronto` | **18.2 MB** | 69.8 MB | 120,370 | 375,526 | Greater Toronto, CA |
| `vancouver` | **10.6 MB** | 40.6 MB | 71,811 | 192,048 | Metro Vancouver, CA |
| `montreal` | **16.6 MB** | 67.4 MB | 107,103 | 412,475 | Greater Montreal, CA |
| `london` | **43.6 MB** | 189.8 MB | 333,484 | 288,708 | Greater London, UK |
| `paris` | **22.4 MB** | 68.0 MB | 87,776 | 608,585 | Greater Paris, FR |
| `berlin` | **10.7 MB** | 33.7 MB | 33,726 | 351,150 | Berlin, DE |
| `amsterdam` | **11.1 MB** | 40.8 MB | 64,885 | 270,892 | Amsterdam & Randstad, NL |
| `munich` | **3.5 MB** | 11.9 MB | 18,863 | 0 | Greater Munich, DE |
| `madrid` | **10.0 MB** | 30.5 MB | 48,506 | 188,406 | Greater Madrid, ES |
| `barcelona` | **8.2 MB** | 25.5 MB | 41,141 | 168,315 | Barcelona Metro, ES |
| `rome` | **7.6 MB** | 22.3 MB | 36,174 | 135,964 | Rome Metro, IT |
| `milan` | **4.9 MB** | 15.3 MB | 27,006 | 35,349 | Greater Milan, IT |
| `zurich` | **4.9 MB** | 15.2 MB | 15,627 | 149,116 | Zurich Metro, CH |
| `vienna` | **5.4 MB** | 16.8 MB | 20,539 | 123,002 | Vienna Metro, AT |
| `dublin` | **4.5 MB** | 13.2 MB | 20,523 | 90,666 | Greater Dublin, IE |
| `stockholm` | **4.0 MB** | 15.9 MB | 22,645 | 0 | Greater Stockholm, SE |
| `warsaw` | **7.1 MB** | 23.3 MB | 28,618 | 184,159 | Warsaw Metro, PL |
| `tokyo` | **21.2 MB** | 86.4 MB | 105,685 | 392,504 | Greater Tokyo, JP |
| `osaka` | **21.4 MB** | 88.4 MB | 108,075 | 468,797 | Osaka-Kobe-Kyoto, JP |
| `seoul` | **13.0 MB** | 47.8 MB | 54,971 | 105,936 | Seoul Capital Area, KR |
| `taipei` | **7.5 MB** | 24.4 MB | 45,482 | 2,213 | Greater Taipei, TW |
| `hong_kong` | **6.7 MB** | 21.3 MB | 25,410 | 148,388 | Hong Kong SAR |
| `singapore` | **15.8 MB** | 124.4 MB | 144,141 | 134,638 | Singapore |
| `sydney` | **16.4 MB** | 48.5 MB | 57,595 | 561,992 | Greater Sydney, AU |
| `melbourne` | **19.9 MB** | 61.0 MB | 69,881 | 684,741 | Greater Melbourne, AU |
| `auckland` | **7.6 MB** | 21.4 MB | 18,342 | 364,018 | Auckland, NZ |
| `mexico_city` | **29.3 MB** | 94.6 MB | 119,974 | 841,594 | Mexico City Metro, MX |
| `sao_paulo` | **57.0 MB** | 233.1 MB | 236,222 | 1,888,769 | Greater Sao Paulo, BR |
| `buenos_aires` | **6.5 MB** | 23.2 MB | 33,147 | 0 | Greater Buenos Aires, AR |
| `dubai` | **31.0 MB** | 292.5 MB | 181,236 | 0 | Dubai & Sharjah, AE |

## iOS / macOS (Swift Package — Smart Geo-Download + Built-in Zstd)

Zero third-party dependencies (`libtexspace_ffi` ships a built-in pure-Rust `ruzstd` unpacker). Pass the device's current GPS coordinate (or a `CLLocation`) to automatically download only the pack covering the user's geo, skip already-current packs, auto-upgrade on new monthly releases, and LRU-evict old cities:

```swift
import Texspace

let manager = try TexspacePackManager(packsDirectory: packsDir)

// Option 1: 1-line smart download + open engine from GPS / CLLocation
// (Downloads sf_bay 27.7 MB + world_base 31.7 MB, or set .preferCompact + includeWorldBase: false for just 5.2 MB sf_city!)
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
// plan.matchedMetro?.name == "San Francisco Bay Area, US", plan.totalDownloadBytes == 27_700_000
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
        strategy = PackSelectionStrategy.PREFER_METRO, // or PREFER_COMPACT (e.g. 5.2 MB sf_city)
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
texspace pull --mobile --near 37.7749,-122.4194 --compact-geo --no-world-base -o data/mobile  # 5.2 MB only!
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
# Custom city/metro bbox pack (compact parity-aware rooftops, ~5-35 MB zstd)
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
