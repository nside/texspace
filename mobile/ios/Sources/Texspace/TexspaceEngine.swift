import Foundation
import CTexspace

/// Errors thrown by `TexspaceEngine`.
public enum TexspaceError: Error, LocalizedError {
    case failedToOpen(String)
    case engineError(code: String, message: String)
    case decodingError(String)
    case emptyPackList

    public var errorDescription: String? {
        switch self {
        case .failedToOpen(let path):
            return "Failed to open texspace index at \(path)"
        case .engineError(let code, let message):
            return "texspace error [\(code)]: \(message)"
        case .decodingError(let msg):
            return "Failed to decode texspace JSON response: \(msg)"
        case .emptyPackList:
            return "At least one SQLite pack path is required"
        }
    }
}

public enum RankingProfile: String, Codable, Sendable {
    case balanced
    case delivery
    case realEstate = "real_estate"
    case consumer
    case emergency
}

public struct SearchOptions: Encodable, Sendable {
    public var limit: Int
    public var focusLat: Double?
    public var focusLon: Double?
    public var profile: RankingProfile
    public var explain: Bool

    enum CodingKeys: String, CodingKey {
        case limit
        case focusLat = "focus_lat"
        case focusLon = "focus_lon"
        case profile
        case explain
        case format
    }

    public init(
        limit: Int = 5,
        focusLat: Double? = nil,
        focusLon: Double? = nil,
        profile: RankingProfile = .balanced,
        explain: Bool = false
    ) {
        self.limit = limit
        self.focusLat = focusLat
        self.focusLon = focusLon
        self.profile = profile
        self.explain = explain
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(limit, forKey: .limit)
        try c.encodeIfPresent(focusLat, forKey: .focusLat)
        try c.encodeIfPresent(focusLon, forKey: .focusLon)
        try c.encode(profile.rawValue, forKey: .profile)
        try c.encode(explain, forKey: .explain)
        try c.encode("compact", forKey: .format)
    }
}

public struct GeocodeResult: Decodable, Sendable {
    public let label: String
    public let lat: Double
    public let lon: Double
    public let confidence: Double
    public let matchLevel: String?
    public let layer: String?
    public let source: String?
    public let housenumber: String?
    public let unit: String?
    public let apn: String?
    public let distanceM: Double?

    enum CodingKeys: String, CodingKey {
        case label, lat, lon, confidence, layer, source, housenumber, unit, apn
        case matchLevel = "match_level"
        case distanceM = "distance_m"
    }
}

public struct SearchResponse: Decodable, Sendable {
    public let query: String?
    public let latencyMs: Double?
    public let results: [GeocodeResult]

    enum CodingKeys: String, CodingKey {
        case query, results
        case latencyMs = "ms"
    }
}

public struct GeoPoint: Decodable, Sendable {
    public let lat: Double
    public let lon: Double
}

public struct ReverseResponse: Decodable, Sendable {
    public let point: GeoPoint
    public let latencyMs: Double?
    public let results: [GeocodeResult]

    public var lat: Double { point.lat }
    public var lon: Double { point.lon }

    enum CodingKeys: String, CodingKey {
        case point, results
        case latencyMs = "ms"
    }
}

private struct FfiErrorEnvelope: Decodable {
    struct Inner: Decodable {
        let code: String
        let message: String
    }
    let error: Inner?
}

/// Thread-safe, zero-network pure-Rust rooftop geocoding engine for iOS and macOS.
///
/// Opens either:
/// - a single SQLite pack (`sf_bay.db` or `world_base.db`),
/// - a directory of loose mobile packs (`Documents/texspace_packs/`), or
/// - an explicit list of downloaded packs via `init(packs:overlays:)`.
public final class TexspaceEngine: @unchecked Sendable {
    private let handle: OpaquePointer
    private let lock = NSLock()
    private let decoder = JSONDecoder()
    private let encoder = JSONEncoder()

    /// Underlying Rust engine crate version.
    public static var version: String {
        guard let cstr = texspace_version() else { return "0.1.0" }
        return String(cString: cstr)
    }

    /// Open a single `.db` pack, mobile packs directory, or full partitioned index directory.
    public init(path: URL, overlays: [URL] = []) throws {
        let rawPath = path.path
        let ptr: OpaquePointer?
        if overlays.isEmpty {
            ptr = rawPath.withCString { texspace_open($0) }
        } else {
            let ovData = try JSONEncoder().encode(overlays.map(\.path))
            let ovStr = String(data: ovData, encoding: .utf8) ?? "[]"
            ptr = rawPath.withCString { p in
                ovStr.withCString { ov in
                    texspace_open_with_overlays(p, ov)
                }
            }
        }
        guard let valid = ptr else {
            throw TexspaceError.failedToOpen(rawPath)
        }
        self.handle = valid
    }

    /// Open 1..N standalone mobile packs (e.g. `[worldBaseURL, sfBayURL]`) with zero `router.db` needed.
    public init(packs: [URL], overlays: [URL] = []) throws {
        guard !packs.isEmpty else { throw TexspaceError.emptyPackList }
        let packData = try JSONEncoder().encode(packs.map(\.path))
        let packStr = String(data: packData, encoding: .utf8) ?? "[]"
        let ovStr: String? = overlays.isEmpty ? nil : {
            guard let d = try? JSONEncoder().encode(overlays.map(\.path)) else { return nil }
            return String(data: d, encoding: .utf8)
        }()

        let ptr: OpaquePointer? = packStr.withCString { p in
            if let ovStr {
                return ovStr.withCString { ov in texspace_open_packs(p, ov) }
            } else {
                return texspace_open_packs(p, nil)
            }
        }
        guard let valid = ptr else {
            throw TexspaceError.failedToOpen(packStr)
        }
        self.handle = valid
    }

    deinit {
        texspace_close(handle)
    }

    /// Forward freeform geocoding (addresses, landmarks, IATA codes, Plus Codes, WGS84 coords).
    public func search(_ query: String, options: SearchOptions = SearchOptions()) throws -> SearchResponse {
        let optsData = try encoder.encode(options)
        let optsStr = String(data: optsData, encoding: .utf8) ?? "{}"
        let jsonStr = callString { h in
            query.withCString { q in
                optsStr.withCString { o in texspace_search_json(h, q, o) }
            }
        }
        return try decode(SearchResponse.self, from: jsonStr)
    }

    /// Sub-millisecond prefix autocomplete with optional viewport focus bias.
    public func autocomplete(_ prefix: String, options: SearchOptions = SearchOptions()) throws -> SearchResponse {
        let optsData = try encoder.encode(options)
        let optsStr = String(data: optsData, encoding: .utf8) ?? "{}"
        let jsonStr = callString { h in
            prefix.withCString { p in
                optsStr.withCString { o in texspace_autocomplete_json(h, p, o) }
            }
        }
        return try decode(SearchResponse.self, from: jsonStr)
    }

    /// Offline reverse geocoding at `(lat, lon)` -> nearest rooftop / street / locality.
    public func reverse(
        lat: Double,
        lon: Double,
        radiusMeters: Double = 250.0,
        limit: Int = 5
    ) throws -> ReverseResponse {
        let jsonStr = callString { h in
            "compact".withCString { fmt in
                texspace_reverse_json(h, lat, lon, radiusMeters, limit, fmt)
            }
        }
        return try decode(ReverseResponse.self, from: jsonStr)
    }

    /// Raw engine metadata JSON (mounted packs, bounding boxes, entity & attribute counts).
    public func metadataJSON() -> String {
        callString { texspace_meta_json($0) }
    }

    private func callString(_ body: (OpaquePointer) -> UnsafeMutablePointer<CChar>?) -> String {
        lock.lock()
        defer { lock.unlock() }
        guard let ptr = body(handle) else { return "{}" }
        defer { texspace_free_string(ptr) }
        return String(cString: ptr)
    }

    private func decode<T: Decodable>(_ type: T.Type, from jsonStr: String) throws -> T {
        let data = Data(jsonStr.utf8)
        if let err = try? decoder.decode(FfiErrorEnvelope.self, from: data), let inner = err.error {
            throw TexspaceError.engineError(code: inner.code, message: inner.message)
        }
        do {
            return try decoder.decode(T.self, from: data)
        } catch {
            throw TexspaceError.decodingError("\(error)")
        }
    }
}
