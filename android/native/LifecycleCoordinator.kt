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

// Main thread only. The WebView can outlive several service instances.
// Only remote commits invalidate an attached editor across a normal rebind.
internal class LibraryRefresh {
    companion object {
        val process = LibraryRefresh()
    }

    private var generation = 0L
    private val attached = mutableSetOf<View>()

    fun committed(remote: Boolean) {
        if (remote) {
            generation++
            attached.toList().forEach { it.deliver() }
        }
    }

    inner class View {
        private var seen = generation
        private var reload: (() -> Unit)? = null

        fun attach(refresh: () -> Unit) {
            reload = refresh
            attached.add(this)
            deliver()
        }

        fun detach() {
            attached.remove(this)
            reload = null
        }

        internal fun deliver() {
            val refresh = reload ?: return
            if (seen != generation) {
                seen = generation
                refresh()
            }
        }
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

    // Stop may interrupt the first promotion before any preference exists.
    // A failed durable clear must stay addressable without allowing resume.
    private var retryStop: String? = null
    val setting get() = active ?: preference ?: retryStop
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

    fun disable(
        id: String?,
        saved: Boolean = true,
    ): Boolean {
        if (setting != id) return false
        if (!saved) {
            if (id == null) {
                retryStop =
                    java.util.UUID
                        .randomUUID()
                        .toString()
            }
            return false
        }
        if (id == null) return false
        retryStop = null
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

    fun completePromotion(
        id: String,
        saved: Boolean,
        rollback: (Boolean) -> Unit,
    ): Boolean {
        if (active != id) return false
        // Detach may already have selected downloads for the provisional
        // session. A failed promotion must stop that hidden backend.
        if (saved) promoted() else rollback(!visible)
        return saved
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

    enum class Policy { WAIT, SUSPEND, LIBRARY, STAGE_LIBRARY, DOWNLOADS }

    fun policy(
        allowed: Boolean,
        busy: Boolean,
        serving: Boolean = false,
        resuming: Boolean = false,
    ): Policy =
        when {
            !allowed || busy -> Policy.WAIT
            visible || (serving && active != null) -> Policy.LIBRARY
            resuming && active != null -> Policy.STAGE_LIBRARY
            active != null -> Policy.DOWNLOADS
            else -> Policy.SUSPEND
        }

    private var restoring = false

    // A preference rename can span Home and reattachment. Visibility
    // alone does not mean the library policy has been restored yet.
    val waitingListenerOwner get() = active?.takeIf { !visible || restoring }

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

    // A queued grant could register its owner after the matching close.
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

// Keep Stop available only for a failed durable clear of this same session.
// A completed or obsolete request returns to normal consent and attachment.
internal fun retryForegroundStop(
    saved: Boolean,
    owner: String,
    setting: String?,
) = !saved && owner == setting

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

// Main-thread admission only. Losing the endpoint and then leaving the
// activity share one deadline. Checkpoints still verifies writer and path.
internal class FinalSampleWindow {
    private var generation: String? = null
    private var until = 0L

    fun retire(
        owner: String?,
        now: Long,
    ) {
        if (owner == null || owner == generation) return
        generation = owner
        until = now + LATE_WRITER_MS
    }

    fun clear() {
        generation = null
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

// Only the current attachment can retry startup or authorize a password
// action. A successful reconnect also retires an outstanding startup error.
internal class AttachmentPrompts {
    val startup = ActivityPrompt()
    val password = ActivityPrompt()

    fun clear() {
        startup.clear()
        password.clear()
    }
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

// Persist identities so delivery can use the current app language.
internal enum class ServiceNotice {
    NETWORK_STOP,
    TRANSFER_FAILED,
    FOREGROUND_STOP_FAILED,
    SESSION_TIMEOUT,
    LAN_FAILED,
    PARTIAL_ZIP,
    TRANSFER_BACKGROUND,
    TRANSFER_INTERRUPTED,
    RESTORED,
    RESTORE_UNCERTAIN,
    SAVE_FAILED,
}

// Main-thread only. A document provider can finish after the activity
// that launched it has been replaced. Never retain that activity.
internal class NoticeDelivery {
    private var started = 0

    fun start() {
        started++
    }

    fun stop() {
        started--
    }

    fun report(
        alerts: ServiceAlerts,
        notice: ServiceNotice,
        urgent: Boolean,
        show: (ServiceNotice) -> Unit,
    ) {
        if (started > 0) show(notice) else alerts.remember(notice, urgent)
    }
}

// Main-thread only. A late cleanup error must not replace the reason
// foreground work stopped, even across Service recreation.
internal class ServiceAlerts(
    private val read: (String) -> String?,
    private val write: (String, String?) -> Unit,
) {
    var language: java.util.Locale?
        get() = read("language")?.let(::dialogLocale)
        set(value) = write("language", value?.toLanguageTag())

    fun remember(
        message: ServiceNotice,
        interruption: Boolean,
    ) {
        // Coalesce repeats, but preserve each independent data-loss warning.
        val slot =
            when (message) {
                ServiceNotice.PARTIAL_ZIP, ServiceNotice.RESTORE_UNCERTAIN -> message.name
                else -> if (interruption) "interruption" else "pending"
            }
        write(slot, message.name)
    }

    fun takeAll(): List<ServiceNotice> {
        fun take(key: String): ServiceNotice? {
            val name = read(key) ?: return null
            write(key, null)
            return ServiceNotice.entries.firstOrNull { it.name == name }
        }
        val interruption = take("interruption")
        val pending = take("pending")
        return listOfNotNull(
            interruption,
            take(ServiceNotice.PARTIAL_ZIP.name),
            take(ServiceNotice.RESTORE_UNCERTAIN.name),
            pending.takeIf { interruption == null },
        )
    }
}

internal const val LATE_WRITER_MS = 2000L

// A network handle can be reused after reboot, and different networks
// may assign the same IP address. Compare the entire approved binding.
internal data class LanNetwork(
    val epoch: String,
    val handle: Long,
    val device: String,
    val address: String,
    val prefix: Int,
    val transport: String,
) {
    val identity = listOf(epoch, handle, device, address, prefix, transport).joinToString("/")

    // Addresses come from LinkProperties, never from user input.
    val supportsDlna get() = PRIVATE_IPV4.containsMatchIn(address)
    val host get() = if (address.contains(':')) "[$address]" else address

    fun permits(
        approved: String?,
        permission: Boolean,
        port: Int,
    ): Boolean = handle != 0L && permission && identity == approved && port in 1..MAX_PORT

    private companion object {
        val PRIVATE_IPV4 = Regex("""^(?:10|192\.168|172\.(?:1[6-9]|2\d|3[01]))\.""")
        const val MAX_PORT = 65535
    }
}

// A retiring listener retains its original permission watch until the
// discovery worker drops its callback. A newer ticket can overlap teardown.
internal class LanGoodbyes {
    private class Retiring(
        val network: LanNetwork,
        val permission: LanPermission,
        val unwatch: () -> Unit,
    )

    private val retiring = mutableMapOf<Long, Retiring>()

    @Synchronized fun begin(
        network: LanNetwork,
        permission: LanPermission,
        unwatch: () -> Unit,
    ) {
        retiring[permission.ticket] = Retiring(network, permission, unwatch)
    }

    @Synchronized fun active() = retiring.isNotEmpty()

    @Synchronized fun allows(
        ticket: Long,
        granted: Boolean,
        addresses: List<LanNetwork>,
    ): Boolean {
        val old = retiring[ticket] ?: return false
        if (granted && !old.permission.revoked && old.network in addresses) return true
        finish(ticket)
        return false
    }

    @Synchronized fun observe(
        granted: Boolean,
        addresses: List<LanNetwork>,
    ) {
        retiring.keys.toList().forEach { allows(it, granted, addresses) }
    }

    @Synchronized fun finish(ticket: Long) {
        retiring.remove(ticket)?.unwatch?.invoke()
    }

    @Synchronized fun withdraw() {
        retiring.keys.toList().forEach(::finish)
    }
}
