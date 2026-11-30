import Foundation
import CryptoKit

public struct MobilePackInfo: Codable, Identifiable, Sendable {
    public let id: String
    public let name: String
    public let kind: String
    public let path: String
    public let sha256: String
    public let rawBytes: UInt64
    public let compressedBytes: UInt64
    public let entities: Int
    public let addresses: Int
    public let bbox: [Double]

    enum CodingKeys: String, CodingKey {
        case id, name, kind, path, sha256, entities, addresses, bbox
        case rawBytes = "raw_bytes"
        case compressedBytes = "compressed_bytes"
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

public enum PackManagerError: Error, LocalizedError {
    case invalidURL(String)
    case httpStatus(Int)
    case sha256Mismatch(expected: String, actual: String)
    case decompressorRequired

    public var errorDescription: String? {
        switch self {
        case .invalidURL(let s): return "Invalid pack URL: \(s)"
        case .httpStatus(let c): return "Unexpected HTTP status \(c)"
        case .sha256Mismatch(let e, let a): return "SHA-256 mismatch (expected \(e), got \(a))"
        case .decompressorRequired: return "Pass a zstd decompressor closure to unpack .db.zst mobile packs"
        }
    }
}

/// Manages on-demand offline mobile packs (`world_base.db` + regional metro packs)
/// streamed from `https://shards.texspace.dev/mobile/latest.json` with SHA-256 verification.
public actor TexspacePackManager {
    public static let defaultManifestURL = URL(string: "https://shards.texspace.dev/mobile/latest.json")!

    public let packsDirectory: URL
    public let manifestURL: URL
    private let session: URLSession

    public init(
        packsDirectory: URL,
        manifestURL: URL = TexspacePackManager.defaultManifestURL,
        session: URLSession = .shared
    ) throws {
        self.packsDirectory = packsDirectory
        self.manifestURL = manifestURL
        self.session = session
        try FileManager.default.createDirectory(at: packsDirectory, withIntermediateDirectories: true)
    }

    /// Fetch the remote mobile pack catalog (`world_base` + metro packs with SHA-256 & sizes).
    public func fetchCatalog() async throws -> MobileCatalog {
        let (data, resp) = try await session.data(from: manifestURL)
        if let http = resp as? HTTPURLResponse, !(200..<300).contains(http.statusCode) {
            throw PackManagerError.httpStatus(http.statusCode)
        }
        return try JSONDecoder().decode(MobileCatalog.self, from: data)
    }

    /// List currently installed `.db` pack files on device.
    public func installedPackURLs() -> [URL] {
        let fm = FileManager.default
        let items = (try? fm.contentsOfDirectory(at: packsDirectory, includingPropertiesForKeys: nil)) ?? []
        return items
            .filter { $0.pathExtension == "db" }
            .sorted { $0.lastPathComponent < $1.lastPathComponent }
    }

    /// Download, SHA-256 verify, decompress (via caller's zstd decoder such as `libzstd` / `SWCompression`),
    /// and atomically install a mobile pack into `packsDirectory`.
    public func downloadPack(
        _ pack: MobilePackInfo,
        baseURL: String,
        zstdDecompress: @Sendable (_ compressedFile: URL, _ destinationDB: URL) throws -> Void
    ) async throws -> URL {
        let trimmedBase = baseURL.trimmingCharacters(in: CharacterSet(charactersIn: "/"))
        guard let url = URL(string: "\(trimmedBase)/\(pack.path)") else {
            throw PackManagerError.invalidURL("\(trimmedBase)/\(pack.path)")
        }

        let (tempURL, resp) = try await session.download(from: url)
        if let http = resp as? HTTPURLResponse, !(200..<300).contains(http.statusCode) {
            throw PackManagerError.httpStatus(http.statusCode)
        }

        // Verify SHA-256 of the downloaded compressed blob before touching disk state.
        let actualHex = try Self.sha256Hex(of: tempURL)
        guard actualHex.caseInsensitiveCompare(pack.sha256) == .orderedSame else {
            try? FileManager.default.removeItem(at: tempURL)
            throw PackManagerError.sha256Mismatch(expected: pack.sha256, actual: actualHex)
        }

        let stageDB = packsDirectory.appendingPathComponent(".\(pack.id).db.tmp")
        let finalDB = packsDirectory.appendingPathComponent("\(pack.id).db")
        try? FileManager.default.removeItem(at: stageDB)

        if pack.path.hasSuffix(".zst") {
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
        return finalDB
    }

    /// Delete an installed pack from device storage.
    public func removePack(id: String) throws {
        let target = packsDirectory.appendingPathComponent("\(id).db")
        if FileManager.default.fileExists(atPath: target.path) {
            try FileManager.default.removeItem(at: target)
        }
    }

    /// Open a `TexspaceEngine` mounting all currently installed offline packs (`world_base` + metros).
    public func openInstalledEngine(overlays: [URL] = []) throws -> TexspaceEngine {
        let packs = installedPackURLs()
        return try TexspaceEngine(packs: packs, overlays: overlays)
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
