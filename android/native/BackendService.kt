// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import android.app.Service
import android.content.Context
import android.content.Intent
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.os.Binder
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.system.Os
import android.system.OsConstants
import android.util.Base64
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.io.File
import java.net.HttpURLConnection
import java.net.Proxy
import java.net.URI
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.Executors
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit

private const val IDLE_DELAY_MS = 2000L
private const val START_TIMEOUT_MS = 12000L
private const val START_POLL_MS = 100L
private const val SNAPSHOT_TIMEOUT_MS = 3000L
private const val CONNECT_TIMEOUT_MS = 5000
private const val POLICY_TIMEOUT_MS = 15000
private const val MIB = 1024 * 1024
private const val MAX_SUBTITLE_BYTES = 16L * MIB
private const val MAX_BRIDGE_BYTES = 34 * MIB

private fun syncCheckpointDirectory(directory: File) {
    val descriptor = Os.open(directory.absolutePath, OsConstants.O_RDONLY, 0)
    try {
        Os.fsync(descriptor)
    } finally {
        Os.close(descriptor)
    }
}

class BackendService : Service() {
    // Process binding outlives onDestroy when a timed-out service drains.
    // Access only on main, including the native worker's completion.
    private companion object {
        val progressOwner =
            CheckpointCoordinator { directory ->
                Checkpoints(AndroidCheckpointFile(directory, ::syncCheckpointDirectory))
            }
        var bindingOwner: BackendService? = null
        var waitingService: BackendService? = null
    }

    inner class LocalBinder : Binder() {
        val service get() = this@BackendService
    }

    private external fun builtInSession(
        id: String,
        video: String,
    ): Boolean

    private external fun subtitleSession(
        owner: String,
        selection: String,
        open: Boolean,
    ): Boolean

    private external fun foregroundSession(
        id: String,
        reserve: Boolean,
    ): Boolean

    private external fun serviceAlive(alive: Boolean)

    private external fun serveNative(
        directory: String,
        device: String,
    ): Boolean

    private external fun prepareMedia(): String?

    private external fun revokeMedia(key: String)

    private external fun revokeCredential(credential: String)

    private external fun fenceNetwork(): Long

    private external fun listenerPolicy(hidden: Boolean): Boolean

    private external fun stopNative()

    private external fun resolved(
        id: Long,
        addresses: String,
    )

    external fun maxArchiveBytes(): Long

    // Rust selects one policy for the picker and LAN transfers.
    @Suppress("unused")
    private fun backupHeadroomMiBForServer(): Int {
        val info = android.app.ActivityManager.MemoryInfo()
        val manager = getSystemService(android.app.ActivityManager::class.java)
        manager?.getMemoryInfo(info)
        if (manager == null || info.lowMemory) return 0
        return ((info.availMem - info.threshold) / MIB).coerceIn(0L, Int.MAX_VALUE.toLong()).toInt()
    }

    @Suppress("unused")
    private fun lanPermitted() = lan.permitted()

    internal fun permissionChanged() {
        if (!destroyed && lan.controller.monitoring && !lan.permitted()) checkLan()
    }

    @Suppress("unused")
    private fun multicast(acquire: Boolean): Boolean = lan.multicast(acquire, approved)

    internal val libraryRefresh = LibraryRefresh()

    @Suppress("unused")
    private fun resetCheckpoints() {
        runCatching { checkpoints.resetLibrary() }.onFailure { main.post { report(R.string.save_failed) } }
    }

    @Suppress("unused")
    private fun libraryReplaced(remote: Boolean) {
        main.post {
            finalSamples.clear()
            clearWatch()
            libraryRefresh.committed(remote)
        }
    }

    @Volatile private var dnsNetwork: Network? = null

    @Suppress("unused", "DEPRECATION")
    private fun lookup(
        id: Long,
        host: String,
        signal: android.os.CancellationSignal,
    ) {
        val current = dnsNetwork
        if (current == null || current != approved || current != networks.activeNetwork) {
            resolved(id, "")
            return
        }
        val callback =
            object : android.net.DnsResolver.Callback<List<java.net.InetAddress>> {
                override fun onAnswer(
                    answer: List<java.net.InetAddress>,
                    rcode: Int,
                ) {
                    if (signal.isCanceled) return
                    val valid = rcode == 0 && current == dnsNetwork && current == approved
                    resolved(id, if (valid) answer.take(64).mapNotNull { it.hostAddress }.joinToString(",") else "")
                }

                override fun onError(error: android.net.DnsResolver.DnsException) {
                    if (!signal.isCanceled) resolved(id, "")
                }
            }
        android.net.DnsResolver.getInstance().query(
            current,
            host,
            android.net.DnsResolver.FLAG_EMPTY,
            java.util.concurrent.Executor { it.run() },
            signal,
            callback,
        )
    }

    private external fun initVerifier(context: Context)

    private external fun removePassword(directory: String): Boolean

    private val main = Handler(Looper.getMainLooper())
    private val worker = Executors.newSingleThreadExecutor()
    private val journal = progressOwner.journal

    // A wedged provider must never delay Stop, grant revocation or suspension.
    // A stalled provider may occupy both transfer workers after cancellation.
    private val exportCleanup = ThreadPoolExecutor(0, 1, 30, TimeUnit.SECONDS, java.util.concurrent.SynchronousQueue())
    private val documents = ThreadPoolExecutor(0, 2, 30, TimeUnit.SECONDS, java.util.concurrent.SynchronousQueue())
    private val saves = progressOwner.saves
    private val lanes = RequestWorkers()
    private val requests = lanes.requests
    private val checkpoints by lazy { progressOwner.open(noBackupFilesDir) }
    private val directory by lazy { File(noBackupFilesDir, "torrplay").absolutePath }
    internal val lifecycle = LifecycleCoordinator()
    private val visible get() = lifecycle.visible
    private var bound = false

    @Volatile private var wanted = false

    @Volatile private var startup = 0L
    private var running = false
    private var stopping = false

    @Volatile private var failure: (() -> Unit)? = null

    private val finalSamples = FinalSampleWindow()

    @Volatile private var endpoint: Endpoint? = null
        set(value) {
            if (value == null) {
                finalSamples.retire(field?.generation, android.os.SystemClock.elapsedRealtime())
            } else {
                finalSamples.clear()
            }
            field = value
        }

    fun acceptsFinal(message: JSONObject) =
        finalSamples.accept(
            message.optString("generation"),
            message.optBoolean("final"),
            android.os.SystemClock.elapsedRealtime(),
        )

    private val networks by lazy { requireNotNull(getSystemService(ConnectivityManager::class.java)) }
    private val notification by lazy { TransferNotification(this) }
    private val transferDisplay = TransferDisplay()
    private val observer =
        ThreadPoolExecutor(1, 1, 0, TimeUnit.SECONDS, ArrayBlockingQueue(1), ThreadPoolExecutor.DiscardOldestPolicy())

    // Only the preference persists. A new service must get fresh
    // authorization before it can acquire a foreground session.
    private val preferenceId get() = lifecycle.preference
    internal val foregroundSetting get() = lifecycle.setting
    private val statsByEndpoint = EndpointStats<JSONObject>()
    private var downloadStats: JSONObject?
        get() = statsByEndpoint.read(generation)
        set(value) = statsByEndpoint.replace(generation, value)
    val foregroundId get() = lifecycle.active
    internal var ready: (() -> Unit)? = null
    internal var sessionsChanged: (() -> Unit)? = null
    private val startingForeground get() = lifecycle.promoting
    private var observing: Endpoint? = null
    private var applyingDownloads: Long? = null
    private var network: Network? = null
    private var device: String? = null
    private var metered: Boolean? = null
    private var blocked: Boolean? = null

    // Scope approval to the current connection across service restarts.
    // Android can reuse network handles after reboot. Without a boot
    // count, keep approval only for the lifetime of this service.
    private val approval by lazy { getSharedPreferences("metered", MODE_PRIVATE) }
    private val boot by lazy {
        runCatching { Settings.Global.getInt(contentResolver, Settings.Global.BOOT_COUNT) }
            .getOrNull()
            ?.takeIf { it >= 0 }
    }
    internal val lan by lazy {
        LanAccess(this, networks, boot, ::syncCheckpointDirectory) {
            approved?.takeIf { dnsNetwork == it && networkAllowed() && endpoint != null }
        }
    }
    private var consent: Long? = null

    @Volatile private var approved: Network? = null
    private var destroyed = false
    private val policyRevision get() = lifecycle.policyRevision

    private fun restoreConsent() {
        consent =
            restoredMeteredHandle(
                boot,
                approval.getInt("boot", -1),
                approval.getLong("network", 0L),
                networks.activeNetwork?.networkHandle,
            )
        if (consent == null && approval.contains("network")) forgetConsent()
    }

    private fun forgetConsent() {
        consent = null
        approval.edit().clear().apply()
    }

    private fun rememberConsent(current: Network) {
        consent = current.networkHandle
        val count = boot ?: return
        approval
            .edit()
            .putInt("boot", count)
            .putLong("network", current.networkHandle)
            .apply()
    }

    internal fun hasConsent(current: Network) = consent == current.networkHandle

    internal fun networkAllowed() = approved?.let { it == networks.activeNetwork } == true

    // Android delivers this callback on the service main handler. A network
    // replacement drains the old runtime before changing process DNS or
    // opening a socket on the new interface.
    private val changes =
        object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(next: Network) {
                if (destroyed || network == next) return
                val replacing = network != null
                network = next
                metered = null
                blocked = null
                device = null
                approved = null
                if (consent != null && !hasConsent(next)) forgetConsent()
                if (replacing) replaceNetwork()
            }

            override fun onLinkPropertiesChanged(
                current: Network,
                properties: LinkProperties,
            ) {
                if (destroyed || current != network) return
                val previous = device
                device = properties.interfaceName
                if (previous != null && device != previous) replaceNetwork()
                evaluateNetwork(properties = properties)
            }

            override fun onCapabilitiesChanged(
                current: Network,
                capabilities: NetworkCapabilities,
            ) {
                if (destroyed || current != network) return
                metered = !capabilities.hasCapability(android.net.NetworkCapabilities.NET_CAPABILITY_NOT_METERED)
                evaluateNetwork(capabilities = capabilities)
            }

            override fun onBlockedStatusChanged(
                current: Network,
                value: Boolean,
            ) {
                if (destroyed || current != network) return
                val changed = blocked != value
                blocked = value
                evaluateNetwork()
                if (changed && value) {
                    // Close every network worker synchronously, even during
                    // playback or restore. The grant clock remains independent.
                    if (bindingOwner === this@BackendService) fenceTransfers()
                    archive?.cancel()
                    if (foregroundId != null) refreshNotification(force = false)
                }
            }

            override fun onLost(previous: Network) {
                if (destroyed || previous != network) return
                network = null
                forgetConsent()
                approved = null
                interruptNetwork()
            }
        }

    private fun replaceNetwork() {
        lan.finishGoodbye()
        approved = null
        lan.controller.bindingLost()
        downloadStats = null
        if (foregroundId != null) refreshNotification()
        archive?.cancel()
        if (running && !stopping) stop()
        if (!visible && foregroundId == null) idle.run()
    }

    private fun interruptNetwork() {
        lan.finishGoodbye()
        lan.controller.bindingLost()
        if (foregroundId != null || startingForeground || preferenceId != null) lifecycle.interrupt()
        val active = foregroundId != null
        if (running && !stopping) stop()
        endForeground()
        archive?.cancel()
        if (active) interruption(R.string.network_stop)
        if (!visible) idle.run()
    }

    private fun checkLan(
        properties: LinkProperties? = null,
        capabilities: NetworkCapabilities? = null,
    ) {
        if (lan.checkBinding(network, properties, capabilities)) {
            report(R.string.lan_failed)
            endpoint?.let { reconcile(it) }
            sessionsChanged?.invoke()
        }
    }

    private fun evaluateNetwork(
        properties: LinkProperties? = null,
        capabilities: NetworkCapabilities? = null,
    ) {
        val current = network ?: return
        if (metered == true && !hasConsent(current)) {
            approved = null
            if (running || foregroundId != null) interruptNetwork()
            return
        }
        if (blocked != false || metered == null || device.isNullOrEmpty()) {
            lan.finishGoodbye()
            approved = null
            checkLan(properties, capabilities)
            if (blocked == true) lan.controller.block(foregroundId) else lan.controller.bindingLost()
            sessionsChanged?.invoke()
            return
        }
        if (current != networks.activeNetwork) {
            lan.finishGoodbye()
            approved = null
            if (bindingOwner === this) fenceTransfers()
            lan.controller.bindingLost()
            return
        }
        checkLan(properties, capabilities)
        val unblocking = approved == null
        approved = current
        if (unblocking) {
            sessionsChanged?.invoke()
            if (foregroundId != null) refreshNotification(force = false)
        }
        if (wanted && !running && !lifecycle.recovering) {
            startBackend()
        } else if (unblocking) {
            endpoint?.let {
                reconcile(it)
            }
        }
    }

    internal fun fenceTransfers(library: Boolean = false) = lifecycle.fence(fenceNetwork(), library)

    private fun showTransfers(force: Boolean = true) {
        transferDisplay.update(downloadStats, networkAllowed(), force) { stats ->
            notification.update(foregroundId, stats, stopping && running && !destroyed)
            main.post { sessionsChanged?.invoke() }
        }
    }

    private fun refreshNotification(force: Boolean = true) {
        runCatching { showTransfers(force) }.onFailure { failTransfers() }
    }

    private fun endForeground() {
        lan.controller.interrupt()
        foregroundId?.let { foregroundSession(it, false) }
        lifecycle.endSession()
        downloadStats = null
        observing = null
        refreshNotification()
    }

    private fun failTransfers() {
        if (destroyed || (!wanted && stopping)) return
        lifecycle.interrupt()
        wanted = false
        lifecycle.endSession()
        observing = null
        archive?.cancel()
        stop()
        runCatching { notification.update(null, null, running) }
        main.post { sessionsChanged?.invoke() }
        interruption(R.string.transfer_failed)
        if (!running) stopWhenReleased()
    }

    internal fun disableForeground(
        id: String?,
        done: (Boolean) -> Unit = {},
    ) {
        if (id == null || id != foregroundSetting) return done(false)
        // Withdraw grants and stop hidden work before waiting for storage.
        lifecycle.interrupt()
        lan.controller.disable(foreground = true) { saved ->
            lifecycle.disable(lifecycle.setting, saved)
            if (!saved) interruption(R.string.foreground_stop_failed)
            sessionsChanged?.invoke()
            done(saved)
        }
        if (foregroundId != null) {
            if (!visible) idle.run()
            endForeground()
        }
    }

    internal val foregroundRequests by lazy {
        ForegroundRequests(
            this,
            requests,
            { endpoint.takeIf { archive == null } },
            { stats ->
                downloadStats = stats
                runCatching { showTransfers() }.isSuccess
            },
            { hidden ->
                if (hidden) idle.run()
                endForeground()
            },
            { server, id ->
                if (lan.controller.restoring) reconcile(server)
                observe(server, id)
            },
        )
    }

    // One long poll per session. The service keeps watching through screen
    // lock and activity destruction. Neither the WebView nor a bearer token
    // is needed for these aggregate snapshots.
    private fun observe(
        server: Endpoint,
        id: String,
    ) {
        if (observing === server || destroyed) return
        observing = server
        val observedRevision = policyRevision
        observer.execute {
            val stats = runCatching { server.downloads(id, waitForChange = true) }.getOrNull()
            main.post {
                val decision = lifecycle.observation(server === endpoint && !destroyed, id, observedRevision)
                if (decision == LifecycleCoordinator.Observation.IGNORE) return@post
                observing = null
                if (decision == LifecycleCoordinator.Observation.RESTART) return@post observe(server, id)
                if (stats == null) return@post failTransfers()
                checkLan()
                downloadStats = stats
                refreshNotification(force = false)
                // A status poll must not cancel an in-flight announce. Only
                // the engine knows whether the actual allowed set changed.
                val changed =
                    stats.optBoolean("policy_changed", true) ||
                        stats.optLong("revision", -1L) != policyRevision
                if (changed && desiredPolicy() == LifecycleCoordinator.Policy.DOWNLOADS &&
                    applyingDownloads != policyRevision
                ) {
                    reconcile(server)
                }
                if (server === endpoint && foregroundId == id) observe(server, id)
            }
        }
    }

    private fun desiredPolicy() =
        lifecycle.policy(
            networkAllowed(),
            archive != null || destroyed,
            serving = lan.controller.serving,
            resuming = networkAllowed() && lan.controller.canRestore(foregroundId),
        )

    private fun reconcile(server: Endpoint) {
        if (server !== endpoint) return
        val policy = desiredPolicy()
        if (policy == LifecycleCoordinator.Policy.WAIT) return
        val downloads = policy == LifecycleCoordinator.Policy.DOWNLOADS
        val stage = policy == LifecycleCoordinator.Policy.STAGE_LIBRARY
        val id = foregroundId
        // Allocate on main, before queueing. A delayed request cannot reopen
        // sockets after another detach, network block, handoff or Stop.
        val revision = fenceTransfers(library = stage || policy == LifecycleCoordinator.Policy.LIBRARY)
        applyingDownloads = revision.takeIf { downloads }
        lanes.policies.execute {
            if (!lifecycle.accepts(endpoint === server, revision) || !networkAllowed()) return@execute
            val result =
                runCatching {
                    if (downloads) {
                        server.downloads(requireNotNull(id), revision)
                        Unit
                    } else {
                        server
                            .transfers(
                                revision,
                                policy == LifecycleCoordinator.Policy.SUSPEND,
                                stageLibrary = stage,
                            )
                    }
                }
            main.post {
                if (!lifecycle.accepts(endpoint === server, revision)) return@post
                applyingDownloads = null
                if (result.isFailure) {
                    failTransfers()
                } else {
                    lifecycle.acknowledge(revision)
                    if (stage || (policy == LifecycleCoordinator.Policy.LIBRARY && lan.controller.restoring)) {
                        resumeListener(server, id, revision, stage)
                    }
                    if (id != null && id == foregroundId) observe(server, id)
                    if (visible && networkAllowed()) ready?.invoke()
                }
            }
        }
    }

    // A blocked session may lose its address, permission or port. Hidden
    // transfers stay fenced until the revalidated listener owns this revision.
    private fun resumeListener(
        server: Endpoint,
        id: String?,
        revision: Long,
        staged: Boolean,
    ) {
        if (lan.controller.restore(id, if (staged) revision else 0)) return
        if (staged) reconcile(server)
        report(R.string.lan_failed)
    }

    private val alerts by lazy {
        val prefs = getSharedPreferences("alerts", MODE_PRIVATE)
        ServiceAlerts({ prefs.getString(it, null) }, { key, value ->
            prefs.edit().putString(key, value).apply()
        })
    }

    private fun interruption(
        resource: Int,
        urgent: Boolean = true,
    ) {
        if (visible) {
            android.widget.Toast
                .makeText(this, resource, android.widget.Toast.LENGTH_LONG)
                .show()
        } else {
            alerts.remember(getString(resource), urgent)
        }
    }

    internal fun report(resource: Int) {
        main.post { interruption(resource, false) }
    }

    // The foreground service owns grants. The launch callback exists only
    // until ACTION_VIEW returns, with no player lifecycle after dispatch.
    fun launchExternal(
        request: JSONObject,
        current: () -> Boolean,
        launch: (android.content.Intent) -> Unit,
        reply: (Boolean) -> Unit,
    ) {
        val server = endpoint
        val id = foregroundId
        if (id == null || server == null || !current() || !foregroundSession(id, true)) return reply(false)
        val revision = policyRevision
        ExternalPlayback(requests, main, ::prepareMedia, ::revokeMedia).launch(
            server,
            request,
            id,
            { current() && foregroundId == id && endpoint === server && policyRevision == revision },
            launch,
            reply,
        )
    }

    private var choiceLoaded = false

    override fun onCreate() {
        super.onCreate()
        System.loadLibrary("torrplay_android")
        serviceAlive(true)
        restoreConsent()
        lan.initialize {
            if (!destroyed) {
                if (lan.controller.choice.foreground) lifecycle.restorePreference()
                choiceLoaded = true
                evaluateNetwork()
            }
        }
        networks.registerDefaultNetworkCallback(changes, main)
    }

    val generation get() = endpoint?.generation

    override fun onBind(intent: Intent): LocalBinder {
        bound = true
        return LocalBinder()
    }

    override fun onUnbind(intent: Intent): Boolean {
        bound = false
        expireUnclaimed()
        return false
    }

    private fun stopWhenReleased() {
        lifecycle.releaseIfIdle { stopSelf() }
    }

    private fun expireUnclaimed() {
        if (!destroyed && lifecycle.unclaimed(bound, wanted, running)) {
            stopWhenReleased()
        }
    }

    override fun onStartCommand(
        intent: Intent?,
        flags: Int,
        startId: Int,
    ): Int {
        if (intent?.action == "disableForeground") {
            if (intent.identifier == foregroundId) disableForeground(intent.identifier)
            expireUnclaimed()
        } else {
            // A launch can disappear before onServiceConnected or fail to bind.
            main.postDelayed({ expireUnclaimed() }, IDLE_DELAY_MS)
        }
        return START_NOT_STICKY
    }

    override fun onTimeout(
        startId: Int,
        fgsType: Int,
    ) {
        alerts.remember(getString(R.string.session_timeout), true)
        lifecycle.interrupt()
        idle.run()
        endForeground()
        notification.update(null, null)
        stopWhenReleased()
    }

    fun attach(
        approved: Network?,
        onFailure: () -> Unit,
    ) {
        if (endpoint != null) finalSamples.clear()
        lifecycle.attach()
        // Handler time stops during deep sleep. Check elapsed time before
        // a returning activity can wait on a stalled provider.
        archive?.let(::checkArchiveDeadline)
        if (approved != null && approved == networks.activeNetwork) rememberConsent(approved)
        alerts.take()?.let {
            android.widget.Toast
                .makeText(this, it, android.widget.Toast.LENGTH_LONG)
                .show()
        }
        main.removeCallbacks(idle)
        wanted = true
        failure = onFailure
        evaluateNetwork()
        endpoint?.let {
            if (lan.controller.serving && networkAllowed() && listenerPolicy(hidden = false)) {
                ready?.invoke()
            } else if (archive == null) {
                reconcile(it)
            } else if (networkAllowed()) {
                ready?.invoke()
            }
        }
    }

    private fun startBackend() {
        val current = approved ?: return
        val iface = device ?: return
        if (!choiceLoaded || lifecycle.recovering) return
        if (destroyed || running || !wanted) return
        if (!networkAllowed()) return
        if (bindingOwner != null) {
            waitingService = this
            return
        }
        // Bind DNS and new sockets before creating the runtime. The engine
        // also binds its peer and discovery sockets to this exact interface.
        if (!runCatching { networks.bindProcessToNetwork(current) }.getOrDefault(false)) {
            failTransfers()
            failure?.invoke()
            return
        }
        bindingOwner = this
        dnsNetwork = current
        running = true
        applyingDownloads = null
        worker.execute {
            val ok =
                runCatching {
                    initVerifier(applicationContext)
                    serveNative(directory, iface)
                }.getOrDefault(false)
            main.post {
                backendStopped(ok)
            }
        }
    }

    private fun backendStopped(ok: Boolean) {
        lan.finishGoodbye()
        lan.controller.interrupt()
        if (bindingOwner === this) {
            dnsNetwork = null
            networks.bindProcessToNetwork(null)
            bindingOwner = null
            val waiting = waitingService
            waitingService = null
            if (waiting != null && !waiting.destroyed) waiting.evaluateNetwork()
        }
        endpoint = null
        observing = null
        running = false
        val requestedStop = stopping
        stopping = false
        if (requestedStop && !destroyed) refreshNotification()
        if (destroyed) return
        if (!ok || (!requestedStop && wanted && foregroundId != null)) {
            if (lifecycle.backendFailed()) interruption(R.string.transfer_failed)
            wanted = false
            endForeground()
            lifecycle.finishRecovery(false)
            failure?.invoke()
        }
        lifecycle.backendStopped(wanted, ::removeStoredPassword, ::evaluateNetwork, ::stopWhenReleased)
    }

    // Called from the native worker after the private listener has been bound.
    @Suppress("unused")
    fun listening(
        port: Int,
        secret: String,
    ) {
        main.post {
            if (bindingOwner !== this) return@post
            // Stop may have arrived before serveNative published its handle.
            if (destroyed || stopping || !wanted || !networkAllowed()) {
                stop()
            } else {
                val server =
                    Endpoint(port, secret, checkpoints) { failed, revision ->
                        // A failed pause or lost reply cannot prove containment.
                        // Shut this generation down rather than restoring peers.
                        main.post { if (lifecycle.accepts(failed === endpoint, revision)) failTransfers() }
                    }
                val attempt = ++startup
                lanes.readiness.execute {
                    val ready = server.awaitReady { wanted && attempt == startup }
                    main.post {
                        if (attempt == startup && wanted && !stopping) {
                            if (ready) {
                                endpoint = server
                                reconcile(server)
                            } else {
                                failTransfers()
                                failure?.invoke()
                            }
                        }
                    }
                }
            }
        }
    }

    fun recoveryBlocked() = lan.controller.saving || lifecycle.recoveryBlocked(archive != null)

    fun recover(done: (Boolean) -> Unit) {
        lan.controller.disable(foreground = true) { saved ->
            if (destroyed || recoveryBlocked()) return@disable done(false)
            lifecycle.disable(lifecycle.setting, saved)
            sessionsChanged?.invoke()
            if (!saved) return@disable done(false)
            lifecycle.beginRecovery(done)
            if (running) stop() else removeStoredPassword()
        }
    }

    private fun removeStoredPassword() {
        worker.execute {
            val success = runCatching { removePassword(directory) }.getOrDefault(false)
            main.post {
                if (destroyed) return@post
                lifecycle.finishRecovery(success)
                if (wanted) failure?.let { attach(null, it) } else stopWhenReleased()
            }
        }
    }

    fun clearWatch() {
        endpoint?.let { it.checkpoints.attempts.detach(it.generation) }
        builtInSession("", "")
    }

    fun pickerHidden() {
        lifecycle.detach()
        // Keep a suspended backend for the picker only while its task exists.
        if (archive == null) idle.run()
    }

    fun detach(immediate: Boolean) {
        if (!immediate) finalSamples.retire(generation, android.os.SystemClock.elapsedRealtime())
        lifecycle.detach()
        clearWatch()
        failure = null
        main.removeCallbacks(idle)
        archive?.cancel()
        val server = endpoint
        if (immediate) {
            if (running) stop()
            endForeground()
            idle.run()
            return
        }
        if (server != null && archive == null) {
            if (lan.controller.serving &&
                !listenerPolicy(hidden = true)
            ) {
                lan.controller.interrupt()
            }
            if (!lan.controller.serving) reconcile(server)
            if (foregroundId == null) main.postDelayed(idle, IDLE_DELAY_MS)
        } else if (foregroundId == null) {
            idle.run()
        }
    }

    private val idle =
        Runnable {
            approved = null
            wanted = false
            if (running) stop() else stopWhenReleased()
        }

    private fun stop() {
        lan.controller.interrupt()
        startup++
        lifecycle.invalidate()
        stopping = true
        endpoint = null
        if (bindingOwner === this) stopNative()
    }

    override fun onDestroy() {
        lan.finishGoodbye()
        destroyed = true
        if (waitingService === this) waitingService = null
        endForeground()
        observer.shutdownNow()
        main.removeCallbacks(idle)
        wanted = false
        if (running) stop()
        archive?.cancel()
        documents.shutdownNow()
        exportCleanup.shutdown()
        lanes.shutdown()
        worker.shutdown()
        networks.unregisterNetworkCallback(changes)
        serviceAlive(false)
        super.onDestroy()
    }

    @Volatile internal var archive: ArchiveTransfer? = null
        private set

    internal fun signingOut(credential: String) {
        // The WebView can detach before the token DELETE completes.
        lifecycle.signedOut(credential)
        if (credential.isNotEmpty()) revokeCredential(credential)
        archive?.cancel(credential)
    }

    internal fun beginArchive(
        message: JSONObject,
        deadline: ArchiveDeadline,
        pick: () -> Unit,
        reply: (JSONObject) -> Unit,
    ) {
        val server = endpoint
        val busy = lan.controller.saving || archive != null || foregroundId != null || startingForeground
        if (server == null || server.generation != message.optString("generation") || busy || !networkAllowed()) {
            reply(archiveConflict(foreground = foregroundId != null))
            return
        }
        if (deadline.expired || !lanes.acceptsArchive) {
            reply(JSONObject().put("status", if (deadline.expired) 499 else 503))
            return
        }
        val task = ArchiveTransfer(this, server, message, deadline, reply)
        archive = task
        checkArchiveDeadline(task)
        if (archive !== task) return
        val revision = fenceTransfers()
        lanes.archivePreparation.execute {
            val ready = runCatching { server.transfers(revision, true) }.isSuccess
            main.post {
                val current = ready && task === archive && lifecycle.accepts(endpoint === server, revision)
                if (current && !task.cancelled && networkAllowed()) {
                    runCatching { pick() }.onFailure { finishArchive(task, 502) }
                } else {
                    finishArchive(task, 503)
                }
            }
        }
    }

    internal fun progress(
        task: ArchiveTransfer,
        count: Long,
    ) {
        main.post {
            if (archive === task &&
                !task.cancelled
            ) {
                task.reply(JSONObject().put("status", 102).put("transferred", count))
            }
        }
    }

    internal fun selected(
        task: ArchiveTransfer,
        uri: android.net.Uri?,
    ) {
        val current = archive === task && !task.cancelled && visible
        if (!current || !networkAllowed() || task.server !== endpoint) {
            if (!task.restore && uri?.scheme == "content") {
                discardExport(
                    exportCleanup,
                    { cleanup, delay -> main.postDelayed(cleanup, delay) },
                    { task.deleteOutput(uri) },
                ) { report(R.string.partial_zip) }
            }
            finishArchive(task, 499)
            return
        }
        if (uri == null || uri.scheme != "content") {
            finishArchive(task, 499)
            return
        }
        if (task.restore) task.revision = fenceTransfers() else task.selectedExport()
        try {
            documents.execute {
                val result = task.transfer(uri)
                main.post { finishArchive(task, result) }
            }
        } catch (_: java.util.concurrent.RejectedExecutionException) {
            rejectedTransfer(
                task.restore,
                exportCleanup,
                { cleanup, delay -> main.postDelayed(cleanup, delay) },
                { task.deleteOutput(uri) },
            ) { status -> main.post { finishArchive(task, status) } }
        }
    }

    private fun checkArchiveDeadline(task: ArchiveTransfer) {
        if (archive !== task) return
        main.removeCallbacksAndMessages(task)
        val status = task.expiredStatus
        if (status == null) {
            val whenDue = android.os.SystemClock.uptimeMillis() + task.deadline.remaining
            main.postAtTime({ checkArchiveDeadline(task) }, task, whenDue)
        } else {
            task.cancel()
            finishArchive(task, status)
        }
    }

    private fun finishArchive(
        task: ArchiveTransfer,
        status: Int,
    ) {
        if (archive !== task) return
        // The original WebView may be gone when the provider finally replies.
        if (status == 424) report(R.string.partial_zip)
        main.removeCallbacksAndMessages(task)
        archive = null
        val result = archiveResult(status, task.submitted, task.capacityReason)
        if (status == 204 || result.optBoolean("uncertain")) {
            report(if (status == 204) R.string.restored else R.string.restore_uncertain)
            // Drain the old backend and its write lane before opening the store
            // again. No readiness poll can make the old generation usable.
            if (task.server === endpoint) stop()
        }
        task.reply(result)
        // An obsolete provider may be the last thing holding a replacement
        // generation suspended. Reconcile only the current service policy.
        if (!visible && foregroundId == null) {
            idle.run()
        } else {
            endpoint?.let { reconcile(it) }
        }
    }

    internal fun scheduleSave(
        server: Endpoint,
        message: JSONObject,
        receipt: WriterReceipt,
        reply: ((JSONObject) -> Unit)? = null,
    ) {
        server.checkpoints.submitRecorded(
            server,
            message,
            receipt,
            saves,
            { endpoint === server },
            { main.post(it) },
        ) { outcome ->
            if (outcome != SaveOutcome.CONFIRMED) report(R.string.save_failed)
            reply?.invoke(JSONObject().put("status", outcome.status))
        }
    }

    private val recovery =
        CheckpointRecovery(
            saves,
            main,
            { endpoint },
            { visible },
            { archive != null },
            { report(R.string.save_failed) },
        )

    // This is a local journal acknowledgment only. No network or bridge
    // authority is restored by accepting a late sample.
    fun deferCheckpoint(
        message: JSONObject,
        reply: (JSONObject) -> Unit,
    ) {
        try {
            journal.execute {
                val outcome =
                    runCatching {
                        checkpoints.defer(message)
                        SaveOutcome.JOURNALED
                    }.getOrElse { if (it is StaleWriter) SaveOutcome.STALE else SaveOutcome.UNKNOWN }
                if (outcome != SaveOutcome.JOURNALED) report(R.string.save_failed)
                main.post { reply(JSONObject().put("status", outcome.status)) }
            }
        } catch (_: java.util.concurrent.RejectedExecutionException) {
            report(R.string.save_failed)
            reply(JSONObject().put("status", 503))
        }
    }

    private fun processRequest(
        server: Endpoint,
        message: JSONObject,
        staged: TorrentImport?,
        reply: (JSONObject) -> Unit,
    ): JSONObject? {
        val action = message.optString("action")
        val failed = JSONObject().put("status", 503)
        return runCatching {
            check(server === endpoint || action == "checkpoint")
            when (action) {
                "recoverProgress" -> {
                    if (message.has("path")) {
                        recovery.recoverPath(server, message, reply)
                        return null
                    }
                    recovery.resume(server, message)
                    JSONObject().put("status", 204).put("journalClear", server.checkpoints.journalClear())
                }

                "checkpoint" -> {
                    val receipt = server.checkpoints.record(message)
                    scheduleSave(server, message, receipt, reply)
                    return null
                }

                "promoted" -> {
                    server.checkpoints.promoted(
                        message.getString("torrent"),
                        message.getString("hash"),
                        message.optBoolean("uncertainPromotions"),
                    )
                    JSONObject().put("status", 204)
                }

                else -> {
                    server.request(message, staged = staged)
                }
            }
        }.getOrElse {
            if (action == "checkpoint") report(R.string.save_failed)
            if (it is StaleWriter) JSONObject().put("status", SaveOutcome.STALE.status) else failed
        }
    }

    private fun permitsRequest(message: JSONObject): Boolean {
        val release = message.localRelease()
        if (message.optString("grant") == "external" ||
            !lifecycle.permitsDuringArchive(archive != null, release)
        ) {
            return false
        }
        return (networkAllowed() || release)
    }

    private fun releaseWatchResource(
        action: String,
        owner: String,
        selection: String,
    ): Boolean {
        when (action) {
            "cancelSubtitle" -> subtitleSession(owner, selection, false)
            "endWatch" -> if (owner.isNotEmpty()) builtInSession(owner, "")
            else -> return false
        }
        return true
    }

    internal fun dispatch(
        message: JSONObject,
        reply: (JSONObject) -> Unit,
        staged: TorrentImport?,
    ) {
        val server = endpoint
        val failed = JSONObject().put("status", 503)
        val action = message.optString("action")
        if (server == null || server.generation != message.optString("generation")) {
            reply(JSONObject().put("status", 410))
            return
        }
        val owner = message.optString("owner")
        val selection = message.optString("selection")
        if (releaseWatchResource(action, owner, selection)) {
            reply(JSONObject().put("status", 204))
            return
        }
        if (!permitsRequest(message)) {
            reply(failed)
            return
        }
        val video = message.optString("grant") == "video"
        val subtitle = message.optString("grant") == "subtitle"
        if ((video && !builtInSession(owner, message.optString("path"))) ||
            (subtitle && !subtitleSession(owner, selection, true))
        ) {
            reply(failed)
            return
        }
        if (action == "snapshot") {
            server.checkpoints.openWatch(
                server,
                message,
                WatchExecutors(journal, saves, requests),
                { timeout -> main.postDelayed({ timeout() }, SNAPSHOT_TIMEOUT_MS) },
                { server === endpoint && visible },
            ) { result ->
                main.post { reply(if (server === endpoint) result else failed) }
            }
            return
        }
        try {
            val executor =
                when (action) {
                    "checkpoint", "promoted", "recoverProgress" -> journal
                    else -> requests
                }
            executor.execute {
                val result = processRequest(server, message, staged, reply) ?: return@execute
                main.post {
                    reply(if (endpoint === server) result else failed)
                }
            }
        } catch (_: java.util.concurrent.RejectedExecutionException) {
            if (video) builtInSession(owner, "")
            if (subtitle) subtitleSession(owner, selection, false)
            reply(failed)
        }
    }
}

internal class Endpoint(
    port: Int,
    private val secret: String,
    val checkpoints: Checkpoints,
    private val failed: (Endpoint, Long) -> Unit,
) : CheckpointApi {
    override fun checkpointRequest(call: JSONObject) = request(call, timeout = 4000)

    override val generation =
        java.util.UUID
            .randomUUID()
            .toString()
    private val origin = "http://127.0.0.1:$port"

    fun connection(
        path: String,
        method: String,
        timeout: Int,
    ): HttpURLConnection {
        val connection = URI(origin + path).toURL().openConnection(Proxy.NO_PROXY) as HttpURLConnection
        connection.instanceFollowRedirects = false
        connection.useCaches = false
        connection.connectTimeout = CONNECT_TIMEOUT_MS
        connection.readTimeout = timeout
        connection.requestMethod = method
        connection.setRequestProperty("X-TorrPlay-Bridge", secret)
        return connection
    }

    // A healthy listener can return 503 for the entire disk recheck.
    // Bound transport failures independently of recovery time.
    fun awaitReady(current: () -> Boolean): Boolean {
        var deadline = android.os.SystemClock.elapsedRealtime() + START_TIMEOUT_MS
        while (current() && android.os.SystemClock.elapsedRealtime() < deadline) {
            val status =
                runCatching {
                    val link = connection("/readyz", "GET", 1000)
                    try {
                        link.responseCode
                    } finally {
                        link.disconnect()
                    }
                }.getOrNull()
            if (status == 200) return true
            if (status == 503) deadline = android.os.SystemClock.elapsedRealtime() + START_TIMEOUT_MS
            Thread.sleep(START_POLL_MS)
        }
        return false
    }

    fun authorizedDownloads(
        id: String,
        message: JSONObject,
    ): JSONObject? =
        runCatching {
            val snapshot = downloads(id)
            val auth =
                request(
                    JSONObject()
                        .put("method", "GET")
                        .put("path", "/api/v1/settings")
                        .put("headers", message.getJSONObject("headers")),
                    timeout = 5000,
                )
            check(auth.getInt("status") == 200)
            snapshot
        }.getOrNull()

    fun downloads(
        id: String,
        revision: Long? = null,
        waitForChange: Boolean = false,
    ): JSONObject {
        val restrict = revision != null
        val link = connection("/android-transfers", if (restrict) "PUT" else "GET", POLICY_TIMEOUT_MS)
        try {
            link.setRequestProperty("X-TorrPlay-Downloads", id)
            if (restrict) link.setRequestProperty("X-TorrPlay-Revision", revision.toString())
            if (waitForChange) link.setRequestProperty("X-TorrPlay-Wait", "1")
            check(link.responseCode == 200)
            return link.inputStream.bufferedReader().use { JSONObject(it.readText()) }
        } finally {
            link.disconnect()
        }
    }

    private class Superseded : Exception()

    fun transfers(
        revision: Long,
        restrict: Boolean,
        preserve: Boolean = false,
        stageLibrary: Boolean = false,
    ) {
        val link = connection("/android-transfers", if (restrict) "PUT" else "DELETE", POLICY_TIMEOUT_MS)
        var accepted = false
        try {
            link.setRequestProperty("X-TorrPlay-Revision", revision.toString())
            if (preserve) link.setRequestProperty("X-TorrPlay-Preserve", "1")
            if (stageLibrary) link.setRequestProperty("X-TorrPlay-Stage-Library", "1")
            val code = link.responseCode
            accepted = code == 204 || code == 409
            if (code == 409) throw Superseded()
            check(code == 204)
        } finally {
            if (!accepted) failed(this, revision)
            link.disconnect()
        }
    }

    private fun prepareImage(message: JSONObject) {
        val id = message.getString("resource")
        require(id.matches(Regex("[A-Za-z0-9_-]{1,128}")))
        val path =
            when (message.getString("kind")) {
                "avatar" -> "/api/v1/profiles/$id/avatar"
                "poster" -> "/api/v1/torrents/$id/poster"
                else -> error("Invalid image kind")
            }
        message.put("path", path).put("method", "GET")
    }

    private fun writeRequest(
        connection: HttpURLConnection,
        message: JSONObject,
        headers: JSONObject,
        method: String,
        path: String,
        staged: TorrentImport?,
    ) {
        for (name in listOf("accept", "authorization", "content-type", "if-match", "if-none-match")) {
            if (headers.has(name)) connection.setRequestProperty(name, headers.getString(name))
        }
        if (message.has("grant")) {
            require(method == "HEAD")
            connection.setRequestProperty("X-TorrPlay-Session", message.getString("owner"))
            connection.setRequestProperty("X-TorrPlay-Grant", message.getString("grant"))
            if (message.getString("grant") == "external") {
                connection.setRequestProperty("X-TorrPlay-Ticket", message.getString("ticket"))
            }
            if (message.getString("grant") == "subtitle") {
                connection.setRequestProperty("X-TorrPlay-Selection", message.getString("selection"))
            }
        }
        if (headers.has("x-torrplay-import")) {
            require(
                method == "POST" && !message.has("body") &&
                    (path == "/api/v1/torrents" || path == "/api/v1/torrent-previews"),
            )
            requireNotNull(staged).upload(
                headers.getString("x-torrplay-import"),
                path == "/api/v1/torrents",
                headers.optString("x-torrplay-retention"),
                headers.optString("x-torrplay-storage"),
            ) { boundary, size ->
                connection.setRequestProperty("Content-Type", "multipart/form-data; boundary=$boundary")
                connection.doOutput = true
                connection.setFixedLengthStreamingMode(size)
                connection.outputStream
            }
        } else if (message.has("body")) {
            val bytes = Base64.decode(message.getString("body"), Base64.NO_WRAP)
            require(bytes.size <= MAX_BRIDGE_BYTES)
            connection.doOutput = true
            connection.setFixedLengthStreamingMode(bytes.size)
            connection.outputStream.use { it.write(bytes) }
        }
    }

    private fun readResponse(
        connection: HttpURLConnection,
        message: JSONObject,
        method: String,
        path: String,
        status: Int,
    ): JSONObject {
        val result = JSONObject().put("status", status)
        val returned = JSONObject()
        for (name in listOf("content-type", "etag", "location", "retry-after", "content-disposition")) {
            connection.getHeaderField(name)?.let { returned.put(name, it) }
        }
        result.put("headers", returned)
        if (message.has("grant") && status == 204) {
            val key = requireNotNull(connection.getHeaderField("X-TorrPlay-Grant"))
            result.put("url", "$origin/android-media/$key")
        }
        if (method != "HEAD" && status !in listOf(204, 304)) {
            val input = if (status >= 400) connection.errorStream else connection.inputStream
            input?.use { result.put("body", encodedBody(it, path)) }
        }
        return result
    }

    private fun encodedBody(
        input: java.io.InputStream,
        path: String,
    ): String {
        val bytes = ByteArrayOutputStream()
        val buffer = ByteArray(16384)
        val limit = if (path.endsWith("/poster") || path.endsWith("/avatar")) 1 else 8
        while (true) {
            val read = input.read(buffer)
            if (read < 0) break
            require(bytes.size() + read <= limit * MIB)
            bytes.write(buffer, 0, read)
        }
        return Base64.encodeToString(bytes.toByteArray(), Base64.NO_WRAP)
    }

    fun request(
        message: JSONObject,
        timeout: Int = 30000,
        staged: TorrentImport? = null,
    ): JSONObject {
        if (message.optString("action") == "image") prepareImage(message)
        val path = message.getString("path")
        val method = message.getString("method")
        require(method in listOf("GET", "HEAD", "POST", "PUT", "PATCH", "DELETE"))
        require(
            path.startsWith("/api/v1/") || path == "/api/v1" || path == "/readyz" ||
                (method == "DELETE" && path.matches(Regex("/android-media/[0-9a-f]{64}"))),
        )
        require(path.none { it <= ' ' || it == '\\' || it == '#' })
        if (message.has("grant") && message.getString("grant") == "subtitle") {
            require(path.matches(Regex("/api/v1/torrents/[A-Za-z0-9_-]+/files/[A-Za-z0-9_-]+/content")))
            val file =
                request(
                    JSONObject()
                        .put("method", "GET")
                        .put("path", path.removeSuffix("/content"))
                        .put("headers", message.getJSONObject("headers")),
                )
            if (file.getInt("status") != 200) return file
            val metadata = JSONObject(String(Base64.decode(file.getString("body"), Base64.DEFAULT)))
            val names = metadata.getJSONArray("path")
            require(
                names.getString(names.length() - 1).substringAfterLast('.', "").lowercase() in
                    listOf("srt", "ssa", "ass", "vtt"),
            )
            require(metadata.getLong("size_bytes") in 0L..MAX_SUBTITLE_BYTES)
        }
        val url = URI(origin + path).toURL()
        require(url.host == "127.0.0.1" && url.path == path.substringBefore('?'))
        // Archives need a streaming document provider, never a bridge message.
        require(url.path != "/api/v1/backup")
        val connection = connection(path, method, timeout)
        try {
            val headers = message.getJSONObject("headers")
            writeRequest(connection, message, headers, method, path, staged)
            val status = connection.responseCode
            if (headers.has("x-torrplay-import") && path == "/api/v1/torrents") {
                requireNotNull(staged).complete(status)
            }
            return readResponse(connection, message, method, url.path, status)
        } finally {
            connection.disconnect()
        }
    }
}
