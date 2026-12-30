// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import android.util.Base64
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.net.HttpURLConnection
import java.net.Proxy
import java.net.URI

private const val START_TIMEOUT_MS = 12000L
private const val START_POLL_MS = 100L
private const val CONNECT_TIMEOUT_MS = 5000
internal const val MIB = 1024 * 1024
private const val MAX_SUBTITLE_BYTES = 16L * MIB
private const val MAX_BRIDGE_BYTES = 34 * MIB

internal class Endpoint(
    port: Int,
    private val secret: String,
    val checkpoints: Checkpoints,
    failed: (Endpoint, Long) -> Unit,
) : CheckpointApi {
    val transfers = TransferRequests(::connection) { revision -> failed(this, revision) }

    override fun checkpointRequest(call: JSONObject) = request(call, timeout = 4000)

    override val generation =
        java.util.UUID
            .randomUUID()
            .toString()
    private val origin = "http://127.0.0.1:$port"

    fun connection(
        path: String,
        method: String,
        timeout: Int,
    ): HttpURLConnection {
        val connection = URI(origin + path).toURL().openConnection(Proxy.NO_PROXY) as HttpURLConnection
        connection.instanceFollowRedirects = false
        connection.useCaches = false
        connection.connectTimeout = CONNECT_TIMEOUT_MS
        connection.readTimeout = timeout
        connection.requestMethod = method
        connection.setRequestProperty("X-TorrPlay-Bridge", secret)
        return connection
    }

    // A healthy listener can return 503 for the entire disk recheck.
    // Bound transport failures independently of recovery time.
    fun awaitReady(current: () -> Boolean): Boolean {
        var deadline = android.os.SystemClock.elapsedRealtime() + START_TIMEOUT_MS
        while (current() && android.os.SystemClock.elapsedRealtime() < deadline) {
            val status =
                runCatching {
                    val link = connection("/readyz", "GET", 1000)
                    try {
                        link.responseCode
                    } finally {
                        link.disconnect()
                    }
                }.getOrNull()
            if (status == 200) return true
            if (status == 503) deadline = android.os.SystemClock.elapsedRealtime() + START_TIMEOUT_MS
            Thread.sleep(START_POLL_MS)
        }
        return false
    }

    fun authorizedDownloads(
        id: String,
        message: JSONObject,
    ): JSONObject? =
        runCatching {
            val snapshot = transfers.downloads(id)
            val auth =
                request(
                    JSONObject()
                        .put("method", "GET")
                        .put("path", "/api/v1/settings")
                        .put("headers", message.getJSONObject("headers")),
                    timeout = 5000,
                )
            check(auth.getInt("status") == 200)
            snapshot
        }.getOrNull()

    private fun prepareImage(message: JSONObject) {
        val id = message.getString("resource")
        require(id.matches(Regex("[A-Za-z0-9_-]{1,128}")))
        val path =
            when (message.getString("kind")) {
                "avatar" -> "/api/v1/profiles/$id/avatar"
                "poster" -> "/api/v1/torrents/$id/poster"
                else -> error("Invalid image kind")
            }
        message.put("path", path).put("method", "GET")
    }

    private fun writeRequest(
        connection: HttpURLConnection,
        message: JSONObject,
        headers: JSONObject,
        method: String,
        path: String,
        staged: TorrentImport?,
    ) {
        for (name in listOf("accept", "authorization", "content-type", "if-match", "if-none-match")) {
            if (headers.has(name)) connection.setRequestProperty(name, headers.getString(name))
        }
        if (message.has("grant")) {
            require(method == "HEAD")
            connection.setRequestProperty("X-TorrPlay-Session", message.getString("owner"))
            connection.setRequestProperty("X-TorrPlay-Grant", message.getString("grant"))
            if (message.getString("grant") == "external") {
                connection.setRequestProperty("X-TorrPlay-Ticket", message.getString("ticket"))
            }
            if (message.getString("grant") == "subtitle") {
                connection.setRequestProperty("X-TorrPlay-Selection", message.getString("selection"))
            }
        }
        if (headers.has("x-torrplay-import")) {
            require(
                method == "POST" && !message.has("body") &&
                    (path == "/api/v1/torrents" || path == "/api/v1/torrent-previews"),
            )
            requireNotNull(staged).upload(
                headers.getString("x-torrplay-import"),
                path == "/api/v1/torrents",
                headers.optString("x-torrplay-retention"),
                headers.optString("x-torrplay-storage"),
            ) { boundary, size ->
                connection.setRequestProperty("Content-Type", "multipart/form-data; boundary=$boundary")
                connection.doOutput = true
                connection.setFixedLengthStreamingMode(size)
                connection.outputStream
            }
        } else if (message.has("body")) {
            val bytes = Base64.decode(message.getString("body"), Base64.NO_WRAP)
            require(bytes.size <= MAX_BRIDGE_BYTES)
            connection.doOutput = true
            connection.setFixedLengthStreamingMode(bytes.size)
            connection.outputStream.use { it.write(bytes) }
        }
    }

    private fun readResponse(
        connection: HttpURLConnection,
        message: JSONObject,
        method: String,
        path: String,
        status: Int,
    ): JSONObject {
        val result = JSONObject().put("status", status)
        val returned = JSONObject()
        for (name in listOf("content-type", "etag", "location", "retry-after", "content-disposition")) {
            connection.getHeaderField(name)?.let { returned.put(name, it) }
        }
        result.put("headers", returned)
        if (message.has("grant") && status == 204) {
            val key = requireNotNull(connection.getHeaderField("X-TorrPlay-Grant"))
            result.put("url", "$origin/android-media/$key")
        }
        if (method != "HEAD" && status !in listOf(204, 304)) {
            val input = if (status >= 400) connection.errorStream else connection.inputStream
            input?.use { result.put("body", encodedBody(it, path)) }
        }
        return result
    }

    private fun encodedBody(
        input: java.io.InputStream,
        path: String,
    ): String {
        val bytes = ByteArrayOutputStream()
        val buffer = ByteArray(16384)
        val limit = if (path.endsWith("/poster") || path.endsWith("/avatar")) 1 else 8
        while (true) {
            val read = input.read(buffer)
            if (read < 0) break
            require(bytes.size() + read <= limit * MIB)
            bytes.write(buffer, 0, read)
        }
        return Base64.encodeToString(bytes.toByteArray(), Base64.NO_WRAP)
    }

    fun request(
        message: JSONObject,
        timeout: Int = 30000,
        staged: TorrentImport? = null,
    ): JSONObject {
        if (message.optString("action") == "image") prepareImage(message)
        val path = message.getString("path")
        val method = message.getString("method")
        require(method in listOf("GET", "HEAD", "POST", "PUT", "PATCH", "DELETE"))
        require(
            path.startsWith("/api/v1/") || path == "/api/v1" || path == "/readyz" ||
                (method == "DELETE" && path.matches(Regex("/android-media/[0-9a-f]{64}"))),
        )
        require(path.none { it <= ' ' || it == '\\' || it == '#' })
        if (message.has("grant") && message.getString("grant") == "subtitle") {
            require(path.matches(Regex("/api/v1/torrents/[A-Za-z0-9_-]+/files/[A-Za-z0-9_-]+/content")))
            val file =
                request(
                    JSONObject()
                        .put("method", "GET")
                        .put("path", path.removeSuffix("/content"))
                        .put("headers", message.getJSONObject("headers")),
                )
            if (file.getInt("status") != 200) return file
            val metadata = JSONObject(String(Base64.decode(file.getString("body"), Base64.DEFAULT)))
            val names = metadata.getJSONArray("path")
            require(
                names.getString(names.length() - 1).substringAfterLast('.', "").lowercase() in
                    listOf("srt", "ssa", "ass", "vtt"),
            )
            require(metadata.getLong("size_bytes") in 0L..MAX_SUBTITLE_BYTES)
        }
        val url = URI(origin + path).toURL()
        require(url.host == "127.0.0.1" && url.path == path.substringBefore('?'))
        // Archives need a streaming document provider, never a bridge message.
        require(url.path != "/api/v1/backup")
        val connection = connection(path, method, timeout)
        try {
            val headers = message.getJSONObject("headers")
            writeRequest(connection, message, headers, method, path, staged)
            val status = connection.responseCode
            if (headers.has("x-torrplay-import") && path == "/api/v1/torrents") {
                requireNotNull(staged).complete(status)
            }
            return readResponse(connection, message, method, url.path, status)
        } finally {
            connection.disconnect()
        }
    }
}
