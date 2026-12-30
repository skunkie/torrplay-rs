// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import org.json.JSONObject
import java.io.Closeable
import java.io.File
import java.io.InputStream
import java.io.OutputStream
import java.io.RandomAccessFile
import java.util.UUID

private const val MAX_MAGNET_LENGTH = 8192

internal fun fitsMagnetLimit(uri: String) = uri.codePointCount(0, uri.length) <= MAX_MAGNET_LENGTH

// The provider can still fail when closing its stream or descriptor after
// staging. Transfer ownership only after both close operations succeed.
internal fun readTorrentImport(read: ((TorrentImport) -> Unit) -> Unit): TorrentImport? {
    var staged: TorrentImport? = null
    return runCatching {
        read { staged = it }
        staged
    }.getOrElse {
        staged?.close()
        null
    }
}

// A newer incoming intent supersedes a selection even across activity recreation.
internal class ImportDelivery(
    var generation: Long = 0L,
    var ticket: Long? = null,
) {
    var inbox: JSONObject? = null

    // Before sign-in, the WebView still polls to update native controls.
    // Keep the import here so a backend restart can reload that WebView.
    fun takeInbox(ready: Boolean): JSONObject? {
        if (!ready) return null
        return inbox.also { inbox = null }
    }

    fun consume(): Boolean {
        val current = ticket == generation
        ticket = null
        return current
    }
}

// The saved state carries only a random key. Keep at most one unconsumed
// intent in this process, with its original expiry and no Activity reference.
internal class PendingImport(
    val delivery: ImportDelivery,
    private val cancel: (Any) -> Unit,
    private val schedule: (Any, Runnable) -> Unit,
) {
    val key = UUID.randomUUID().toString()
    val files = ImportSlot { cancel(it) }

    // A confirmed selection replaces any undelivered item immediately.
    // A file already open in Add remains usable until staging succeeds.
    fun beginRead() {
        if (delivery.inbox != null) clear()
    }

    fun offer(
        message: JSONObject,
        file: TorrentImport? = null,
    ) {
        clear()
        files.replace(file)
        delivery.inbox = message
        schedule(file?.id ?: key, Runnable { clear() })
    }

    fun clear() {
        cancel(key)
        files.discard()
        delivery.inbox = null
        if (retained === this) retained = null
    }

    fun detach(saved: Boolean) {
        if (!saved || delivery.inbox == null) {
            clear()
            return
        }
        retained?.clear()
        retained = this
    }

    companion object {
        private var retained: PendingImport? = null

        fun restore(key: String?): PendingImport? = retained?.takeIf { it.key == key }?.also { retained = null }
    }
}

// The current Add preview remains usable while a replacement is read.
// Discard and expiry messages may still refer to an earlier selection.
internal class ImportSlot(
    private val cancelExpiry: (String) -> Unit,
) {
    var current: TorrentImport? = null
        private set

    fun replace(item: TorrentImport?) {
        if (item == null || item === current) return
        discard()
        current = item
    }

    fun discard(handle: String? = current?.id) {
        val item = current ?: return
        if (handle != item.id) return
        cancelExpiry(item.id)
        item.close()
        current = null
    }
}

// One foreground add dialog owns a private, unlinked file. Preview can be
// retried, but only one create may consume the bytes. Closing the descriptor
// on replacement, expiry or process death releases the staging space.
internal class TorrentImport private constructor(
    private val bytes: RandomAccessFile,
) : Closeable {
    val id = UUID.randomUUID().toString()

    @Volatile private var consumed = false

    fun available(handle: String) = id == handle && !consumed && bytes.channel.isOpen

    // Only a definite rejection can reopen an attempted submission. A lost
    // reply might mean the server committed the create.
    @Synchronized fun complete(status: Int) {
        check(consumed)
        if (status in 400..499) consumed = false else close()
    }

    companion object {
        const val LIMIT = 33 * 1024 * 1024
        private const val IMPORT_CHUNK_BYTES = 65536

        fun stage(
            directory: File,
            input: InputStream,
            unlink: (File) -> Boolean = File::delete,
            cancelled: () -> Boolean,
        ): TorrentImport {
            val path = File.createTempFile("metainfo-", ".tmp", directory)
            val file =
                try {
                    RandomAccessFile(path, "rw")
                } catch (failure: java.io.IOException) {
                    path.delete()
                    throw failure
                }
            var staged = false
            try {
                check(unlink(path)) { "Could not unlink torrent staging file" }
                val buffer = ByteArray(IMPORT_CHUNK_BYTES)
                while (true) {
                    check(!cancelled())
                    val count = input.read(buffer)
                    if (count < 0) break
                    require(file.length() + count <= LIMIT)
                    file.write(buffer, 0, count)
                }
                return TorrentImport(file).also { staged = true }
            } finally {
                if (!staged) file.close()
            }
        }
    }

    override fun close() = bytes.close()

    private fun writeMetainfo(output: OutputStream) {
        val buffer = ByteArray(IMPORT_CHUNK_BYTES)
        while (true) {
            val n = bytes.read(buffer)
            if (n < 0) return
            output.write(buffer, 0, n)
        }
    }

    @Synchronized fun upload(
        handle: String,
        create: Boolean,
        retention: String,
        storage: String,
        open: (String, Long) -> OutputStream,
    ) {
        require(available(handle))
        val boundary = UUID.randomUUID().toString()
        val prefix =
            buildString {
                fun field(
                    key: String,
                    value: String,
                ) {
                    append("--$boundary\r\nContent-Disposition: form-data; name=\"$key\"\r\n\r\n$value\r\n")
                }
                if (create) {
                    require(retention == "persisted" || retention == "temporary")
                    field("retention", retention)
                    if (storage.isNotEmpty()) {
                        require(retention == "persisted" && (storage == "memory" || storage == "disk"))
                        field("storage_mode", storage)
                    }
                }
                append(
                    "--$boundary\r\nContent-Disposition: form-data; name=\"metainfo\"; filename=\"import.torrent\"\r\n",
                )
                append("Content-Type: application/x-bittorrent\r\n\r\n")
            }.toByteArray()
        val suffix = "\r\n--$boundary--\r\n".toByteArray()
        bytes.seek(0)
        val stream = open(boundary, bytes.length() + prefix.size + suffix.size)
        consumed = create
        var sent = false
        try {
            stream.use { output ->
                output.write(prefix)
                writeMetainfo(output)
                output.write(suffix)
            }
            sent = true
        } finally {
            if (create && !sent) close()
        }
    }
}

// The active read also owns its main-thread timeout token.
internal class ImportRead<T : Any>(
    private val removeTimeout: (Any) -> Unit,
    private val cancel: (T) -> Unit,
) {
    private var active: T? = null
    val pending get() = active != null

    fun start(task: T) {
        clear()
        active = task
    }

    fun finish(task: T): Boolean {
        if (active !== task) return false
        active = null
        removeTimeout(task)
        return true
    }

    fun clear() {
        val task = active ?: return
        finish(task)
        cancel(task)
    }
}
