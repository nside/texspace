package dev.texspace

import org.json.JSONArray
import org.json.JSONObject
import java.io.Closeable
import java.io.File
import java.util.concurrent.locks.ReentrantLock
import kotlin.concurrent.withLock

internal object TexspaceNative {
    init {
        System.loadLibrary("texspace_ffi")
        System.loadLibrary("texspace_jni")
    }

    external fun open(dbPath: String, overlaysJson: String?): Long
    external fun openPacks(packsJson: String, overlaysJson: String?): Long
    external fun close(handle: Long)
    external fun version(): String
    external fun decompressZstd(srcZstPath: String, dstPath: String): Int
    external fun metaJson(handle: Long): String
    external fun searchJson(handle: Long, query: String, optsJson: String?): String
    external fun autocompleteJson(handle: Long, prefix: String, optsJson: String?): String
    external fun reverseJson(handle: Long, lat: Double, lon: Double, radiusM: Double, limit: Int): String
    external fun batchJson(handle: Long, queriesJson: String, limit: Int, profile: String?): String
}

data class SearchOptions(
    val limit: Int = 5,
    val focusLat: Double? = null,
    val focusLon: Double? = null,
    val profile: String = "balanced",
    val explain: Boolean = false
) {
    fun toJsonString(): String {
        val obj = JSONObject()
        obj.put("limit", limit)
        focusLat?.let { obj.put("focus_lat", it) }
        focusLon?.let { obj.put("focus_lon", it) }
        obj.put("profile", profile)
        obj.put("explain", explain)
        obj.put("format", "compact")
        return obj.toString()
    }
}

data class GeocodeResult(
    val label: String,
    val lat: Double,
    val lon: Double,
    val confidence: Double,
    val matchLevel: String?,
    val layer: String?,
    val source: String?,
    val housenumber: String?,
    val unit: String?,
    val distanceM: Double?
) {
    companion object {
        internal fun fromJson(obj: JSONObject): GeocodeResult = GeocodeResult(
            label = obj.optString("label", ""),
            lat = obj.optDouble("lat", 0.0),
            lon = obj.optDouble("lon", 0.0),
            confidence = obj.optDouble("confidence", 0.0),
            matchLevel = obj.optString("match_level").ifEmpty { null },
            layer = obj.optString("layer").ifEmpty { null },
            source = obj.optString("source").ifEmpty { null },
            housenumber = obj.optString("housenumber").ifEmpty { null },
            unit = obj.optString("unit").ifEmpty { null },
            distanceM = if (obj.has("distance_m")) obj.optDouble("distance_m") else null
        )
    }
}

data class SearchResponse(
    val query: String,
    val latencyMs: Double,
    val results: List<GeocodeResult>
)

/**
 * Thread-safe offline pure-Rust rooftop geocoding engine for Android.
 *
 * Supports single `.db` packs, mobile pack directories (`world_base.db` + metro `.db` files),
 * or explicit multi-pack lists via [openPacks].
 */
class TexspaceEngine private constructor(private var handle: Long) : Closeable {
    private val lock = ReentrantLock()

    fun search(query: String, options: SearchOptions = SearchOptions()): SearchResponse {
        val raw = lock.withLock {
            checkOpen()
            TexspaceNative.searchJson(handle, query, options.toJsonString())
        }
        return parseSearchResponse(raw, query)
    }

    fun autocomplete(prefix: String, options: SearchOptions = SearchOptions()): SearchResponse {
        val raw = lock.withLock {
            checkOpen()
            TexspaceNative.autocompleteJson(handle, prefix, options.toJsonString())
        }
        return parseSearchResponse(raw, prefix)
    }

    fun reverse(lat: Double, lon: Double, radiusMeters: Double = 250.0, limit: Int = 5): List<GeocodeResult> {
        val raw = lock.withLock {
            checkOpen()
            TexspaceNative.reverseJson(handle, lat, lon, radiusMeters, limit)
        }
        val root = JSONObject(raw)
        checkError(root)
        val arr = root.optJSONArray("results") ?: JSONArray()
        return List(arr.length()) { i -> GeocodeResult.fromJson(arr.getJSONObject(i)) }
    }

    fun metadataJson(): String = lock.withLock {
        checkOpen()
        TexspaceNative.metaJson(handle)
    }

    override fun close() {
        lock.withLock {
            if (handle != 0L) {
                TexspaceNative.close(handle)
                handle = 0L
            }
        }
    }

    private fun checkOpen() {
        check(handle != 0L) { "TexspaceEngine is already closed" }
    }

    private fun checkError(root: JSONObject) {
        val err = root.optJSONObject("error") ?: return
        throw IllegalStateException("texspace error [${err.optString("code")}]: ${err.optString("message")}")
    }

    private fun parseSearchResponse(raw: String, fallbackQuery: String): SearchResponse {
        val root = JSONObject(raw)
        checkError(root)
        val arr = root.optJSONArray("results") ?: JSONArray()
        val list = List(arr.length()) { i -> GeocodeResult.fromJson(arr.getJSONObject(i)) }
        return SearchResponse(
            query = root.optString("query", fallbackQuery),
            latencyMs = root.optDouble("ms", 0.0),
            results = list
        )
    }

    companion object {
        val version: String get() = TexspaceNative.version()

        fun open(path: File, overlays: List<File> = emptyList()): TexspaceEngine {
            val ovJson = if (overlays.isEmpty()) null else JSONArray(overlays.map { it.absolutePath }).toString()
            val h = TexspaceNative.open(path.absolutePath, ovJson)
            require(h != 0L) { "Failed to open texspace index at ${path.absolutePath}" }
            return TexspaceEngine(h)
        }

        fun openPacks(packs: List<File>, overlays: List<File> = emptyList()): TexspaceEngine {
            require(packs.isNotEmpty()) { "At least one SQLite pack is required" }
            val packsJson = JSONArray(packs.map { it.absolutePath }).toString()
            val ovJson = if (overlays.isEmpty()) null else JSONArray(overlays.map { it.absolutePath }).toString()
            val h = TexspaceNative.openPacks(packsJson, ovJson)
            require(h != 0L) { "Failed to open texspace packs: $packsJson" }
            return TexspaceEngine(h)
        }
    }
}
