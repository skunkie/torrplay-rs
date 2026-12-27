// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import android.content.ContentResolver
import android.content.res.AssetFileDescriptor
import android.net.Uri
import android.os.CancellationSignal
import java.io.Closeable

// Providers may be remote. Cancel the open as well as the stream, without
// waiting for a provider or a pipe to acknowledge cancellation on the UI thread.
internal class DocumentIO {
    private val signal = CancellationSignal()

    @Volatile private var opened: Closeable? = null

    @Volatile var cancelled = false
        private set

    fun cancel() {
        if (cancelled) return
        cancelled = true
        documentWorkers.signals.tryCancel(signal::cancel)
        opened?.let { file -> documentWorkers.descriptors.tryCancel(file::close) }
    }

    fun <T> use(
        resolver: ContentResolver,
        uri: Uri,
        mode: String,
        block: (AssetFileDescriptor) -> T,
    ): T {
        check(!cancelled)
        return requireNotNull(resolver.openAssetFileDescriptor(uri, mode, signal)).use { file ->
            opened = file
            try {
                check(!cancelled)
                block(file)
            } finally {
                opened = null
            }
        }
    }
}
