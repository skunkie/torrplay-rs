// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import java.io.File
import java.io.FileOutputStream
import java.nio.file.Files
import java.nio.file.StandardCopyOption

internal class AndroidCheckpointFile(
    directory: File,
    syncDirectory: (File) -> Unit,
) : CheckpointFile by AtomicRecord(directory, "checkpoints-v1.json", syncDirectory)

internal class AtomicRecord(
    private val directory: File,
    name: String,
    private val syncDirectory: (File) -> Unit,
) : CheckpointFile {
    private val file = File(directory, name)

    fun remove() {
        Files.deleteIfExists(file.toPath())
        syncDirectory(directory)
    }

    override fun read(): ByteArray? {
        if (Files.notExists(file.toPath())) return null
        return file.inputStream().use {
            val bytes = ByteArray(128 * 1024)
            var length = 0
            while (length < bytes.size) {
                val count = it.read(bytes, length, bytes.size - length)
                if (count < 0) break
                length += count
            }
            require(length < bytes.size)
            bytes.copyOf(length)
        }
    }

    private val temporary = File(directory, "$name.new")

    // A prepared record is invisible to read(), including after process
    // death. The serialized owner must authorize replacement separately.
    fun prepare(bytes: ByteArray) {
        FileOutputStream(temporary).use { stream ->
            stream.write(bytes)
            stream.fd.sync()
        }
    }

    override fun write(bytes: ByteArray) {
        try {
            prepare(bytes)
            replace()
        } finally {
            temporary.delete()
        }
    }

    fun replace() {
        // AtomicFile.finishWrite can log a failed sync or rename and still
        // return normally. Propagate failures before issuing a receipt.
        Files.move(
            temporary.toPath(),
            file.toPath(),
            StandardCopyOption.ATOMIC_MOVE,
            StandardCopyOption.REPLACE_EXISTING,
        )
        // Persist the renamed directory entry before acknowledging the sample.
        syncDirectory(directory)
    }
}
