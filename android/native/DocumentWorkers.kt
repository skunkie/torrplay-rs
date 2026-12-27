// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.SynchronousQueue
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit

// A remote provider can ignore cancellation and outlive its activity or
// service. Share the limits for the lifetime of the process. Never queue a
// document, or run a rejected operation on its caller's thread.
internal val documentWorkers = DocumentWorkers()

private const val IDLE_SECONDS = 30L

internal class DocumentWorkers {
    private fun pool(limit: Int) = ThreadPoolExecutor(0, limit, IDLE_SECONDS, TimeUnit.SECONDS, SynchronousQueue())

    val imports = pool(2)
    val archives = pool(2)
    val cleanup = pool(1)

    // A blocked Binder cancellation must not prevent closing a pipe or
    // disconnecting loopback. Each kind has room for all active transfers.
    val signals = pool(imports.maximumPoolSize + archives.maximumPoolSize)
    val descriptors = pool(imports.maximumPoolSize + archives.maximumPoolSize)
    val connections = pool(archives.maximumPoolSize)
}

// The owner has already fenced the operation. Its worker retains final
// cleanup responsibility even if all cancellation workers are occupied.
internal fun ThreadPoolExecutor.tryCancel(operation: () -> Unit) {
    try {
        execute { runCatching(operation) }
    } catch (_: RejectedExecutionException) {
        // No synchronous fallback for provider calls.
    }
}
