# `texspace` Mobile Offline SDKs (iOS & Android)

Embed planet-ready offline rooftop geocoding inside iOS and Android apps in **4.4 MB** of native Rust code (`libtexspace_ffi`) and **9.8 MB peak dirty memory** (`25.0 MB` RSS across 3 mounted packs) via memory-mapped SQLite packs.

## Hybrid Pack Architecture (OsmAnd / Organic Maps Model)

Instead of bundling 105 GB into an App Store binary, `texspace` mobile apps mount **1..N standalone SQLite packs** directly from a folder (`Documents/texspace_packs/`) with **zero `router.db` rebuild on device**:

1. **`world_base.db`** (**`31.7 MB` zstd download** / `91.7 MB` raw): All 253 countries, 3.4k regions, 41k counties, 53k+ populated cities/towns, 17,957 IATA airports, and iconic world landmarks—bundled or fetched once for worldwide offline search.
2. **16 Pre-Built Global Metro Packs (`5.1–43.6 MB` zstd download each):** Compact city/metro packs built with parity-aware chord-deviation rooftop thinning (`<= 15 m` max deviation, ~55–70% smaller than raw address tables) streamed live on demand from:
   **`https://shards.texspace.dev/mobile/latest.json`**

Calling `TexspaceEngine(path: packsDir)` or `TexspaceEngine(packs: [worldBaseURL, sfBayURL])` automatically mounts all downloaded packs in parallel (`multi_pack` mode)—local addresses resolve to exact rooftops in `1–5 ms`, while worldwide cities/airports/landmarks fall through seamlessly to `world_base.db` (`0.28–3.8 ms`).

### Live Mobile Pack Catalog (`v2026.11`)

Test any pack immediately from the CLI with `texspace pull --mobile --list` or `texspace pull --mobile world_base,sf_city -o data/mobile`:

| Pack ID | zstd Download | On Disk | Entities | Rooftops | Region |
|---|---:|---:|---:|---:|---|
| `world_base` | **31.7 MB** | 91.7 MB | 108,898 | — | Global Base Gazetteer (Countries, Regions, Counties, 53k+ Cities, IATA Airports & Landmarks) |
| `honolulu` | **5.1 MB** | 16.1 MB | 16,296 | 195,780 *(full)* | Oahu & Honolulu, US |
| `sf_city` | **5.2 MB** | 16.0 MB | 11,040 | 244,989 *(full)* | San Francisco City, US |
| `austin` | **9.4 MB** | 28.9 MB | 33,278 | 306,671 *(of 521k)* | Austin Metro, US |
| `seattle` | **10.5 MB** | 34.6 MB | 29,769 | 362,101 *(of 584k)* | Seattle & Puget Sound, US |
| `berlin` | **10.7 MB** | 33.7 MB | 33,726 | 351,150 *(of 1.33M)* | Berlin, DE |
| `amsterdam` | **11.1 MB** | 40.8 MB | 64,885 | 270,892 *(of 752k)* | Amsterdam & Randstad, NL |
| `miami` | **13.6 MB** | 46.8 MB | 44,274 | 406,871 *(of 908k)* | Greater Miami, US |
| `sydney` | **16.4 MB** | 48.5 MB | 57,595 | 561,992 *(of 1.06M)* | Greater Sydney, AU |
| `chicago` | **17.6 MB** | 59.3 MB | 58,753 | 571,978 *(of 3.03M)* | Greater Chicago, US |
| `toronto` | **18.2 MB** | 69.8 MB | 120,370 | 375,526 *(of 910k)* | Greater Toronto, CA |
| `tokyo` | **21.2 MB** | 86.4 MB | 105,685 | 392,504 *(of 500k)* | Greater Tokyo, JP |
| `paris` | **22.4 MB** | 68.0 MB | 87,776 | 608,585 *(of 1.96M)* | Greater Paris, FR |
| `nyc_metro` | **25.5 MB** | 82.7 MB | 97,281 | 707,284 *(of 3.09M)* | New York City Metro, US |
| `sf_bay` | **27.7 MB** | 86.8 MB | 119,367 | 775,648 *(of 1.72M)* | San Francisco Bay Area, US |
| `la_metro` | **35.7 MB** | 118.8 MB | 131,775 | 1,188,937 *(of 2.59M)* | Greater Los Angeles, US |
| `london` | **43.6 MB** | 189.8 MB | 333,484 | 288,708 *(of 672k + UK postcodes)* | Greater London, UK |

---

## iOS / macOS (Swift Package)

```swift
import Texspace

let manager = try TexspacePackManager(packsDirectory: packsDir)
let catalog = try await manager.fetchCatalog()

// After downloading `world_base` + e.g. `sf_bay` (SHA-256 verified):
let engine = try await manager.openInstalledEngine()
let hits = try engine.search("4865 Mission St Apt 4B, San Francisco", options: .init(limit: 3))
let rev = try engine.reverse(lat: 37.72047, lon: -122.43765)
```

Build the iOS device + simulator XCFramework:
```bash
rustup target add aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios
./mobile/ios/build_xcframework.sh
```

---

## Android (Kotlin + JNI)

```kotlin
import dev.texspace.*

val manager = TexspacePackManager(File(context.filesDir, "texspace_packs"))
val catalog = manager.fetchCatalog()

// Open all installed offline packs (`world_base.db` + metro `.db` files)
manager.openInstalledEngine().use { engine ->
    val resp = engine.search("10 Downing Street, London")
    val rev = engine.reverse(51.5034, -0.1276)
}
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
