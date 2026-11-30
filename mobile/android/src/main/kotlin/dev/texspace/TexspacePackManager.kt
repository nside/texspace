package dev.texspace

import org.json.JSONObject
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.net.HttpURLConnection
import java.net.URL
import java.security.MessageDigest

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
    val bbox: List<Double>
)

data class MobileCatalog(
    val release: String,
    val baseUrl: String,
    val packs: List<MobilePackInfo>
)

/**
 * Manages on-demand offline mobile data packs (`world_base.db` + regional metro packs)
 * from `https://shards.texspace.dev/mobile/latest.json` with SHA-256 verification.
 */
class TexspacePackManager(
    val packsDir: File,
    val manifestUrl: String = DEFAULT_MANIFEST_URL
) {
    init {
        if (!packsDir.exists()) packsDir.mkdirs()
    }

    fun fetchCatalog(): MobileCatalog {
        val conn = (URL(manifestUrl).openConnection() as HttpURLConnection).apply {
            requestMethod = "GET"
            setRequestProperty("User-Agent", "texspace-android/0.1")
            connectTimeout = 15_000
            readTimeout = 30_000
        }
        try {
            check(conn.responseCode in 200..299) { "HTTP ${conn.responseCode} fetching $manifestUrl" }
            val json = conn.inputStream.bufferedReader().use { it.readText() }
            val root = JSONObject(json)
            val arr = root.getJSONArray("packs")
            val packs = List(arr.length()) { i ->
                val o = arr.getJSONObject(i)
                val bboxArr = o.getJSONArray("bbox")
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
        } finally {
            conn.disconnect()
        }
    }

    fun installedPackFiles(): List<File> =
        packsDir.listFiles { f -> f.isFile && f.extension == "db" }
            ?.sortedBy { it.name }
            ?: emptyList()

    /**
     * Download, SHA-256 verify, decompress (e.g. via `com.github.luben:zstd-jni`),
     * and atomically install a mobile pack into [packsDir].
     */
    fun downloadPack(
        pack: MobilePackInfo,
        baseUrl: String,
        zstdDecompress: (compressedFile: File, destDb: File) -> Unit
    ): File {
        val url = "${baseUrl.trimEnd('/')}/${pack.path}"
        val tmpDl = File(packsDir, ".${pack.id}.dl.tmp")
        val tmpDb = File(packsDir, ".${pack.id}.db.tmp")
        val finalDb = File(packsDir, "${pack.id}.db")

        val conn = (URL(url).openConnection() as HttpURLConnection).apply {
            requestMethod = "GET"
            setRequestProperty("User-Agent", "texspace-android/0.1")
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

        val actualSha = sha256Hex(tmpDl)
        if (!actualSha.equals(pack.sha256, ignoreCase = true)) {
            tmpDl.delete()
            error("SHA-256 mismatch for ${pack.id}: expected ${pack.sha256}, got $actualSha")
        }

        if (pack.path.endsWith(".zst")) {
            zstdDecompress(tmpDl, tmpDb)
            tmpDl.delete()
        } else {
            tmpDl.renameTo(tmpDb)
        }

        if (finalDb.exists()) finalDb.delete()
        check(tmpDb.renameTo(finalDb)) { "Failed to install ${finalDb.absolutePath}" }
        return finalDb
    }

    fun removePack(id: String): Boolean = File(packsDir, "$id.db").delete()

    fun openInstalledEngine(overlays: List<File> = emptyList()): TexspaceEngine =
        TexspaceEngine.openPacks(installedPackFiles(), overlays)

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
    }
}
