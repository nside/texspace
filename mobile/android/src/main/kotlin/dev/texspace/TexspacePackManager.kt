package dev.texspace

import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.net.HttpURLConnection
import java.net.URL
import java.security.MessageDigest
import kotlin.math.asin
import kotlin.math.cos
import kotlin.math.max
import kotlin.math.min
import kotlin.math.sin
import kotlin.math.sqrt

data class MobilePackInfo(
    val id: String,
    val name: String,
    val kind: String,
    val path: String,
    val sha256: String,
    val rawBytes: Long,
    val compressedBytes: Long,
    val entities: Int,
    val addresses: Int,
    val bbox: List<Double> // [min_lat, min_lon, max_lat, max_lon]
) {
    val isWorldBase: Boolean
        get() = kind == "mobile_world_base" || id == "world_base"

    val bboxAreaDeg2: Double
        get() = if (bbox.size == 4) max(0.0, bbox[2] - bbox[0]) * max(0.0, bbox[3] - bbox[1]) else Double.POSITIVE_INFINITY

    fun contains(lat: Double, lon: Double): Boolean =
        bbox.size == 4 && lat >= bbox[0] && lat <= bbox[2] && lon >= bbox[1] && lon <= bbox[3]

    /** Great-circle distance in km from (lat, lon) to the nearest point on this pack's bbox (0.0 if inside). */
    fun distanceKm(lat: Double, lon: Double): Double {
        if (bbox.size != 4) return Double.POSITIVE_INFINITY
        if (contains(lat, lon)) return 0.0
        val clampedLat = min(max(lat, bbox[0]), bbox[2])
        val clampedLon = min(max(lon, bbox[1]), bbox[3])
        return haversineKm(lat, lon, clampedLat, clampedLon)
    }

    companion object {
        internal fun haversineKm(lat1: Double, lon1: Double, lat2: Double, lon2: Double): Double {
            val r = 6371.0088
            val dLat = Math.toRadians(lat2 - lat1)
            val dLon = Math.toRadians(lon2 - lon1)
            val a = sin(dLat / 2.0) * sin(dLat / 2.0) +
                cos(Math.toRadians(lat1)) * cos(Math.toRadians(lat2)) *
                sin(dLon / 2.0) * sin(dLon / 2.0)
            return 2.0 * r * asin(min(1.0, sqrt(a)))
        }
    }
}

data class MobileCatalog(
    val release: String,
    val baseUrl: String,
    val packs: List<MobilePackInfo>
)

enum class PackSelectionStrategy {
    /** Prefer the broader metro pack covering the user's geo (default for delivery/navigation apps). */
    PREFER_METRO,
    /** Prefer the smallest compressed download covering the user's geo (ideal for cellular budgets). */
    PREFER_COMPACT
}

enum class SmartCoverage {
    ROOFTOP_METRO,
    WORLD_BASE_ONLY
}

data class SmartDownloadPolicy(
    val strategy: PackSelectionStrategy = PackSelectionStrategy.PREFER_METRO,
    val includeWorldBase: Boolean = true,
    val borderMarginKm: Double = 25.0,
    val maxInstalledMetros: Int? = 2,
    val allowAutoUpgrade: Boolean = true
)

data class SmartDownloadPlan(
    val catalogRelease: String,
    val baseUrl: String,
    val lat: Double,
    val lon: Double,
    val coverage: SmartCoverage,
    val matchedMetro: MobilePackInfo?,
    val nearestMetro: MobilePackInfo?,
    val nearestMetroDistanceKm: Double?,
    val packsToDownload: List<MobilePackInfo>,
    val alreadyInstalled: List<MobilePackInfo>,
    val packsToEvict: List<String>
) {
    val totalDownloadBytes: Long get() = packsToDownload.sumOf { it.compressedBytes }
    val totalDiskBytes: Long get() = packsToDownload.sumOf { it.rawBytes }
    val isUpToDate: Boolean get() = packsToDownload.isEmpty() && packsToEvict.isEmpty()
}

data class SmartDownloadResult(
    val plan: SmartDownloadPlan,
    val downloadedPackIds: List<String>,
    val skippedPackIds: List<String>,
    val evictedPackIds: List<String>,
    val activePackFiles: List<File>,
    val usedOfflineCache: Boolean
)

data class PackDownloadProgress(
    val packId: String,
    val packName: String,
    val packIndex: Int,
    val totalPacks: Int,
    val phase: String // "downloading" | "verifying" | "decompressing" | "installed"
)

private data class InstalledPackRecord(
    val id: String,
    val sha256: String,
    val release: String,
    val installedAt: Long,
    val lastUsedAt: Long
)

/**
 * Manages on-demand and geo-constrained offline mobile data packs (`world_base.db` + regional metro packs)
 * from `https://shards.texspace.dev/mobile/latest.json` with SHA-256 verification, built-in pure-Rust zstd
 * decompression (zero third-party deps), and optional LRU storage caps.
 */
class TexspacePackManager(
    val packsDir: File,
    val manifestUrl: String = DEFAULT_MANIFEST_URL
) {
    private val stateFile = File(packsDir, ".texspace_installed.json")
    private val catalogCacheFile = File(packsDir, ".texspace_catalog_cache.json")

    init {
        if (!packsDir.exists()) packsDir.mkdirs()
    }

    fun fetchCatalog(): MobileCatalog {
        val conn = (URL(manifestUrl).openConnection() as HttpURLConnection).apply {
            requestMethod = "GET"
            setRequestProperty("User-Agent", "texspace-android/0.2")
            connectTimeout = 15_000
            readTimeout = 30_000
        }
        try {
            check(conn.responseCode in 200..299) { "HTTP ${conn.responseCode} fetching $manifestUrl" }
            val json = conn.inputStream.bufferedReader().use { it.readText() }
            runCatching { catalogCacheFile.writeText(json) }
            return parseCatalogJson(json)
        } finally {
            conn.disconnect()
        }
    }

    fun cachedCatalog(): MobileCatalog? {
        if (!catalogCacheFile.exists()) return null
        return runCatching { parseCatalogJson(catalogCacheFile.readText()) }.getOrNull()
    }

    fun installedPackFiles(): List<File> =
        packsDir.listFiles { f -> f.isFile && f.extension == "db" }
            ?.sortedBy { it.name }
            ?: emptyList()

    /**
     * Preview which pack(s) should be downloaded, kept, or LRU-evicted for a user at `(lat, lon)`.
     * Performs zero network downloads — use this to prompt users before downloading over cellular.
     */
    fun planSmartDownload(
        lat: Double,
        lon: Double,
        catalog: MobileCatalog,
        policy: SmartDownloadPolicy = SmartDownloadPolicy()
    ): SmartDownloadPlan {
        val state = loadState()
        val metros = catalog.packs.filter { !it.isWorldBase }
        val worldBase = catalog.packs.firstOrNull { it.isWorldBase }

        val containing = metros.filter { it.contains(lat, lon) }
        var matchedMetro: MobilePackInfo? = null
        var nearestMetro: MobilePackInfo? = null
        var nearestDistKm: Double? = null

        if (containing.isNotEmpty()) {
            matchedMetro = when (policy.strategy) {
                PackSelectionStrategy.PREFER_METRO -> containing.maxByOrNull { it.bboxAreaDeg2 }
                PackSelectionStrategy.PREFER_COMPACT -> containing.minByOrNull { it.compressedBytes }
            }
            nearestMetro = matchedMetro
            nearestDistKm = 0.0
        } else {
            val closest = metros.map { it to it.distanceKm(lat, lon) }.minByOrNull { it.second }
            if (closest != null) {
                nearestMetro = closest.first
                nearestDistKm = closest.second
                if (closest.second <= policy.borderMarginKm) {
                    matchedMetro = closest.first
                }
            }
        }

        val desired = mutableListOf<MobilePackInfo>()
        if (matchedMetro != null) desired.add(matchedMetro)
        if ((policy.includeWorldBase || matchedMetro == null) && worldBase != null) {
            desired.add(worldBase)
        }

        val toDownload = mutableListOf<MobilePackInfo>()
        val alreadyInstalled = mutableListOf<MobilePackInfo>()
        for (pack in desired) {
            if (isPackInstalledAndCurrent(pack, state, policy.allowAutoUpgrade)) {
                alreadyInstalled.add(pack)
            } else {
                toDownload.add(pack)
            }
        }

        val toEvict = mutableListOf<String>()
        val cap = policy.maxInstalledMetros
        if (cap != null && cap >= 1) {
            val keepIds = desired.map { it.id }.toSet()
            val installedMetros = installedPackFiles()
                .map { it.nameWithoutExtension }
                .filter { it != "world_base" }
            val projected = installedMetros.toSet() + desired.filter { !it.isWorldBase }.map { it.id }
            if (projected.size > cap) {
                val excess = projected.size - cap
                installedMetros
                    .filter { it !in keepIds }
                    .sortedBy { state[it]?.lastUsedAt ?: 0L }
                    .take(excess)
                    .forEach { toEvict.add(it) }
            }
        }

        return SmartDownloadPlan(
            catalogRelease = catalog.release,
            baseUrl = catalog.baseUrl,
            lat = lat,
            lon = lon,
            coverage = if (matchedMetro != null) SmartCoverage.ROOFTOP_METRO else SmartCoverage.WORLD_BASE_ONLY,
            matchedMetro = matchedMetro,
            nearestMetro = nearestMetro,
            nearestMetroDistanceKm = nearestDistKm,
            packsToDownload = toDownload,
            alreadyInstalled = alreadyInstalled,
            packsToEvict = toEvict
        )
    }

    /** Execute a previously previewed [SmartDownloadPlan] using built-in pure-Rust zstd unpacking. */
    fun executeSmartDownload(
        plan: SmartDownloadPlan,
        zstdDecompress: (compressedFile: File, destDb: File) -> Unit = ::builtInZstdDecompress,
        onProgress: ((PackDownloadProgress) -> Unit)? = null
    ): SmartDownloadResult {
        val state = loadState().toMutableMap()
        val now = System.currentTimeMillis()
        val downloaded = mutableListOf<String>()
        val total = plan.packsToDownload.size

        plan.packsToDownload.forEachIndexed { idx, pack ->
            onProgress?.invoke(PackDownloadProgress(pack.id, pack.name, idx + 1, total, "downloading"))
            downloadPack(
                pack = pack,
                baseUrl = plan.baseUrl,
                release = plan.catalogRelease,
                zstdDecompress = zstdDecompress,
                onPhase = { phase ->
                    onProgress?.invoke(PackDownloadProgress(pack.id, pack.name, idx + 1, total, phase))
                }
            )
            downloaded.add(pack.id)
            state[pack.id] = InstalledPackRecord(pack.id, pack.sha256, plan.catalogRelease, now, now)
        }

        for (pack in plan.alreadyInstalled) {
            val prev = state[pack.id]
            state[pack.id] = InstalledPackRecord(
                id = pack.id,
                sha256 = prev?.sha256 ?: pack.sha256,
                release = prev?.release ?: plan.catalogRelease,
                installedAt = prev?.installedAt ?: now,
                lastUsedAt = now
            )
        }

        val evicted = mutableListOf<String>()
        for (id in plan.packsToEvict) {
            removePack(id)
            state.remove(id)
            evicted.add(id)
        }

        saveState(state)
        val active = installedPackFiles()
        check(active.isNotEmpty()) { "No offline packs matched or installed for (${plan.lat}, ${plan.lon})" }
        return SmartDownloadResult(
            plan = plan,
            downloadedPackIds = downloaded,
            skippedPackIds = plan.alreadyInstalled.map { it.id },
            evictedPackIds = evicted,
            activePackFiles = active,
            usedOfflineCache = false
        )
    }

    /**
     * One-call smart geo-download for Android apps: matches `(lat, lon)` to the user's local metro pack
     * (plus optional `world_base.db`), skips already-current packs, auto-upgrades stale packs,
     * enforces optional LRU storage caps, and falls back gracefully when offline.
     */
    fun ensurePacks(
        lat: Double,
        lon: Double,
        policy: SmartDownloadPolicy = SmartDownloadPolicy(),
        zstdDecompress: (compressedFile: File, destDb: File) -> Unit = ::builtInZstdDecompress,
        onProgress: ((PackDownloadProgress) -> Unit)? = null
    ): SmartDownloadResult {
        return try {
            val catalog = fetchCatalog()
            val plan = planSmartDownload(lat, lon, catalog, policy)
            executeSmartDownload(plan, zstdDecompress, onProgress)
        } catch (err: Exception) {
            val active = installedPackFiles()
            if (active.isEmpty()) throw err
            val cached = cachedCatalog()
            val fallbackPlan = cached?.let { planSmartDownload(lat, lon, it, policy) } ?: SmartDownloadPlan(
                catalogRelease = "offline",
                baseUrl = manifestUrl,
                lat = lat,
                lon = lon,
                coverage = if (active.any { it.name != "world_base.db" }) SmartCoverage.ROOFTOP_METRO else SmartCoverage.WORLD_BASE_ONLY,
                matchedMetro = null,
                nearestMetro = null,
                nearestMetroDistanceKm = null,
                packsToDownload = emptyList(),
                alreadyInstalled = emptyList(),
                packsToEvict = emptyList()
            )
            SmartDownloadResult(
                plan = fallbackPlan,
                downloadedPackIds = emptyList(),
                skippedPackIds = active.map { it.nameWithoutExtension },
                evictedPackIds = emptyList(),
                activePackFiles = active,
                usedOfflineCache = true
            )
        }
    }

    /** Ultimate 1-liner: smart-downloads packs for `(lat, lon)` and returns a ready [TexspaceEngine]. */
    fun ensureEngine(
        lat: Double,
        lon: Double,
        policy: SmartDownloadPolicy = SmartDownloadPolicy(),
        overlays: List<File> = emptyList(),
        onProgress: ((PackDownloadProgress) -> Unit)? = null
    ): Pair<TexspaceEngine, SmartDownloadResult> {
        val res = ensurePacks(lat, lon, policy, onProgress = onProgress)
        val engine = TexspaceEngine.openPacks(res.activePackFiles, overlays)
        return engine to res
    }

    /**
     * Download, SHA-256 verify, decompress (uses built-in pure-Rust `ruzstd` by default),
     * and atomically install a mobile pack into [packsDir].
     */
    fun downloadPack(
        pack: MobilePackInfo,
        baseUrl: String,
        release: String = "manual",
        zstdDecompress: (compressedFile: File, destDb: File) -> Unit = ::builtInZstdDecompress,
        onPhase: ((String) -> Unit)? = null
    ): File {
        val url = "${baseUrl.trimEnd('/')}/${pack.path}"
        val tmpDl = File(packsDir, ".${pack.id}.dl.tmp")
        val tmpDb = File(packsDir, ".${pack.id}.db.tmp")
        val finalDb = File(packsDir, "${pack.id}.db")

        val conn = (URL(url).openConnection() as HttpURLConnection).apply {
            requestMethod = "GET"
            setRequestProperty("User-Agent", "texspace-android/0.2")
            connectTimeout = 15_000
            readTimeout = 60_000
        }
        try {
            check(conn.responseCode in 200..299) { "HTTP ${conn.responseCode} downloading $url" }
            conn.inputStream.use { input ->
                FileOutputStream(tmpDl).use { output -> input.copyTo(output, bufferSize = 64 * 1024) }
            }
        } finally {
            conn.disconnect()
        }

        onPhase?.invoke("verifying")
        val actualSha = sha256Hex(tmpDl)
        if (!actualSha.equals(pack.sha256, ignoreCase = true)) {
            tmpDl.delete()
            error("SHA-256 mismatch for ${pack.id}: expected ${pack.sha256}, got $actualSha")
        }

        if (pack.path.endsWith(".zst")) {
            onPhase?.invoke("decompressing")
            zstdDecompress(tmpDl, tmpDb)
            tmpDl.delete()
        } else {
            tmpDl.renameTo(tmpDb)
        }

        if (finalDb.exists()) finalDb.delete()
        check(tmpDb.renameTo(finalDb)) { "Failed to install ${finalDb.absolutePath}" }

        val state = loadState().toMutableMap()
        val now = System.currentTimeMillis()
        state[pack.id] = InstalledPackRecord(pack.id, pack.sha256, release, now, now)
        saveState(state)
        onPhase?.invoke("installed")
        return finalDb
    }

    fun removePack(id: String): Boolean {
        val removed = File(packsDir, "$id.db").delete()
        val state = loadState().toMutableMap()
        state.remove(id)
        saveState(state)
        return removed
    }

    fun openInstalledEngine(overlays: List<File> = emptyList()): TexspaceEngine =
        TexspaceEngine.openPacks(installedPackFiles(), overlays)

    private fun isPackInstalledAndCurrent(
        pack: MobilePackInfo,
        state: Map<String, InstalledPackRecord>,
        allowAutoUpgrade: Boolean
    ): Boolean {
        val f = File(packsDir, "${pack.id}.db")
        if (!f.exists() || f.length() <= 0L) return false
        if (!allowAutoUpgrade) return true
        val rec = state[pack.id]
        return if (rec != null) {
            rec.sha256.equals(pack.sha256, ignoreCase = true)
        } else {
            f.length() == pack.rawBytes
        }
    }

    private fun loadState(): Map<String, InstalledPackRecord> {
        if (!stateFile.exists()) return emptyMap()
        return runCatching {
            val root = JSONObject(stateFile.readText())
            val obj = root.optJSONObject("packs") ?: return emptyMap()
            val out = mutableMapOf<String, InstalledPackRecord>()
            val keys = obj.keys()
            while (keys.hasNext()) {
                val k = keys.next()
                val r = obj.getJSONObject(k)
                out[k] = InstalledPackRecord(
                    id = r.getString("id"),
                    sha256 = r.getString("sha256"),
                    release = r.optString("release", ""),
                    installedAt = r.optLong("installedAt", 0L),
                    lastUsedAt = r.optLong("lastUsedAt", 0L)
                )
            }
            out
        }.getOrDefault(emptyMap())
    }

    private fun saveState(state: Map<String, InstalledPackRecord>) {
        val packsObj = JSONObject()
        for ((k, r) in state) {
            packsObj.put(
                k,
                JSONObject()
                    .put("id", r.id)
                    .put("sha256", r.sha256)
                    .put("release", r.release)
                    .put("installedAt", r.installedAt)
                    .put("lastUsedAt", r.lastUsedAt)
            )
        }
        runCatching { stateFile.writeText(JSONObject().put("packs", packsObj).toString()) }
    }

    private fun parseCatalogJson(json: String): MobileCatalog {
        val root = JSONObject(json)
        val arr = root.getJSONArray("packs")
        val packs = List(arr.length()) { i ->
            val o = arr.getJSONObject(i)
            val bboxArr = o.optJSONArray("bbox") ?: JSONArray()
            MobilePackInfo(
                id = o.getString("id"),
                name = o.getString("name"),
                kind = o.getString("kind"),
                path = o.getString("path"),
                sha256 = o.getString("sha256"),
                rawBytes = o.getLong("raw_bytes"),
                compressedBytes = o.getLong("compressed_bytes"),
                entities = o.getInt("entities"),
                addresses = o.getInt("addresses"),
                bbox = List(bboxArr.length()) { j -> bboxArr.getDouble(j) }
            )
        }
        return MobileCatalog(
            release = root.getString("release"),
            baseUrl = root.getString("base_url").trimEnd('/'),
            packs = packs
        )
    }

    private fun sha256Hex(file: File): String {
        val md = MessageDigest.getInstance("SHA-256")
        val buf = ByteArray(64 * 1024)
        FileInputStream(file).use { fis ->
            while (true) {
                val n = fis.read(buf)
                if (n <= 0) break
                md.update(buf, 0, n)
            }
        }
        return md.digest().joinToString("") { "%02x".format(it) }
    }

    companion object {
        const val DEFAULT_MANIFEST_URL = "https://shards.texspace.dev/mobile/latest.json"

        /** Built-in pure-Rust zstd decompressor powered by `libtexspace_ffi.so` (zero third-party deps). */
        fun builtInZstdDecompress(compressedFile: File, destDb: File) {
            val rc = TexspaceNative.decompressZstd(compressedFile.absolutePath, destDb.absolutePath)
            check(rc == 0) { "Built-in zstd decompression failed with code $rc" }
        }
    }
}
