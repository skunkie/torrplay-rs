// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import android.net.Uri
import android.provider.DocumentsContract
import android.system.ErrnoException
import android.system.OsConstants
import org.json.JSONObject
import java.io.InputStream
import java.io.OutputStream
import java.net.HttpURLConnection

internal class ArchiveTransfer(
    private val service: BackendService,
    val server: Endpoint,
    private val message: JSONObject,
    val deadline: ArchiveDeadline,
    val reply: (JSONObject) -> Unit,
) {
    var revision = 0L
    private val session = ArchiveSession(message.getJSONObject("headers").optString("authorization"), deadline)
    val submitted get() = session.submitted
    val timeoutStatus get() = session.timeoutStatus

    fun selectedExport() = session.selectedExport()

    var capacityReason: String? = null
        private set
    private val document = DocumentIO()
    val cancelled get() = session.cancelled || document.cancelled
    private val inspectionTiersMiB = intArrayOf(128, 64, 32, 16)
    private var lastProgress = 0L

    @Volatile private var active: HttpURLConnection? = null
    val restore = message.optBoolean("restore")
    private val resolver = service.contentResolver

    fun cancel(credential: String? = null) {
        if (!session.cancel(credential)) return
        document.cancel()
        active?.let { link -> Thread { link.disconnect() }.start() }
    }

    private fun copy(
        input: InputStream,
        output: OutputStream,
    ): Long {
        val buffer = ByteArray(ARCHIVE_CHUNK_BYTES)
        var count = 0L
        while (true) {
            check(!cancelled && service.networkAllowed())
            val size = input.read(buffer)
            if (size < 0) return count
            count += size
            check(!cancelled)
            output.write(buffer, 0, size)
            progress(count)
        }
    }

    private fun progress(count: Long) {
        val now = android.os.SystemClock.elapsedRealtime()
        if (now - lastProgress >= 200) {
            lastProgress = now
            service.progress(this, count)
        }
    }

    // Fixed record limits bound native allocations. Also reject transfers
    // under current system pressure, including while a remote picker is open.
    private fun inspectionBudget(): Int {
        val info = android.app.ActivityManager.MemoryInfo()
        val manager = service.getSystemService(android.app.ActivityManager::class.java)
        manager?.getMemoryInfo(info)
        if (manager == null || info.lowMemory) throw Capacity("memory")
        // Leave 48 MiB above Android's threshold for other restore work.
        val available = (info.availMem - info.threshold) / (1024 * 1024) - 48
        return inspectionTiersMiB.firstOrNull { available >= it } ?: throw Capacity("memory")
    }

    private fun status(link: HttpURLConnection): Int {
        val code = link.responseCode
        capacityReason = link.getHeaderField("X-TorrPlay-Capacity")
        return if (capacityReason != null) 413 else code
    }

    private fun stream(
        uri: Uri,
        link: HttpURLConnection,
        budget: Int,
    ): Int {
        val headers = message.getJSONObject("headers")
        if (headers.has("authorization")) link.setRequestProperty("Authorization", headers.getString("authorization"))
        if (restore) {
            link.setRequestProperty("Content-Type", "application/zip")
            link.setChunkedStreamingMode(ARCHIVE_CHUNK_BYTES)
            link.doOutput = true
            document.use(resolver, uri, "r") { file ->
                file.createInputStream().use { input ->
                    session.upload(
                        input,
                        budget,
                        ::inspectionBudget,
                        service::networkAllowed,
                        ::progress,
                        prepare = { server.transfers(revision, false, preserve = true) },
                    ) { link.outputStream }
                }
            }
            val code = status(link)
            session.response(code)
            return code
        }
        val code = status(link)
        if (code != 200) return code
        val length = link.contentLengthLong
        check(length > 0)
        link.inputStream.use { input ->
            document.use(resolver, uri, "wt") { file ->
                file.createOutputStream().use { output ->
                    check(copy(input, output) == length)
                }
            }
        }
        return 200
    }

    fun deleteOutput(uri: Uri) = runCatching { DocumentsContract.deleteDocument(resolver, uri) }.getOrDefault(false)

    // Document providers can propagate arbitrary exceptions across Binder.
    // Always finish the request and attempt to remove an incomplete export.
    @Suppress("TooGenericExceptionCaught")
    fun transfer(uri: Uri): Int {
        val code =
            try {
                val link = server.connection("/api/v1/backup", if (restore) "PUT" else "GET", 120000)
                active = link
                check(!cancelled && service.networkAllowed())
                val budget = inspectionBudget()
                link.setRequestProperty("X-TorrPlay-Inspection-MiB", budget.toString())
                stream(uri, link, budget)
            } catch (error: Capacity) {
                capacityReason = error.reason
                413
            } catch (error: Exception) {
                when {
                    cancelled -> 499

                    generateSequence<Throwable>(error) { it.cause }.any {
                        it is ErrnoException && it.errno == OsConstants.ENOSPC
                    } -> 507

                    else -> 502
                }
            } finally {
                active?.disconnect()
                active = null
            }
        return if (restore) code else session.finishExport(code) { deleteOutput(uri) }
    }
}
