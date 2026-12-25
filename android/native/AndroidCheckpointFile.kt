// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import java.io.File
import java.io.FileOutputStream
import java.nio.file.Files
import java.nio.file.StandardCopyOption

internal class AndroidCheckpointFile(
    private val directory: File,
    private val syncDirectory: (File) -> Unit,
) : CheckpointFile {
    private val file = File(directory, "checkpoints-v1.json")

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

    override fun write(bytes: ByteArray) {
        // AtomicFile.finishWrite can log a failed sync or rename and still
        // return normally. Propagate failures before issuing a receipt.
        val temporary = File(file.parentFile, file.name + ".new")
        try {
            FileOutputStream(temporary).use { stream ->
                stream.write(bytes)
                stream.fd.sync()
            }
            Files.move(
                temporary.toPath(),
                file.toPath(),
                StandardCopyOption.ATOMIC_MOVE,
                StandardCopyOption.REPLACE_EXISTING,
            )
            // Persist the renamed directory entry before acknowledging the sample.
            syncDirectory(directory)
        } finally {
            temporary.delete()
        }
    }
}
