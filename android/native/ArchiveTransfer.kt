// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import android.net.Uri
import android.os.Handler
import android.provider.DocumentsContract
import android.system.ErrnoException
import android.system.OsConstants
import org.json.JSONObject
import java.io.InputStream
import java.io.OutputStream
import java.net.HttpURLConnection
import java.util.concurrent.RejectedExecutionException

internal class ArchiveTransfer(
    val service: BackendService,
    val server: Endpoint,
    private val message: JSONObject,
    val deadline: ArchiveDeadline,
    reply: (JSONObject) -> Unit,
) {
    // A provider can outlive the deadline. Release the WebView on the last
    // main-thread delivery, independently of worker completion.
    private var receiver: ((JSONObject) -> Unit)? = reply

    fun report(result: JSONObject) {
        receiver?.invoke(result)
    }

    fun finish(result: JSONObject) {
        val deliver = receiver
        receiver = null
        deliver?.invoke(result)
    }

    var revision = 0L
    private val session = ArchiveSession(message.getJSONObject("headers").optString("authorization"), deadline)
    val expiredStatus get() = session.expiredStatus

    fun selectedExport() = session.selectedExport()

    private var capacityReason: String? = null
    private val document = DocumentIO()
    val cancelled get() = session.cancelled || document.cancelled
    private var lastProgress = 0L

    @Volatile private var active: HttpURLConnection? = null
    val restore = message.optBoolean("restore")
    private val resolver = service.contentResolver

    fun result(outcome: Int) = session.result(outcome, capacityReason)

    fun cancel(
        credential: String? = null,
        reason: ArchiveStop = ArchiveStop.CANCELED,
    ) {
        if (!session.cancel(credential, reason)) return
        document.cancel()
        active?.let { link -> documentWorkers.connections.tryCancel(link::disconnect) }
    }

    private fun copy(
        input: InputStream,
        output: OutputStream,
    ): Long {
        val buffer = ByteArray(ARCHIVE_CHUNK_BYTES)
        var count = 0L
        while (true) {
            session.requireNetwork(service::networkAllowed)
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

    private fun status(link: HttpURLConnection): Int {
        val code = link.responseCode
        capacityReason = link.getHeaderField("X-TorrPlay-Capacity")
        return if (capacityReason != null) 413 else code
    }

    private fun stream(
        uri: Uri,
        link: HttpURLConnection,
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
                        service.maxArchiveBytes(),
                        input,
                        service::networkAllowed,
                        ::progress,
                        prepare = { server.transfers.prepareRestore(revision) },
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

    fun submit(
        uri: Uri,
        main: Handler,
        finish: (Int) -> Unit,
    ) {
        fun deliver(status: Int) {
            main.post { finish(status) }
        }
        try {
            documentWorkers.archives.execute { deliver(transfer(uri)) }
        } catch (_: RejectedExecutionException) {
            rejectedTransfer(
                restore,
                documentWorkers.cleanup,
                { task, delay -> main.postDelayed(task, delay) },
                { deleteOutput(uri) },
                ::deliver,
            )
        }
    }

    // Document providers can propagate arbitrary exceptions across Binder.
    // Always finish the request and attempt to remove an incomplete export.
    @Suppress("TooGenericExceptionCaught")
    private fun transfer(uri: Uri): Int {
        val code =
            try {
                val link = server.connection("/api/v1/backup", if (restore) "PUT" else "GET", 120000)
                active = link
                session.requireNetwork(service::networkAllowed)
                stream(uri, link)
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
