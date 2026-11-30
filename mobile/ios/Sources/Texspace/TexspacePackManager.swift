import Foundation
import CryptoKit
import CTexspace
#if canImport(CoreLocation)
import CoreLocation
#endif

public struct MobilePackInfo: Codable, Identifiable, Sendable, Equatable {
    public let id: String
    public let name: String
    public let kind: String
    public let path: String
    public let sha256: String
    public let rawBytes: UInt64
    public let compressedBytes: UInt64
    public let entities: Int
    public let addresses: Int
    public let bbox: [Double] // [min_lat, min_lon, max_lat, max_lon]

    enum CodingKeys: String, CodingKey {
        case id, name, kind, path, sha256, entities, addresses, bbox
        case rawBytes = "raw_bytes"
        case compressedBytes = "compressed_bytes"
    }

    public var isWorldBase: Bool {
        kind == "mobile_world_base" || id == "world_base"
    }

    /// Approximate bounding-box area in square degrees (used to distinguish city vs. metro packs).
    public var bboxAreaDeg2: Double {
        guard bbox.count == 4 else { return .infinity }
        return max(0.0, bbox[2] - bbox[0]) * max(0.0, bbox[3] - bbox[1])
    }

    /// True if `(lat, lon)` falls inside this pack's WGS84 bounding box.
    public func contains(lat: Double, lon: Double) -> Bool {
        guard bbox.count == 4 else { return false }
        return lat >= bbox[0] && lat <= bbox[2] && lon >= bbox[1] && lon <= bbox[3]
    }

    /// Great-circle distance in kilometers from `(lat, lon)` to the nearest point on this pack's
    /// bounding box (`0.0` when inside the bounding box).
    public func distanceKm(toLat lat: Double, lon: Double) -> Double {
        guard bbox.count == 4 else { return .infinity }
        if contains(lat: lat, lon: lon) { return 0.0 }
        let clampedLat = min(max(lat, bbox[0]), bbox[2])
        let clampedLon = min(max(lon, bbox[1]), bbox[3])
        return Self.haversineKm(lat1: lat, lon1: lon, lat2: clampedLat, lon2: clampedLon)
    }

    internal static func haversineKm(lat1: Double, lon1: Double, lat2: Double, lon2: Double) -> Double {
        let r = 6371.0088
        let dLat = (lat2 - lat1) * .pi / 180.0
        let dLon = (lon2 - lon1) * .pi / 180.0
        let a = sin(dLat / 2.0) * sin(dLat / 2.0)
            + cos(lat1 * .pi / 180.0) * cos(lat2 * .pi / 180.0) * sin(dLon / 2.0) * sin(dLon / 2.0)
        return 2.0 * r * asin(min(1.0, sqrt(a)))
    }
}

public struct MobileCatalog: Codable, Sendable {
    public let release: String
    public let baseURL: String
    public let packs: [MobilePackInfo]

    enum CodingKeys: String, CodingKey {
        case release, packs
        case baseURL = "base_url"
    }
}

/// Controls pack choice when overlapping packs cover the user's location (e.g., `sf_city` vs. `sf_bay`).
public enum PackSelectionStrategy: String, Codable, Sendable {
    /// Prefer the broader metro pack covering the user's geo (recommended for delivery/navigation apps).
    case preferMetro
    /// Prefer the smallest compressed download covering the user's geo (ideal for cellular/storage budgets).
    case preferCompact
}

public enum SmartCoverage: String, Codable, Sendable {
    /// User's geo is covered by a full rooftop city/metro pack.
    case rooftopMetro
    /// User's geo is outside pre-built metro packs; covered by `world_base.db` global gazetteer.
    case worldBaseOnly
}

/// Policy configuring geo-constrained smart pack resolution, auto-upgrades, and LRU storage caps.
public struct SmartDownloadPolicy: Sendable {
    public var strategy: PackSelectionStrategy
    /// Also ensure `world_base.db` (31.7 MB) is installed for worldwide city/airport fallback.
    /// Set to `false` for hyper-local single-city apps (e.g., 5.2 MB total for San Francisco City).
    public var includeWorldBase: Bool
    /// Maximum distance (km) outside a metro bounding box to still auto-select that bordering metro.
    public var borderMarginKm: Double
    /// Optional LRU cap on installed metro packs (never evicts `world_base`). Set `nil` for unlimited.
    public var maxInstalledMetros: Int?
    /// Re-download an installed pack if the remote catalog publishes a newer SHA-256 checksum.
    public var allowAutoUpgrade: Bool

    public init(
        strategy: PackSelectionStrategy = .preferMetro,
        includeWorldBase: Bool = true,
        borderMarginKm: Double = 25.0,
        maxInstalledMetros: Int? = 2,
        allowAutoUpgrade: Bool = true
    ) {
        self.strategy = strategy
        self.includeWorldBase = includeWorldBase
        self.borderMarginKm = borderMarginKm
        self.maxInstalledMetros = maxInstalledMetros
        self.allowAutoUpgrade = allowAutoUpgrade
    }
}

/// Preview of what `ensurePacks` will download, keep, or evict for a given GPS coordinate.
/// Useful for prompting the user before downloading over cellular.
public struct SmartDownloadPlan: Sendable {
    public let catalogRelease: String
    public let baseURL: String
    public let lat: Double
    public let lon: Double
    public let coverage: SmartCoverage
    public let matchedMetro: MobilePackInfo?
    public let nearestMetro: MobilePackInfo?
    public let nearestMetroDistanceKm: Double?
    public let packsToDownload: [MobilePackInfo]
    public let alreadyInstalled: [MobilePackInfo]
    public let packsToEvict: [String]

    public var totalDownloadBytes: UInt64 {
        packsToDownload.reduce(0) { $0 + $1.compressedBytes }
    }

    public var totalDiskBytes: UInt64 {
        packsToDownload.reduce(0) { $0 + $1.rawBytes }
    }

    public var isUpToDate: Bool {
        packsToDownload.isEmpty && packsToEvict.isEmpty
    }
}

public struct SmartDownloadResult: Sendable {
    public let plan: SmartDownloadPlan
    public let downloadedPackIDs: [String]
    public let skippedPackIDs: [String]
    public let evictedPackIDs: [String]
    public let activePackURLs: [URL]
    public let usedOfflineCache: Bool
}

public struct PackDownloadProgress: Sendable {
    public let packID: String
    public let packName: String
    public let packIndex: Int
    public let totalPacks: Int
    public let phase: String // "downloading" | "verifying" | "decompressing" | "installed"
}

private struct InstalledPackRecord: Codable {
    var id: String
    var sha256: String
    var release: String
    var installedAt: TimeInterval
    var lastUsedAt: TimeInterval
}

private struct InstalledStateFile: Codable {
    var packs: [String: InstalledPackRecord]
}

public enum PackManagerError: Error, LocalizedError {
    case invalidURL(String)
    case httpStatus(Int)
    case sha256Mismatch(expected: String, actual: String)
    case decompressionFailed(code: Int32)
    case noPacksAvailable

    public var errorDescription: String? {
        switch self {
        case .invalidURL(let s): return "Invalid pack URL: \(s)"
        case .httpStatus(let c): return "Unexpected HTTP status \(c)"
        case .sha256Mismatch(let e, let a): return "SHA-256 mismatch (expected \(e), got \(a))"
        case .decompressionFailed(let rc): return "Built-in zstd decompression failed with code \(rc)"
        case .noPacksAvailable: return "No offline packs matched or installed for this region"
        }
    }
}

/// Manages on-demand and geo-aware offline mobile packs (`world_base.db` + regional metro packs)
/// streamed from `https://shards.texspace.dev/mobile/latest.json` with SHA-256 verification,
/// built-in pure-Rust zstd decompression (zero third-party deps), and optional LRU storage caps.
public actor TexspacePackManager {
    public static let defaultManifestURL = URL(string: "https://shards.texspace.dev/mobile/latest.json")!

    public let packsDirectory: URL
    public let manifestURL: URL
    private let session: URLSession
    private let stateFileURL: URL
    private let catalogCacheURL: URL

    public init(
        packsDirectory: URL,
        manifestURL: URL = TexspacePackManager.defaultManifestURL,
        session: URLSession = .shared
    ) throws {
        self.packsDirectory = packsDirectory
        self.manifestURL = manifestURL
        self.session = session
        self.stateFileURL = packsDirectory.appendingPathComponent(".texspace_installed.json")
        self.catalogCacheURL = packsDirectory.appendingPathComponent(".texspace_catalog_cache.json")
        try FileManager.default.createDirectory(at: packsDirectory, withIntermediateDirectories: true)
    }

    /// Fetch the remote mobile pack catalog (`world_base` + metro packs with SHA-256 & sizes)
    /// and cache it locally for offline fallback.
    public func fetchCatalog() async throws -> MobileCatalog {
        let (data, resp) = try await session.data(from: manifestURL)
        if let http = resp as? HTTPURLResponse, !(200..<300).contains(http.statusCode) {
            throw PackManagerError.httpStatus(http.statusCode)
        }
        let catalog = try JSONDecoder().decode(MobileCatalog.self, from: data)
        try? data.write(to: catalogCacheURL, options: .atomic)
        return catalog
    }

    /// Load the last cached catalog from disk (returns `nil` if never fetched).
    public func cachedCatalog() -> MobileCatalog? {
        guard let data = try? Data(contentsOf: catalogCacheURL) else { return nil }
        return try? JSONDecoder().decode(MobileCatalog.self, from: data)
    }

    /// List currently installed `.db` pack files on device.
    public func installedPackURLs() -> [URL] {
        let fm = FileManager.default
        let items = (try? fm.contentsOfDirectory(at: packsDirectory, includingPropertiesForKeys: nil)) ?? []
        return items
            .filter { $0.pathExtension == "db" }
            .sorted { $0.lastPathComponent < $1.lastPathComponent }
    }

    /// Built-in pure-Rust zstd decompressor powered by `libtexspace_ffi` (zero third-party deps).
    public static let builtInZstdDecompress: @Sendable (_ compressedFile: URL, _ destinationDB: URL) throws -> Void = { compressedFile, destinationDB in
        let rc = compressedFile.path.withCString { srcPtr in
            destinationDB.path.withCString { dstPtr in
                texspace_decompress_zstd(srcPtr, dstPtr)
            }
        }
        guard rc == 0 else {
            throw PackManagerError.decompressionFailed(code: rc)
        }
    }

    /// Preview which pack(s) should be downloaded, kept, or LRU-evicted for a user at `(lat, lon)`.
    /// Performs zero network downloads — call this to display download size before confirming over cellular.
    public func planSmartDownload(
        forLat lat: Double,
        lon: Double,
        catalog: MobileCatalog,
        policy: SmartDownloadPolicy = SmartDownloadPolicy()
    ) -> SmartDownloadPlan {
        let state = loadState()
        let metros = catalog.packs.filter { !$0.isWorldBase }
        let worldBase = catalog.packs.first { $0.isWorldBase }

        // 1. Find all metro packs containing (lat, lon), or nearest within borderMarginKm.
        let containing = metros.filter { $0.contains(lat: lat, lon: lon) }
        var matchedMetro: MobilePackInfo?
        var nearestMetro: MobilePackInfo?
        var nearestDistKm: Double?

        if !containing.isEmpty {
            switch policy.strategy {
            case .preferMetro:
                matchedMetro = containing.max { $0.bboxAreaDeg2 < $1.bboxAreaDeg2 }
            case .preferCompact:
                matchedMetro = containing.min { $0.compressedBytes < $1.compressedBytes }
            }
            nearestMetro = matchedMetro
            nearestDistKm = 0.0
        } else {
            let scored = metros
                .map { ($0, $0.distanceKm(toLat: lat, lon: lon)) }
                .sorted { $0.1 < $1.1 }
            if let closest = scored.first {
                nearestMetro = closest.0
                nearestDistKm = closest.1
                if closest.1 <= policy.borderMarginKm {
                    matchedMetro = closest.0
                }
            }
        }

        // 2. Build target pack set for this geo.
        var desired: [MobilePackInfo] = []
        if let metro = matchedMetro {
            desired.append(metro)
        }
        if policy.includeWorldBase || matchedMetro == nil, let wb = worldBase {
            desired.append(wb)
        }

        // 3. Diff desired packs against already-installed local files + SHA-256 state.
        var toDownload: [MobilePackInfo] = []
        var alreadyInstalled: [MobilePackInfo] = []
        for pack in desired {
            if isPackInstalledAndCurrent(pack, state: state, allowAutoUpgrade: policy.allowAutoUpgrade) {
                alreadyInstalled.append(pack)
            } else {
                toDownload.append(pack)
            }
        }

        // 4. Compute optional LRU evictions (never evict world_base or the active geo pack).
        var toEvict: [String] = []
        if let cap = policy.maxInstalledMetros, cap >= 1 {
            let keepIDs = Set(desired.map(\.id))
            let installedMetroIDs = installedPackURLs()
                .map { $0.deletingPathExtension().lastPathComponent }
                .filter { $0 != "world_base" }
            let projectedSet = Set(installedMetroIDs).union(desired.filter { !$0.isWorldBase }.map(\.id))
            if projectedSet.count > cap {
                let candidates = installedMetroIDs
                    .filter { !keepIDs.contains($0) }
                    .sorted { a, b in
                        let ta = state.packs[a]?.lastUsedAt ?? 0
                        let tb = state.packs[b]?.lastUsedAt ?? 0
                        return ta < tb
                    }
                let excess = projectedSet.count - cap
                toEvict = Array(candidates.prefix(excess))
            }
        }

        return SmartDownloadPlan(
            catalogRelease: catalog.release,
            baseURL: catalog.baseURL,
            lat: lat,
            lon: lon,
            coverage: matchedMetro != nil ? .rooftopMetro : .worldBaseOnly,
            matchedMetro: matchedMetro,
            nearestMetro: nearestMetro,
            nearestMetroDistanceKm: nearestDistKm,
            packsToDownload: toDownload,
            alreadyInstalled: alreadyInstalled,
            packsToEvict: toEvict
        )
    }

    /// Execute a previously previewed `SmartDownloadPlan` (downloads missing/outdated packs with
    /// SHA-256 verification and built-in pure-Rust zstd unpacking, then runs LRU evictions).
    public func executeSmartDownload(
        _ plan: SmartDownloadPlan,
        zstdDecompress: @escaping @Sendable (_ compressedFile: URL, _ destinationDB: URL) throws -> Void = TexspacePackManager.builtInZstdDecompress,
        onProgress: (@Sendable (PackDownloadProgress) -> Void)? = nil
    ) async throws -> SmartDownloadResult {
        var state = loadState()
        let now = Date().timeIntervalSince1970
        var downloaded: [String] = []
        let total = plan.packsToDownload.count

        for (idx, pack) in plan.packsToDownload.enumerated() {
            onProgress?(PackDownloadProgress(
                packID: pack.id,
                packName: pack.name,
                packIndex: idx + 1,
                totalPacks: total,
                phase: "downloading"
            ))
            _ = try await downloadPack(
                pack,
                baseURL: plan.baseURL,
                release: plan.catalogRelease,
                zstdDecompress: zstdDecompress,
                onPhase: { phase in
                    onProgress?(PackDownloadProgress(
                        packID: pack.id,
                        packName: pack.name,
                        packIndex: idx + 1,
                        totalPacks: total,
                        phase: phase
                    ))
                }
            )
            downloaded.append(pack.id)
            state.packs[pack.id] = InstalledPackRecord(
                id: pack.id,
                sha256: pack.sha256,
                release: plan.catalogRelease,
                installedAt: now,
                lastUsedAt: now
            )
        }

        // Touch lastUsedAt on already-installed packs relevant to this geo so LRU keeps them warm.
        for pack in plan.alreadyInstalled {
            if var rec = state.packs[pack.id] {
                rec.lastUsedAt = now
                state.packs[pack.id] = rec
            } else {
                state.packs[pack.id] = InstalledPackRecord(
                    id: pack.id,
                    sha256: pack.sha256,
                    release: plan.catalogRelease,
                    installedAt: now,
                    lastUsedAt: now
                )
            }
        }

        var evicted: [String] = []
        for id in plan.packsToEvict {
            try? removePack(id: id)
            state.packs.removeValue(forKey: id)
            evicted.append(id)
        }

        saveState(state)
        let active = installedPackURLs()
        guard !active.isEmpty else {
            throw PackManagerError.noPacksAvailable
        }
        return SmartDownloadResult(
            plan: plan,
            downloadedPackIDs: downloaded,
            skippedPackIDs: plan.alreadyInstalled.map(\.id),
            evictedPackIDs: evicted,
            activePackURLs: active,
            usedOfflineCache: false
        )
    }

    /// One-call smart geo-download for mobile apps: resolves the user's current `(lat, lon)` to the
    /// right regional metro pack (plus optional `world_base.db`), skips already-current packs,
    /// upgrades stale packs, evicts excess LRU metros, and falls back gracefully when offline.
    public func ensurePacks(
        forLat lat: Double,
        lon: Double,
        policy: SmartDownloadPolicy = SmartDownloadPolicy(),
        zstdDecompress: @escaping @Sendable (_ compressedFile: URL, _ destinationDB: URL) throws -> Void = TexspacePackManager.builtInZstdDecompress,
        onProgress: (@Sendable (PackDownloadProgress) -> Void)? = nil
    ) async throws -> SmartDownloadResult {
        do {
            let catalog = try await fetchCatalog()
            let plan = planSmartDownload(forLat: lat, lon: lon, catalog: catalog, policy: policy)
            return try await executeSmartDownload(plan, zstdDecompress: zstdDecompress, onProgress: onProgress)
        } catch {
            // Offline resilience: if we already have installed packs on disk, return them cleanly.
            let active = installedPackURLs()
            guard !active.isEmpty else { throw error }
            let cached = cachedCatalog()
            let fallbackPlan = cached.map {
                planSmartDownload(forLat: lat, lon: lon, catalog: $0, policy: policy)
            } ?? SmartDownloadPlan(
                catalogRelease: "offline",
                baseURL: manifestURL.absoluteString,
                lat: lat,
                lon: lon,
                coverage: active.contains(where: { $0.lastPathComponent != "world_base.db" }) ? .rooftopMetro : .worldBaseOnly,
                matchedMetro: nil,
                nearestMetro: nil,
                nearestMetroDistanceKm: nil,
                packsToDownload: [],
                alreadyInstalled: [],
                packsToEvict: []
            )
            return SmartDownloadResult(
                plan: fallbackPlan,
                downloadedPackIDs: [],
                skippedPackIDs: active.map { $0.deletingPathExtension().lastPathComponent },
                evictedPackIDs: [],
                activePackURLs: active,
                usedOfflineCache: true
            )
        }
    }

    /// Ultimate 1-liner: smart-downloads the pack(s) for `(lat, lon)` and returns a ready-to-query
    /// `TexspaceEngine` mounting all installed offline packs + optional private overlays.
    public func ensureEngine(
        forLat lat: Double,
        lon: Double,
        policy: SmartDownloadPolicy = SmartDownloadPolicy(),
        overlays: [URL] = [],
        onProgress: (@Sendable (PackDownloadProgress) -> Void)? = nil
    ) async throws -> (engine: TexspaceEngine, result: SmartDownloadResult) {
        let result = try await ensurePacks(forLat: lat, lon: lon, policy: policy, onProgress: onProgress)
        let engine = try TexspaceEngine(packs: result.activePackURLs, overlays: overlays)
        return (engine, result)
    }

    /// Download, SHA-256 verify, decompress (uses built-in pure-Rust `ruzstd` by default),
    /// and atomically install a specific mobile pack into `packsDirectory`.
    public func downloadPack(
        _ pack: MobilePackInfo,
        baseURL: String,
        release: String = "manual",
        zstdDecompress: @Sendable (_ compressedFile: URL, _ destinationDB: URL) throws -> Void = TexspacePackManager.builtInZstdDecompress,
        onPhase: (@Sendable (String) -> Void)? = nil
    ) async throws -> URL {
        let trimmedBase = baseURL.trimmingCharacters(in: CharacterSet(charactersIn: "/"))
        guard let url = URL(string: "\(trimmedBase)/\(pack.path)") else {
            throw PackManagerError.invalidURL("\(trimmedBase)/\(pack.path)")
        }

        let (tempURL, resp) = try await session.download(from: url)
        if let http = resp as? HTTPURLResponse, !(200..<300).contains(http.statusCode) {
            throw PackManagerError.httpStatus(http.statusCode)
        }

        onPhase?("verifying")
        let actualHex = try Self.sha256Hex(of: tempURL)
        guard actualHex.caseInsensitiveCompare(pack.sha256) == .orderedSame else {
            try? FileManager.default.removeItem(at: tempURL)
            throw PackManagerError.sha256Mismatch(expected: pack.sha256, actual: actualHex)
        }

        let stageDB = packsDirectory.appendingPathComponent(".\(pack.id).db.tmp")
        let finalDB = packsDirectory.appendingPathComponent("\(pack.id).db")
        try? FileManager.default.removeItem(at: stageDB)

        if pack.path.hasSuffix(".zst") {
            onPhase?("decompressing")
            try zstdDecompress(tempURL, stageDB)
        } else {
            try FileManager.default.moveItem(at: tempURL, to: stageDB)
        }
        try? FileManager.default.removeItem(at: tempURL)

        if FileManager.default.fileExists(atPath: finalDB.path) {
            _ = try FileManager.default.replaceItemAt(finalDB, withItemAt: stageDB)
        } else {
            try FileManager.default.moveItem(at: stageDB, to: finalDB)
        }

        var state = loadState()
        let now = Date().timeIntervalSince1970
        state.packs[pack.id] = InstalledPackRecord(
            id: pack.id,
            sha256: pack.sha256,
            release: release,
            installedAt: now,
            lastUsedAt: now
        )
        saveState(state)
        onPhase?("installed")
        return finalDB
    }

    /// Delete an installed pack from device storage.
    public func removePack(id: String) throws {
        let target = packsDirectory.appendingPathComponent("\(id).db")
        if FileManager.default.fileExists(atPath: target.path) {
            try FileManager.default.removeItem(at: target)
        }
        var state = loadState()
        state.packs.removeValue(forKey: id)
        saveState(state)
    }

    /// Open a `TexspaceEngine` mounting all currently installed offline packs (`world_base` + metros).
    public func openInstalledEngine(overlays: [URL] = []) throws -> TexspaceEngine {
        let packs = installedPackURLs()
        return try TexspaceEngine(packs: packs, overlays: overlays)
    }

    private func isPackInstalledAndCurrent(
        _ pack: MobilePackInfo,
        state: InstalledStateFile,
        allowAutoUpgrade: Bool
    ) -> Bool {
        let dbURL = packsDirectory.appendingPathComponent("\(pack.id).db")
        guard let attrs = try? FileManager.default.attributesOfItem(atPath: dbURL.path),
              let size = attrs[.size] as? UInt64,
              size > 0 else {
            return false
        }
        if !allowAutoUpgrade {
            return true
        }
        if let rec = state.packs[pack.id] {
            return rec.sha256.caseInsensitiveCompare(pack.sha256) == .orderedSame
        }
        return size == pack.rawBytes
    }

    private func loadState() -> InstalledStateFile {
        guard let data = try? Data(contentsOf: stateFileURL),
              let decoded = try? JSONDecoder().decode(InstalledStateFile.self, from: data) else {
            return InstalledStateFile(packs: [:])
        }
        return decoded
    }

    private func saveState(_ state: InstalledStateFile) {
        guard let data = try? JSONEncoder().encode(state) else { return }
        try? data.write(to: stateFileURL, options: .atomic)
    }

    private static func sha256Hex(of fileURL: URL) throws -> String {
        let handle = try FileHandle(forReadingFrom: fileURL)
        defer { try? handle.close() }
        var hasher = SHA256()
        while autoreleasepool(invoking: {
            let chunk = handle.readData(ofLength: 1024 * 1024)
            guard !chunk.isEmpty else { return false }
            hasher.update(data: chunk)
            return true
        }) {}
        return hasher.finalize().map { String(format: "%02x", $0) }.joined()
    }
}

#if canImport(CoreLocation)
public extension TexspacePackManager {
    /// CoreLocation convenience: smart-download offline packs for a `CLLocation`.
    func ensurePacks(
        for location: CLLocation,
        policy: SmartDownloadPolicy = SmartDownloadPolicy(),
        onProgress: (@Sendable (PackDownloadProgress) -> Void)? = nil
    ) async throws -> SmartDownloadResult {
        try await ensurePacks(
            forLat: location.coordinate.latitude,
            lon: location.coordinate.longitude,
            policy: policy,
            onProgress: onProgress
        )
    }

    /// CoreLocation convenience: smart-download packs and return a ready `TexspaceEngine`.
    func ensureEngine(
        for location: CLLocation,
        policy: SmartDownloadPolicy = SmartDownloadPolicy(),
        overlays: [URL] = [],
        onProgress: (@Sendable (PackDownloadProgress) -> Void)? = nil
    ) async throws -> (engine: TexspaceEngine, result: SmartDownloadResult) {
        try await ensureEngine(
            forLat: location.coordinate.latitude,
            lon: location.coordinate.longitude,
            policy: policy,
            overlays: overlays,
            onProgress: onProgress
        )
    }
}
#endif
