// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import org.json.JSONObject
import java.io.InputStream
import java.io.OutputStream
import java.util.concurrent.Executor
import java.util.concurrent.atomic.AtomicBoolean

private const val EXPORT_CLEANUP_TIMEOUT_MS = 5000L
internal const val ARCHIVE_CHUNK_BYTES = 65536

internal fun archiveConflict(foreground: Boolean): JSONObject =
    JSONObject().put("status", 409).apply {
        if (foreground) put("conflict", "foreground")
    }

internal fun archiveResult(
    outcome: Int,
    submitted: Boolean,
    capacity: String?,
    stop: ArchiveStop? = null,
): JSONObject {
    val failure = stop?.takeIf { it != ArchiveStop.CANCELED && outcome in listOf(499, 502, 503) }
    val status = if (failure != null) 503 else outcome
    return JSONObject().put("status", status).put("capacity", capacity).apply {
        failure?.interruption?.let { put("interruption", it) }
        if (submitted && (status >= 500 || status in listOf(499, 413, 408))) put("uncertain", true)
    }
}

// Only the operation kind survives recreation. A restore URI belongs to the
// user and must never enter cleanup, even if the transfer was canceled.
internal class ArchivePicker<T>(
    pendingExport: Boolean? = null,
) {
    var export = pendingExport
        private set
    var owner: T? = null
        private set

    fun launch(
        task: T,
        creating: Boolean,
        open: () -> Unit,
    ) {
        check(export == null)
        open()
        owner = task
        export = creating
    }

    // Capture ownership on receipt, then check the live attachment when
    // onStart has finished. A replacement service never inherits the result.
    fun delivery(
        current: (T) -> Boolean,
        selected: (T, Boolean) -> Unit,
        discard: () -> Unit,
    ): Runnable {
        val task = detach()
        val created = consume()
        return Runnable {
            if (task != null) {
                selected(task, current(task))
            } else if (created) {
                discard()
            }
        }
    }

    fun detach(): T? = owner.also { owner = null }

    fun consume(): Boolean {
        val created = export == true
        export = null
        return created
    }
}

// A picker can return a newly created document after its operation ended.
// Bound the wait for deletion independently of the expired archive deadline.
internal fun discardExport(
    executor: Executor,
    schedule: (Runnable, Long) -> Unit,
    delete: () -> Boolean,
    deleted: () -> Unit = {},
    warn: () -> Unit,
) {
    val pending = AtomicBoolean(true)
    val timeout = Runnable { if (pending.getAndSet(false)) warn() }
    schedule(timeout, EXPORT_CLEANUP_TIMEOUT_MS)
    runCatching {
        executor.execute {
            if (runCatching(delete).getOrDefault(false)) {
                if (pending.getAndSet(false)) deleted()
            } else {
                timeout.run()
            }
        }
    }.onFailure { timeout.run() }
}

// A rejected transfer never touched the provider. Only a new export
// document is ours to remove. Its cleanup must bypass the full transfer pool.
internal fun rejectedTransfer(
    restore: Boolean,
    cleanup: Executor,
    schedule: (Runnable, Long) -> Unit,
    delete: () -> Boolean,
    finish: (Int) -> Unit,
) {
    if (restore) {
        finish(502)
    } else {
        discardExport(cleanup, schedule, delete, { finish(502) }) { finish(424) }
    }
}

// A single elapsed-time budget includes confirmation, provider selection
// and transfer. Handler time alone does not include device sleep.
internal class ArchiveDeadline(
    private val now: () -> Long,
) {
    private val end = now() + 14 * 60 * 1000L
    val remaining get() = (end - now()).coerceAtLeast(0L)
    val expired get() = remaining == 0L

    fun dismissal(reason: ArchiveStop) = archiveResult(if (expired) 408 else 499, false, null, reason)
}

internal class Capacity(
    val reason: String,
) : Exception()

internal enum class ArchiveStop(
    val interruption: String?,
) {
    CANCELED(null),
    BACKEND(null),
    NETWORK("network"),
    BACKGROUND("background"),
}

internal fun pickerFailure(
    canceled: Boolean,
    scheme: String?,
): Int? =
    when {
        canceled -> 499
        scheme != "content" -> 502
        else -> null
    }

// Order sign-out and request admission before opening a restore connection.
// Never hold this lock during provider or loopback I/O.
internal class ArchiveSession(
    private val authorization: String,
    private val deadline: ArchiveDeadline? = null,
) {
    // An export destination exists before the provider accepts any bytes.
    // A blocked write, close or deletion must not delay the deadline warning.
    @Volatile private var exportPending = false

    // The HTTP reply can precede both disconnect and delivery on main.
    // Once committed, even a queued timeout must report success.
    @Volatile private var confirmedStatus: Int? = null
    val timeoutStatus get() =
        confirmedStatus ?: when {
            exportPending -> 424
            stopped -> 499
            else -> 408
        }
    val expiredStatus get() = if (deadline?.expired == true) timeoutStatus else null

    fun selectedExport() {
        exportPending = true
    }

    fun finishExport(
        code: Int,
        delete: () -> Boolean,
    ): Int {
        val canceled = cancelled
        if ((code != 200 || canceled) && !delete()) return 424
        exportPending = false
        if (!canceled && code == 200) confirmedStatus = code
        return if (canceled) timeoutStatus else code
    }

    @Volatile private var stop: ArchiveStop? = null

    private val stopped get() = stop != null
    val cancelled get() = stopped || deadline?.expired == true

    fun result(
        outcome: Int,
        capacity: String?,
    ): JSONObject {
        val code = if (outcome == 499) expiredStatus ?: outcome else outcome
        return archiveResult(code, submitted, capacity, stop.takeIf { confirmedStatus == null })
    }

    @Volatile var submitted = false
        private set

    @Synchronized fun cancel(
        credential: String? = null,
        reason: ArchiveStop = ArchiveStop.CANCELED,
    ): Boolean {
        if (stopped || (credential != null && (credential.isEmpty() || authorization != credential))) return false
        stop = reason
        return true
    }

    @Synchronized private fun beginRequest() {
        check(!cancelled)
        submitted = true
    }

    // Only an actual server reply proves the upload was rejected. An
    // ENOSPC from the provider after dispatch cannot establish rollback.
    fun response(status: Int) {
        if (status == 204 || status in 400..499 || status == 503 || status == 507) {
            if (status != 204) submitted = false
            confirmedStatus = status
        }
    }

    @Synchronized private fun refuse(reason: String): Nothing {
        // A cancellation racing a provider error still needs drain/restart.
        if (!cancelled) submitted = false
        throw Capacity(reason)
    }

    // The worker can observe a changed network before the service callback.
    fun requireNetwork(allowed: () -> Boolean) {
        check(!cancelled)
        if (!allowed()) cancel(reason = ArchiveStop.NETWORK)
        check(!cancelled)
    }

    fun upload(
        maxZipBytes: Long,
        input: InputStream,
        allowed: () -> Boolean,
        progress: (Long) -> Unit,
        prepare: () -> Unit = {},
        open: () -> OutputStream,
    ) {
        fun submit(): OutputStream {
            prepare()
            requireNetwork(allowed)
            beginRequest()
            return open()
        }
        val buffer = ByteArray(ARCHIVE_CHUNK_BYTES)
        var count = 0L
        var output: OutputStream? = null
        while (true) {
            requireNetwork(allowed)
            val size = input.read(buffer)
            requireNetwork(allowed)
            if (size < 0) break
            count += size
            if (count > maxZipBytes) refuse("pickerZip:$maxZipBytes:$count")
            if (output == null) output = submit()
            output.write(buffer, 0, size)
            progress(count)
        }
        requireNetwork(allowed)
        val stream = output ?: submit()
        // The server waits for the complete chunked body before validation.
        // On local rejection disconnect without closing the output stream.
        // From this point a failed close or a lost reply is ambiguous.
        requireNetwork(allowed)
        stream.close()
    }
}
