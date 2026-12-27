// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import java.io.File
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit

private const val MILLIS_PER_SECOND = 1000
private const val COMPLETION_NUMERATOR = 9
private const val COMPLETION_DENOMINATOR = 10

// The file and both serial lanes outlive an Android Service instance.
// A slow API reply never prevents durable recording on the journal lane.
internal class CheckpointCoordinator<T : Any>(
    private val factory: (File) -> T,
) {
    val journal = ThreadPoolExecutor(1, 1, 0, TimeUnit.SECONDS, ArrayBlockingQueue(24))
    val saves = ThreadPoolExecutor(1, 1, 0, TimeUnit.SECONDS, ArrayBlockingQueue(16))
    private var shared: T? = null

    @Synchronized fun open(directory: File): T = shared ?: factory(directory).also { shared = it }
}

// Order intent on the main thread, not by completion order on the two
// workers. The monitor never covers disk or network I/O.
internal class WatchAttempts {
    class Attempt(
        val generation: String,
        val request: String,
    ) {
        // Immutable encoded progress shared with the timed read-only lane.
        @Volatile var confirmedBody: String? = null
    }

    private var latest: Attempt? = null

    @Synchronized fun begin(
        generation: String,
        request: String = "",
    ) = Attempt(generation, request).also { latest = it }

    @Synchronized fun cancel(
        generation: String,
        request: String,
    ) {
        val attempt = latest ?: return
        if (request.isNotEmpty() && attempt.generation == generation && attempt.request == request) latest = null
    }

    @Synchronized fun cancel(attempt: Attempt) {
        if (latest === attempt) latest = null
    }

    @Synchronized fun reset() {
        latest = null
    }

    @Synchronized fun detach(generation: String) {
        latest?.let { if (it.generation == generation) latest = null }
    }

    @Synchronized fun current(attempt: Attempt) = latest === attempt

    @Synchronized fun publish(
        attempt: Attempt,
        install: () -> Unit,
    ): Boolean {
        if (latest !== attempt) return false
        install()
        latest = null
        return true
    }
}

// The receipt describes the submitted sample, independent of whether
// this writer or endpoint is still active when the bridge delivers it.
internal enum class SaveOutcome(
    val status: Int,
) {
    CONFIRMED(204),
    JOURNALED(202),
    STALE(409),
    UNKNOWN(503),
}

internal class StaleWriter : IllegalStateException()

// Match the API's integer millisecond comparison, including exactly 90%.
internal fun reachedEnd(
    position: Double,
    duration: Double,
) = Math.round(position * MILLIS_PER_SECOND) * COMPLETION_DENOMINATOR >=
    Math.round(duration * MILLIS_PER_SECOND) * COMPLETION_NUMERATOR
