// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit

// A blocked request from an old endpoint cannot deny readiness to its
// replacement. Only the newest queued startup generation may run.
internal class RequestWorkers {
    // Only policy snapshots supersede one another.
    val policies =
        ThreadPoolExecutor(
            1,
            1,
            0,
            TimeUnit.SECONDS,
            ArrayBlockingQueue(1),
            ThreadPoolExecutor.DiscardOldestPolicy(),
        )

    // One archive at a time. A timed-out preparation may still be draining.
    val archivePreparation = ThreadPoolExecutor(1, 1, 0, TimeUnit.SECONDS, ArrayBlockingQueue(1))
    val acceptsArchive get() = !archivePreparation.isShutdown && archivePreparation.queue.isEmpty()
    val requests = ThreadPoolExecutor(3, 3, 0, TimeUnit.SECONDS, ArrayBlockingQueue(24))
    val readiness =
        ThreadPoolExecutor(
            1,
            1,
            0,
            TimeUnit.SECONDS,
            ArrayBlockingQueue(1),
            ThreadPoolExecutor.DiscardOldestPolicy(),
        )

    fun shutdown() {
        policies.shutdownNow()
        archivePreparation.shutdown()
        requests.shutdownNow()
        readiness.shutdown()
    }
}

// Main-thread decisions. Only the framework owners perform network fencing,
// promotion, binding and stopSelf. Never enqueue those behind a worker.
internal class LifecycleCoordinator {
    // Password removal owns the store across backend shutdown and activity detach.
    private var passwordReset: ((Boolean) -> Unit)? = null
    val recovering get() = passwordReset != null

    fun beginRecovery(done: (Boolean) -> Unit) {
        passwordReset = done
    }

    fun finishRecovery(success: Boolean) {
        val done = passwordReset
        passwordReset = null
        done?.invoke(success)
    }

    fun backendStopped(
        wanted: Boolean,
        recover: () -> Unit,
        restart: () -> Unit,
        release: () -> Unit,
        retry: () -> Unit = {},
    ) {
        val notify = retryAfterStop
        retryAfterStop = false
        if (notify) retry()
        when {
            recovering -> recover()
            wanted -> restart()
            else -> release()
        }
    }

    fun releaseIfIdle(release: () -> Unit) {
        if (!recovering) release()
    }

    @Volatile var visible = false
        private set
    var resumeBlocked = false
        private set

    @Volatile var policyRevision = 0L
        private set

    @Volatile var active: String? = null
        private set
    var preference: String? = null
        private set
    val setting get() = active ?: preference
    private var pending: Promotion? = null
    val promoting get() = pending != null

    class Promotion(
        val credential: String,
        val preference: String?,
        val resume: Boolean,
    )

    fun attach() {
        if (!visible) resumeBlocked = false
        visible = true
    }

    private var retryAfterStop = false

    fun detach() {
        retryAfterStop = false
        visible = false
        pending = null
    }

    fun interrupt(offerRetry: Boolean = false) {
        if (offerRetry && visible) retryAfterStop = true
        pending = null
        resumeBlocked = true
    }

    fun restorePreference() {
        preference =
            java.util.UUID
                .randomUUID()
                .toString()
    }

    fun disable(id: String?): Boolean {
        if (id == null || setting != id) return false
        preference = null
        pending = null
        return true
    }

    fun begin(
        credential: String,
        resume: Boolean,
    ): Promotion? {
        val blocked = resume && (preference == null || resumeBlocked)
        if (!visible || active != null || promoting || blocked) return null
        return Promotion(credential, preference, resume).also { pending = it }
    }

    fun signedOut(credential: String) {
        if (credential.isNotEmpty() && pending?.credential == credential) pending = null
    }

    fun finish(attempt: Promotion): Boolean {
        if (pending !== attempt) return false
        pending = null
        return visible && preference == attempt.preference && !(attempt.resume && resumeBlocked)
    }

    fun promotingSession(id: String) {
        active = id
    }

    fun promoted() {
        resumeBlocked = false
        if (preference == null) restorePreference()
    }

    // A failed replacement can finish before a new endpoint exists and
    // after the activity has released its failure callback.
    fun backendFailed(): Boolean {
        val interrupted = active != null
        if (interrupted) interrupt()
        return interrupted
    }

    fun endSession() {
        pending = null
        active = null
    }

    enum class Policy { WAIT, SUSPEND, LIBRARY, DOWNLOADS }

    fun policy(
        allowed: Boolean,
        busy: Boolean,
    ): Policy =
        when {
            !allowed || busy -> Policy.WAIT
            visible -> Policy.LIBRARY
            active != null -> Policy.DOWNLOADS
            else -> Policy.SUSPEND
        }

    private var restoring = false

    fun fence(
        revision: Long,
        library: Boolean = false,
    ): Long {
        restoring = library
        policyRevision = revision
        return revision
    }

    fun acknowledge(revision: Long) {
        if (revision == policyRevision) restoring = false
    }

    fun waitsForLibrary(
        action: String,
        revocation: Boolean,
    ) = restoring && !revocation && action !in listOf("cancelExternal", "endWatch", "checkpoint", "promoted", "inbox")

    enum class Admission { RUN, WAIT, REJECT }

    // A grant queued here
    // could register its owner after the matching close has already run.
    fun libraryAdmission(
        action: String,
        release: Boolean,
        grant: String,
    ) = when {
        !waitsForLibrary(action, release) -> Admission.RUN
        grant.isNotEmpty() || action == "external" -> Admission.REJECT
        else -> Admission.WAIT
    }

    fun invalidate() {
        policyRevision++
        restoring = false
    }

    fun accepts(
        sameBackend: Boolean,
        revision: Long,
    ) = sameBackend && revision == policyRevision

    enum class Observation { IGNORE, RESTART, APPLY }

    // An obsolete response cannot publish rates or fail its replacement.
    // Only a poll for the same session needs to be restarted here.
    fun observation(
        sameBackend: Boolean,
        id: String,
        revision: Long,
    ) = when {
        !sameBackend || id != active -> Observation.IGNORE
        revision != policyRevision -> Observation.RESTART
        else -> Observation.APPLY
    }

    // The bridge checks the backend generation and activity attachment first.
    // Local release operations remain available through a temporary block.
    fun allowsRequest(
        action: String,
        current: Boolean,
        revocation: Boolean,
    ) = current || revocation || action == "cancelExternal"

    fun permitsDuringArchive(
        archive: Boolean,
        revocation: Boolean,
    ) = !archive || revocation

    fun unclaimed(
        bound: Boolean,
        wanted: Boolean,
        running: Boolean,
    ) = !bound && !visible && !wanted && !running && active == null

    fun recoveryBlocked(archive: Boolean) = active != null || archive || promoting || recovering
}

// A picker can retain a binding after stopSelf() has ended started ownership.
// Reassert that ownership on each visible return without binding twice.
internal fun startAndBindBackend(
    bound: Boolean,
    start: () -> Unit,
    bind: () -> Boolean,
): Boolean {
    start()
    return bound || bind()
}

// A blocked default can be absent from getActiveNetwork(). Keep its saved
// handle until the callback identifies the default. This never opens traffic.
internal fun restoredMeteredHandle(
    boot: Int?,
    savedBoot: Int,
    savedHandle: Long,
    activeHandle: Long?,
): Long? =
    savedHandle.takeIf {
        boot != null && boot == savedBoot && it != 0L && (activeHandle == null || activeHandle == it)
    }

internal fun showForegroundStop(
    fallback: Boolean,
    settings: Boolean,
    attached: Boolean,
    allowed: Boolean,
) = fallback && (!settings || !attached || !allowed)

internal class EndpointStats<T : Any> {
    private var generation: String? = null
    private var value: T? = null

    fun replace(
        owner: String?,
        stats: T?,
    ) {
        generation = owner
        value = stats
    }

    fun read(owner: String?): T? = if (owner != null && owner == generation) value else null
}

// Limit detached access to the last writer's final sample during the
// reattachment interval. Checkpoints verifies its opaque writer ID and path.
internal class FinalSampleWindow {
    private var generation: String? = null
    private var until = 0L

    fun detach(
        owner: String?,
        now: Long,
    ) {
        generation = owner
        until = now + LATE_WRITER_MS
    }

    fun accept(
        owner: String,
        final: Boolean,
        now: Long,
    ) = final && owner == generation && now < until
}

// Only a dialog belonging to the current attachment may act on a click.
// Dismissal and queued button callbacks can arrive in either order.
internal class MeteredPrompt<T : Any> {
    private val prompt = ActivityPrompt()
    private var network: T? = null

    fun stillNeeded(required: T?): Boolean {
        if (network != required) clear()
        return prompt.active
    }

    fun begin(
        current: T,
        cancel: () -> Unit,
    ): (T?) -> Boolean {
        network = current
        val accept = prompt.begin(cancel = cancel)
        return { required -> accept() && required == current }
    }

    fun clear() {
        network = null
        prompt.clear()
    }
}

// Keep the service reservation scoped to the accepted dialog. A timeout
// can win while its worker is still queued, even without an activity detach.
internal class ForegroundStart(
    private val lifecycle: LifecycleCoordinator,
    prompt: ActivityPrompt,
    cancel: () -> Unit,
) {
    private var attempt: LifecycleCoordinator.Promotion? = null
    val finish =
        prompt.begin {
            attempt?.let { lifecycle.finish(it) }
            cancel()
        }

    fun begin(credential: String) = lifecycle.begin(credential, resume = false).also { attempt = it }
}

internal class ActivityPrompt {
    private var dismiss: (() -> Unit)? = null
    val active get() = dismiss != null

    fun begin(
        valid: () -> Boolean = { true },
        cancel: () -> Unit,
    ): () -> Boolean {
        check(!active)
        dismiss = cancel
        return {
            if (dismiss !== cancel) {
                false
            } else if (!valid()) {
                // A click can be queued ahead of a timeout after device sleep.
                clear()
                false
            } else {
                dismiss = null
                true
            }
        }
    }

    fun clear() {
        val cancel = dismiss
        dismiss = null
        cancel?.invoke()
    }
}

// Main-thread only. A late cleanup error must not replace the reason
// foreground work stopped, even across Service recreation.
internal class ServiceAlerts(
    private val read: (String) -> String?,
    private val write: (String, String?) -> Unit,
) {
    fun remember(
        message: String,
        interruption: Boolean,
    ) {
        if (interruption) {
            write("interruption", message)
        } else {
            write("pending", message)
        }
    }

    fun take(): String? {
        val message = read("interruption") ?: read("pending") ?: return null
        write("interruption", null)
        write("pending", null)
        return message
    }
}

internal const val LATE_WRITER_MS = 2000L
