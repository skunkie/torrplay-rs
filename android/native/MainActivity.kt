// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import android.app.AlertDialog
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.content.res.Configuration
import android.hardware.biometrics.BiometricManager
import android.hardware.biometrics.BiometricPrompt
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.CancellationSignal
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.SystemClock
import android.provider.DocumentsContract
import android.view.ContextThemeWrapper
import android.view.View
import android.view.WindowInsets
import android.webkit.WebView
import android.widget.Button
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.Toast
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.webkit.WebViewCompat
import androidx.webkit.WebViewFeature
import org.json.JSONObject
import java.lang.ref.WeakReference

private const val DUPLICATE_INTENT_MS = 2000L
private const val IMPORT_LIFETIME_MS = 15 * 60 * 1000L
private const val IMPORT_TIMEOUT_MS = 30000L
private const val INITIAL_FALLBACK_MS = 1500L
private const val RECONNECT_FALLBACK_MS = 5000L
private const val MAX_BIND_ATTEMPTS = 100
private const val RETRY_MS = 150L
private const val PROMPT_TIMEOUT_MS = 35000L
private const val LAN_CONFIRMATION_MS = 120000L
private const val CONFIRMATION_MS = 5000L

private const val ORIGIN = "https://tauri.localhost"
private const val AUTH =
    BiometricManager.Authenticators.BIOMETRIC_STRONG or
        BiometricManager.Authenticators.DEVICE_CREDENTIAL

class MainActivity :
    TauriActivity(),
    ServiceConnection {
    private val networks by lazy { requireNotNull(getSystemService(ConnectivityManager::class.java)) }
    private val main = Handler(Looper.getMainLooper())
    private var incoming = newInbox(ImportDelivery())
    private val delivery get() = incoming.delivery
    private val imports get() = incoming.files
    private var inboxSaved = false
    private val reading = ImportRead<DocumentIO>(main::removeCallbacksAndMessages, DocumentIO::cancel)
    private var dialogContext: Context = this

    private fun newInbox(delivery: ImportDelivery): PendingImport {
        val handler = main
        return PendingImport(delivery, handler::removeCallbacksAndMessages) { key, expire ->
            handler.postDelayed(expire, key, IMPORT_LIFETIME_MS)
        }
    }

    private var offered: Uri? = null
    private var lastAccepted: Uri? = null
    private var acceptedAt = 0L
    private var openDialog: AlertDialog? = null
    private var confirmation: String? = null
    private var confirmUntil = 0L
    private val pendingPlayer = PendingPlayer()
    private var afterPermission: (() -> Unit)? = null
    private val notification =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) {
            val proceed = afterPermission
            afterPermission = null
            // Denial still permits playback with the in-app Stop control.
            proceed?.invoke()
        }
    private var web: WebView? = null
    private val player = PlayerFullscreen(this) { stopBar != null }
    internal val fullscreen = player.session
    private val libraryView = LibraryRefresh.process.View()
    private var service: BackendService? = null
    private var bound = false
    private var visible = false
    private var stopBar: LinearLayout? = null
    private var settingsAvailable = false
    private var fallback = false
    private val showFallback =
        Runnable {
            fallback = true
            settingsAvailable = false
            service?.sessionsChanged?.invoke()
        }
    private var attached = false
    private val meteredPrompt = MeteredPrompt<Network>()
    private val attachmentPrompts = AttachmentPrompts()
    private val archivePrompt = ActivityPrompt()
    private val foregroundPrompt = ActivityPrompt()
    private var attachment = 0L
    private var lateWriter: BackendService? = null
    private var archivePicker = ArchivePicker<ArchiveTransfer>()
    private val picker =
        registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
            val epoch = attachment
            val uri = if (result.resultCode == RESULT_OK) result.data?.data else null
            main.post(
                archivePicker.delivery(
                    current = { attached && visible && !isFinishing && epoch == attachment && service === it.service },
                    selected = { task, current ->
                        if (!current) task.cancel(reason = ArchiveStop.BACKGROUND)
                        task.service.selected(task, uri, result.resultCode == RESULT_CANCELED)
                    },
                    discard = { if (uri?.scheme == "content") discardCanceledExport(uri) },
                ),
            )
        }
    private val torrentPicker =
        registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
            val uri = result.data?.data
            if (delivery.consume() && result.resultCode == RESULT_OK && uri?.scheme == "content") {
                readTorrent(uri, ++delivery.generation)
            }
        }
    private var prompt: CancellationSignal? = null
    private val changes =
        object : ConnectivityManager.NetworkCallback() {
            override fun onCapabilitiesChanged(
                network: Network,
                capabilities: NetworkCapabilities,
            ) {
                runOnUiThread { connect() }
            }

            override fun onLost(network: Network) {
                runOnUiThread {
                    connect()
                }
            }

            override fun onBlockedStatusChanged(
                network: Network,
                blocked: Boolean,
            ) {
                // Unblocking can reveal a metered default without a change
                // to capabilities. Recheck consent against the live default.
                runOnUiThread { connect() }
            }
        }

    override val handleBackNavigation = true

    private external fun activityCreated()

    private fun discardCanceledExport(uri: Uri) {
        val app = applicationContext
        val handler = main
        discardExport(
            documentWorkers.cleanup,
            { task, delay -> handler.postDelayed(task, delay) },
            { DocumentsContract.deleteDocument(app.contentResolver, uri) },
        ) {
            handler.post { ServiceMessages(app).report(ServiceNotice.PARTIAL_ZIP) }
        }
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        archivePicker.export?.let { outState.putBoolean("archiveExport", it) }
        inboxSaved = true
        outState.putString("importKey", incoming.key)
        outState.putBoolean("awaitingImport", delivery.inbox != null || reading.pending)
        delivery.ticket?.let {
            outState.putLong("torrentTicket", it)
            outState.putLong("torrentGeneration", delivery.generation)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        if (savedInstanceState?.containsKey("archiveExport") == true) {
            archivePicker = ArchivePicker(savedInstanceState.getBoolean("archiveExport"))
        }
        val restored = PendingImport.restore(savedInstanceState?.getString("importKey"))
        if (restored != null) {
            incoming = restored
        } else if (savedInstanceState?.containsKey("torrentTicket") == true) {
            incoming =
                newInbox(
                    ImportDelivery(
                        savedInstanceState.getLong("torrentGeneration"),
                        savedInstanceState.getLong("torrentTicket"),
                    ),
                )
        }
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        activityCreated()
        // Wry installs the WebView as the content frame's child. Inset the
        // frame so CSS viewport units and fixed controls see the usable area.
        val frame = requireViewById<View>(android.R.id.content)
        frame.setOnApplyWindowInsetsListener { view, insets ->
            // Desktop window controls stay visible even in immersive mode.
            val types =
                fullscreen.insetTypes(
                    systemBars = WindowInsets.Type.systemBars(),
                    captionBar = WindowInsets.Type.captionBar(),
                    cutout = WindowInsets.Type.displayCutout(),
                    ime = WindowInsets.Type.ime(),
                )
            val safe = insets.getInsets(types)
            view.setPadding(safe.left, safe.top, safe.right, safe.bottom)
            web?.let { player.applyCutout(it, insets.getInsets(WindowInsets.Type.displayCutout()), safe) }
            WindowInsets.CONSUMED
        }
        frame.requestApplyInsets()
        if (savedInstanceState == null) receive(intent)
        if (restored == null && savedInstanceState?.getBoolean("awaitingImport") == true) {
            Toast.makeText(dialogContext, R.string.reopen_import, Toast.LENGTH_LONG).show()
        }
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        enableEdgeToEdge()
        fullscreen.refresh()
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        receive(intent)
    }

    private fun receive(intent: Intent) {
        if (intent.action != Intent.ACTION_VIEW) return
        val uri = intent.data ?: return
        if (uri.scheme == "magnet" && !fitsMagnetLimit(uri.toString())) {
            Toast.makeText(dialogContext, R.string.invalid_magnet, Toast.LENGTH_LONG).show()
            return
        }
        if (uri.scheme != "magnet" && uri.scheme != "content") return
        if (uri == offered ||
            (
                uri == lastAccepted &&
                    (reading.pending || SystemClock.elapsedRealtime() - acceptedAt < DUPLICATE_INTENT_MS)
            )
        ) {
            return
        }
        openDialog?.dismiss()
        offered = uri
        openDialog =
            AlertDialog
                .Builder(dialogContext)
                .setMessage(R.string.open_item)
                .setNegativeButton(android.R.string.cancel, null)
                .setOnDismissListener { if (offered == uri) offered = null }
                .setPositiveButton(android.R.string.ok) { _, _ ->
                    val ticket = ++delivery.generation
                    lastAccepted = uri
                    acceptedAt = SystemClock.elapsedRealtime()
                    reading.clear()
                    if (uri.scheme == "magnet") {
                        incoming.offer(JSONObject().put("kind", "magnet").put("uri", uri.toString()))
                    } else {
                        readTorrent(uri, ticket)
                    }
                }.show()
    }

    private fun readTorrent(
        uri: Uri,
        ticket: Long,
    ) {
        incoming.beginRead()
        val task = DocumentIO()
        reading.start(task)

        main.postDelayed({ finishImport(task, ticket, null) }, task, IMPORT_TIMEOUT_MS)
        val owner = WeakReference(this)
        val app = applicationContext
        val handler = main
        try {
            documentWorkers.imports.execute {
                val item =
                    readTorrentImport { staged ->
                        task.use(app.contentResolver, uri, "r") { file ->
                            file.createInputStream().use { input ->
                                staged(TorrentImport.stage(app.cacheDir, input) { task.cancelled })
                            }
                        }
                    }
                handler.post { owner.get()?.finishImport(task, ticket, item) ?: item?.close() }
            }
        } catch (_: java.util.concurrent.RejectedExecutionException) {
            finishImport(task, ticket, null)
        }
    }

    private fun finishImport(
        task: DocumentIO,
        ticket: Long,
        item: TorrentImport?,
    ) {
        if (!reading.finish(task) || delivery.generation != ticket) {
            item?.close()
            return
        }
        if (item == null) {
            task.cancel()
            lastAccepted = null
            Toast.makeText(dialogContext, R.string.invalid_item, Toast.LENGTH_LONG).show()
        } else {
            incoming.offer(JSONObject().put("kind", "androidFile").put("handle", item.id), item)
        }
    }

    override fun onStart() {
        super.onStart()
        fullscreen.refresh()
        visible = true
        ServiceMessages(applicationContext).start()
        networks.registerDefaultNetworkCallback(changes)
        connect(entering = true)
    }

    private fun needsConsent(backend: BackendService): Network? =
        networks.activeNetwork?.takeIf {
            visible && service === backend && networks.isActiveNetworkMetered && !backend.hasConsent(it)
        }

    private fun connect(entering: Boolean = false) {
        if (!visible) return
        if (entering || !bound) {
            val intent = Intent(this, BackendService::class.java)
            bound =
                startAndBindBackend(
                    bound,
                    { startService(intent) },
                    { bindService(intent, this, BIND_AUTO_CREATE) },
                )
        }
        val backend = service ?: return
        val current = needsConsent(backend)
        if (meteredPrompt.stillNeeded(current)) return
        if (current != null) {
            lateinit var dialog: AlertDialog
            val accept = meteredPrompt.begin(current) { dialog.dismiss() }
            val owner = backend.lan.controller.nativeStopOwner(backend.lifecycle)

            fun decline() {
                if (!accept(needsConsent(backend))) {
                    connect()
                } else if (backend.lan.controller.nativeStopOwner(backend.lifecycle) != null) {
                    showFallback.run()
                } else {
                    finish()
                }
            }
            dialog =
                AlertDialog
                    .Builder(dialogContext)
                    .apply {
                        if (owner != null) {
                            setNeutralButton(R.string.disable_foreground) { _, _ ->
                                if (accept(current) && service === backend) stopSession(backend, owner)
                            }
                        }
                    }.setMessage(R.string.metered)
                    .setOnCancelListener { decline() }
                    .setNegativeButton(android.R.string.cancel) { _, _ -> decline() }
                    .setPositiveButton(android.R.string.ok) { _, _ ->
                        if (accept(needsConsent(backend))) {
                            attach(backend, current)
                        } else {
                            connect()
                        }
                    }.show()
        } else if (!attached) {
            attach(backend, null)
        }
    }

    override fun onServiceConnected(
        name: ComponentName,
        binder: IBinder,
    ) {
        if (!visible || !bound) return
        val backend = (binder as BackendService.LocalBinder).service
        service = backend
        backend.refreshLanguage()
        // The native controls must remain reachable without a working
        // WebView, sign-in, notification permission or fresh consent.
        observeSessions(backend)
        main.postDelayed(showFallback, INITIAL_FALLBACK_MS)
        connect()
    }

    private fun attach(
        backend: BackendService,
        consent: Network?,
    ) {
        attached = true
        lateWriter = null
        web?.let { libraryView.attach(it::reload) }
        val epoch = attachment

        fun current() = attached && visible && service === backend && epoch == attachment && !isFinishing
        backend.ready = {
            if (current()) {
                attachmentPrompts.startup.clear()
                web?.evaluateJavascript("document.dispatchEvent(new Event('torrplay-android-ready'))", null)
            }
        }
        backend.attach(consent) {
            if (current()) showStartupFailure(::current)
        }
    }

    private fun showStartupFailure(current: () -> Boolean) {
        val startup = attachmentPrompts.startup
        if (startup.active) return
        lateinit var dialog: AlertDialog
        val accept = startup.begin(current) { dialog.dismiss() }

        fun cancel() {
            if (accept()) finish()
        }
        dialog =
            AlertDialog
                .Builder(dialogContext)
                .setMessage(R.string.startup_error)
                .setOnCancelListener { cancel() }
                .setNegativeButton(android.R.string.cancel) { _, _ -> cancel() }
                .setPositiveButton(android.R.string.ok) { _, _ ->
                    if (accept()) {
                        detach(true)
                        connect()
                    }
                }.show()
    }

    // The normal foreground control is in Settings. Keep a native fallback
    // for sign-in, denied network access and a missing or unresponsive UI.
    private fun settingsStatus(
        backend: BackendService,
        available: Boolean,
    ) {
        if (!available && !settingsAvailable && !fallback) return
        main.removeCallbacks(showFallback)
        settingsAvailable = available
        fallback = true
        backend.sessionsChanged?.invoke()
        // A stalled WebView stops sending its existing inbox request.
        if (available) main.postDelayed(showFallback, RECONNECT_FALLBACK_MS)
    }

    private fun stopSession(
        backend: BackendService,
        owner: String,
    ) {
        backend.disableForeground(owner) { saved ->
            if (!visible || service !== backend) return@disableForeground
            if (retryForegroundStop(saved, owner, backend.foregroundSetting)) {
                showFallback.run()
            } else if (!attached || needsConsent(backend) != null) {
                connect()
            }
        }
    }

    private fun observeSessions(backend: BackendService) {
        var displayed: String? = null

        fun update() {
            if (!visible || service !== backend) return
            val foreground =
                backend.lan.controller.nativeStopOwner(backend.lifecycle)?.takeIf {
                    showForegroundStop(fallback, settingsAvailable, attached, backend.networkAllowed())
                }
            if (foreground == null) {
                displayed = null
                return removeStopBar()
            }
            if (foreground == displayed) return
            displayed = foreground
            val bar =
                stopBar ?: LinearLayout(this).also { row ->
                    row.orientation = LinearLayout.VERTICAL
                    row.addOnLayoutChangeListener { _, _, top, _, bottom, _, _, _, _ ->
                        if (stopBar === row) reserveStopSpace(bottom - top)
                    }
                    stopBar = row
                    fullscreen.refresh()
                    requireViewById<FrameLayout>(android.R.id.content).addView(
                        row,
                        FrameLayout
                            .LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.WRAP_CONTENT),
                    )
                }
            bar.removeAllViews()

            fun button(
                label: Int,
                stop: () -> Unit,
            ) {
                bar.addView(
                    Button(dialogContext).apply {
                        setText(label)
                        setOnClickListener { stop() }
                    },
                )
            }
            button(R.string.disable_foreground) { stopSession(backend, foreground) }
        }
        backend.sessionsChanged = ::update
        update()
    }

    private fun reserveStopSpace(height: Int) {
        // The fallback bar reserves space only in the normal WebView layout.
        val child = web ?: return
        val params = child.layoutParams as? FrameLayout.LayoutParams ?: return
        if (params.topMargin != height) {
            params.topMargin = height
            child.layoutParams = params
        }
    }

    private fun removeStopBar() {
        val button = stopBar ?: return
        requireViewById<FrameLayout>(android.R.id.content).removeView(button)
        stopBar = null
        reserveStopSpace(0)
    }

    private fun dismissPrompts() {
        attachmentPrompts.clear()
        meteredPrompt.clear()
        archivePrompt.clear()
        foregroundPrompt.clear()
    }

    override fun onServiceDisconnected(name: ComponentName) {
        dismissPrompts()
        main.removeCallbacks(showFallback)
        removeStopBar()
        service = null
    }

    private fun detach(immediate: Boolean) {
        dismissPrompts()
        val wasAttached = attached
        libraryView.detach()
        service?.ready = null
        if (wasAttached && !immediate) {
            lateWriter = service
            val epoch = attachment + 1
            main.postDelayed({ if (attachment == epoch) lateWriter = null }, LATE_WRITER_MS)
        }
        attached = false
        removeStopBar()
        service?.sessionsChanged = null
        main.removeCallbacks(showFallback)
        settingsAvailable = false
        fallback = false
        attachment++
        prompt?.cancel()
        prompt = null
        confirmation = null
        pendingPlayer.clear()
        afterPermission = null
        archivePicker.detach()?.let {
            it.cancel(reason = ArchiveStop.BACKGROUND)
            it.service.selected(it, null, false)
        }
        val backend = service
        if (wasAttached || immediate || (backend?.foregroundId == null)) {
            backend?.detach(immediate)
        }
        service = null
        if (bound) unbindService(this)
        bound = false
    }

    override fun onStop() {
        visible = false
        ServiceMessages(applicationContext).stop()
        libraryView.detach()
        networks.unregisterNetworkCallback(changes)
        if (archivePicker.owner == null) {
            detach(false)
        } else {
            attached = false
            service?.pickerHidden()
        }
        super.onStop()
    }

    override fun onDestroy() {
        fullscreen.exit()
        prompt?.cancel()
        if (bound) detach(false)
        reading.clear()
        openDialog?.dismiss()
        incoming.detach(inboxSaved && !isFinishing)
        web = null
        super.onDestroy()
    }

    private fun requestNotifications(proceed: () -> Unit) {
        fun continueWithNotice() {
            if (getSystemService(android.app.NotificationManager::class.java)?.areNotificationsEnabled() != true) {
                Toast.makeText(dialogContext, R.string.notices_off, Toast.LENGTH_LONG).show()
            }
            proceed()
        }
        val prefs = getSharedPreferences("notification", 0)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU && !prefs.getBoolean("asked", false) &&
            checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS) !=
            android.content.pm.PackageManager.PERMISSION_GRANTED
        ) {
            prefs.edit().putBoolean("asked", true).apply()
            afterPermission = ::continueWithNotice
            runCatching { notification.launch(android.Manifest.permission.POST_NOTIFICATIONS) }.onFailure {
                afterPermission = null
                continueWithNotice()
            }
        } else {
            continueWithNotice()
        }
    }

    private fun deferredWriter(
        request: JSONObject,
        backend: BackendService?,
    ): BackendService? {
        val generation = request.optString("generation")
        val final = request.optBoolean("final")
        val retiring = backend ?: lateWriter
        if (retiring?.acceptsFinal(request) == true) return retiring
        if (backend == null || backend.generation != generation) return null
        return backend.takeIf { (final && request.optBoolean("journalOnly")) || !it.networkAllowed() }
    }

    private fun setDialogLanguage(tag: String): Int {
        val language = dialogLocale(tag) ?: return 400
        serviceAlerts().language = language
        service?.refreshLanguage()
        dialogContext =
            ContextThemeWrapper(this, applicationInfo.theme).apply {
                applyOverrideConfiguration(Configuration().apply { setLocale(language) })
            }
        if (stopBar != null) service?.let(::observeSessions)
        return 204
    }

    private fun dispatch(
        source: WebView,
        request: JSONObject,
        reply: (JSONObject) -> Unit,
        tries: Int = 0,
        deadline: ArchiveDeadline? =
            if (request.optString("action") == "backup") {
                ArchiveDeadline(SystemClock::elapsedRealtime)
            } else {
                null
            },
    ) {
        if (source !== web) return

        fun status(code: Int) = reply(JSONObject().put("status", code))
        val backend = service.takeIf { visible && attached }
        val action = request.optString("action")
        val expected = backend?.generation
        when (action) {
            "cancelSnapshot" -> {
                service?.watchAttempts?.cancel(request.optString("generation"), request.optString("request"))
                status(204)
            }

            "language" -> {
                status(setDialogLanguage(request.optString("locale")))
            }

            "bind" -> {
                if (backend != null && expected != null &&
                    !backend.lifecycle.waitsForLibrary(action, false)
                ) {
                    backend.clearWatch()
                    reply(JSONObject().put("generation", expected).put("status", 200))
                } else if (tries < MAX_BIND_ATTEMPTS) {
                    source.postDelayed({ dispatch(source, request, reply, tries + 1, deadline) }, RETRY_MS)
                } else {
                    status(503)
                }
            }

            "canRecoverPassword" -> {
                reply(JSONObject().put("status", 200).put("active", canAuthenticate()))
            }

            "importAvailable" -> {
                status(if (imports.current?.available(request.optString("handle")) == true) 204 else 409)
            }

            "discardImport" -> {
                imports.discard(request.optString("handle"))
                status(204)
            }

            else -> {
                val writer = if (action == "checkpoint") deferredWriter(request, backend) else null
                when {
                    writer != null -> writer.deferCheckpoint(request, reply)
                    backend == null -> status(503)
                    else -> BridgeCall(source, request, reply, backend, deadline).start(tries)
                }
            }
        }
    }

    // Keep one attachment and generation for callbacks that outlive dispatch.
    private inner class BridgeCall(
        private val source: WebView,
        private val request: JSONObject,
        private val reply: (JSONObject) -> Unit,
        private val backend: BackendService,
        private val deadline: ArchiveDeadline?,
    ) {
        private val action = request.optString("action")
        private var snapshot: WatchAttempts.Attempt? = null
        private val epoch = attachment
        private val generation = request.optString("generation")

        private fun status(code: Int) = reply(JSONObject().put("status", code))

        private fun current() =
            visible && !isFinishing && source === web && service === backend &&
                backend.generation == generation && attachment == epoch && backend.networkAllowed()

        fun start(tries: Int) {
            // Local controls must work while the service is blocked or replacing
            // the backend. A stale Stop can only address its original session.
            if (action == "foreground" && request.optString("command") in listOf("status", "stop", "lanStop")) {
                fun receipt(saved: Boolean) {
                    if (!saved) return status(503)
                    reply(
                        JSONObject()
                            .put("status", 200)
                            .put("lan", backend.lan.status())
                            .put("session", backend.foregroundSetting)
                            .put("active", backend.foregroundId != null),
                    )
                }
                val session = request.optString("session")
                when (request.optString("command")) {
                    "lanStop" -> {
                        if (!backend.lan.controller.canDisableLan(session, backend.foregroundSetting)) {
                            return status(409)
                        }
                        backend.lan.controller.disable(foreground = false, ::receipt)
                    }

                    "stop" -> {
                        backend.disableForeground(session, ::receipt)
                    }

                    else -> {
                        receipt(true)
                    }
                }
                return
            }
            val revoking =
                request.revokesToken() && request.optJSONObject("headers")?.optString("x-torrplay-sign-out") == "1"
            if (action == "signOut" || revoking) {
                val credential = request.optJSONObject("headers")?.optString("authorization").orEmpty()
                pendingPlayer.signedOut(credential)
                backend.signingOut(credential)
                if (action == "signOut") {
                    showFallback.run()
                    return status(204)
                }
            }
            admit(tries)
        }

        private fun admit(tries: Int) {
            val expected = backend.generation ?: return status(503)
            if (expected != request.optString("generation")) return status(410)
            if (!backend.lifecycle.allowsRequest(action, current(), request.localRelease())) return status(503)
            if (action == "snapshot" && snapshot == null) {
                snapshot = backend.watchAttempts?.begin(expected, request.optString("request"))
            }
            // Keep the existing attachment and generation across a bounded wait.
            // Never replay a queued mutation after another trip through Home.
            when (backend.lifecycle.libraryAdmission(action, request.localRelease(), request.optString("grant"))) {
                LifecycleCoordinator.Admission.RUN -> {
                    execute()
                }

                LifecycleCoordinator.Admission.REJECT -> {
                    status(503)
                }

                LifecycleCoordinator.Admission.WAIT -> {
                    if (tries >= MAX_BIND_ATTEMPTS) return status(503)
                    source.postDelayed({
                        if (current()) admit(tries + 1) else status(503)
                    }, RETRY_MS)
                }
            }
        }

        private fun execute() {
            // Releasing a local reservation needs no peer access.
            if (action == "cancelExternal") {
                val ticket = request.optString("request")
                pendingPlayer.cancel(ticket)
                return status(204)
            }
            when (action) {
                "pickTorrent" -> {
                    pickTorrent()
                }

                "inbox" -> {
                    val ready = request.optBoolean("settings")
                    settingsStatus(backend, ready)
                    reply(JSONObject().put("item", delivery.takeInbox(ready)).put("status", 200))
                }

                "foreground" -> {
                    foreground()
                }

                "external" -> {
                    val ticket = request.getString("request")
                    pendingPlayer.begin(ticket, request.optJSONObject("headers")?.optString("authorization").orEmpty())
                    val valid = { current() && pendingPlayer.current(ticket) }
                    backend.launchExternal(request, valid, { startActivity(it) }) { ok ->
                        pendingPlayer.cancel(ticket)
                        status(if (ok) 204 else 503)
                    }
                }

                "backup" -> {
                    backup()
                }

                "recover" -> {
                    confirmRecovery()
                }

                "confirmPassword" -> {
                    confirmPassword()
                }

                else -> {
                    forward()
                }
            }
        }

        private fun pickTorrent() {
            if (delivery.ticket != null || archivePicker.export != null) return status(409)
            delivery.ticket = delivery.generation
            runCatching {
                torrentPicker.launch(
                    Intent(Intent.ACTION_OPEN_DOCUMENT)
                        .addCategory(Intent.CATEGORY_OPENABLE)
                        .setType("*/*"),
                )
            }.onSuccess { status(204) }.onFailure {
                delivery.ticket = null
                status(503)
            }
        }

        private fun foreground() {
            when (request.optString("command")) {
                "resume" -> {
                    if (request.has("lan")) return status(400)
                    settingsStatus(backend, true)
                    backend.foregroundRequests.enableForeground(request, ::current, reply = reply)
                }

                "start" -> {
                    if (afterPermission != null || pendingPlayer.active || foregroundPrompt.active) return status(409)
                    val confirmation = confirmationMessage() ?: return status(409)
                    val duration = if (request.has("lan")) LAN_CONFIRMATION_MS else PROMPT_TIMEOUT_MS
                    val expires = SystemClock.elapsedRealtime() + duration
                    lateinit var dialog: AlertDialog
                    val timeout = Runnable { foregroundPrompt.clear() }
                    val accept =
                        foregroundPrompt.begin({ SystemClock.elapsedRealtime() < expires }) {
                            main.removeCallbacks(timeout)
                            dialog.dismiss()
                            status(499)
                        }
                    dialog =
                        AlertDialog
                            .Builder(dialogContext)
                            .setMessage(confirmation)
                            .setOnCancelListener { foregroundPrompt.clear() }
                            .setNegativeButton(android.R.string.cancel) { _, _ ->
                                if (!accept()) return@setNegativeButton
                                main.removeCallbacks(timeout)
                                status(499)
                            }.setPositiveButton(android.R.string.ok) { _, _ ->
                                if (!accept()) return@setPositiveButton
                                main.removeCallbacks(timeout)
                                if (!current() || afterPermission != null || pendingPlayer.active) {
                                    status(409)
                                } else {
                                    startAfterConfirmation()
                                }
                            }.show()
                    main.postDelayed(timeout, duration)
                }

                else -> {
                    status(400)
                }
            }
        }

        private fun confirmationMessage(): String? {
            val foreground = dialogContext.getString(R.string.confirm_foreground)
            val options = request.optJSONObject("lan") ?: return foreground
            val selected = backend.lan.selected(options.optString("network")) ?: return null
            val origin = "http://" + selected.host + ":" + options.optInt("port")
            val protected = request.optJSONObject("headers")?.has("authorization") == true
            val auth = dialogContext.getString(if (protected) R.string.lan_protected else R.string.lan_open)
            val network = selected.transport
            val enabled = backend.lan.discoveryEnabled()
            request.put("confirmedDlna", enabled)
            val discovery =
                when {
                    !enabled -> R.string.lan_dlna_disabled
                    selected.supportsDlna -> R.string.lan_dlna_enabled
                    else -> R.string.lan_dlna_unavailable
                }
            return lanConfirmation(
                dialogContext.getString(R.string.confirm_lan, "$origin ($network)", auth),
                options.optString("hosts"),
                { dialogContext.getString(R.string.lan_hosts, it) },
                dialogContext.getString(discovery),
                if (backend.foregroundId == null) foreground else dialogContext.getString(R.string.lan_service),
            )
        }

        private fun requestLan(proceed: () -> Unit) {
            if (!request.has("lan") || backend.lan.permitted()) return proceed()
            afterPermission = {
                if (backend.lan.permitted()) {
                    proceed()
                } else {
                    backend.report(ServiceNotice.LAN_FAILED)
                    foregroundPrompt.clear()
                }
            }
            runCatching { notification.launch(LAN_PERMISSION) }.onFailure { foregroundPrompt.clear() }
        }

        // The system permission dialog and promotion have a fresh budget.
        // Keep ownership until the service answers so detach can settle the
        // bridge call even when Android never delivers the permission result.
        private fun startAfterConfirmation() {
            val expires = SystemClock.elapsedRealtime() + PROMPT_TIMEOUT_MS
            val timeout = Runnable { foregroundPrompt.clear() }
            val start =
                ForegroundStart(backend.lifecycle, foregroundPrompt) {
                    afterPermission = null
                    main.removeCallbacks(timeout)
                    status(499)
                }
            main.postDelayed(timeout, PROMPT_TIMEOUT_MS)
            requestLan {
                requestNotifications {
                    val valid = { current() && SystemClock.elapsedRealtime() < expires }
                    backend.foregroundRequests.enableForeground(request, valid, start) { result ->
                        if (start.finish()) {
                            main.removeCallbacks(timeout)
                            reply(result)
                        }
                    }
                }
            }
        }

        private fun backup() {
            if (backend.foregroundId != null) {
                Toast.makeText(dialogContext, R.string.blocked_archive, Toast.LENGTH_LONG).show()
                return reply(archiveConflict(foreground = true))
            }
            val budget = requireNotNull(deadline)
            if (budget.expired) return status(408)
            if (archivePrompt.active || archivePicker.export != null) return status(409)
            val restoring = request.optBoolean("restore")
            lateinit var dialog: AlertDialog
            val timeout = Runnable { archivePrompt.clear() }
            val accept =
                archivePrompt.begin {
                    main.removeCallbacks(timeout)
                    dialog.dismiss()
                    val reason = if (visible) ArchiveStop.BACKEND else ArchiveStop.BACKGROUND
                    val result = budget.dismissal(reason)
                    if (result.has("interruption")) backend.report(ServiceNotice.TRANSFER_BACKGROUND)
                    reply(result)
                }

            fun cancelArchive() {
                if (!accept()) return
                main.removeCallbacks(timeout)
                reply(budget.dismissal(ArchiveStop.CANCELED))
            }
            dialog =
                AlertDialog
                    .Builder(dialogContext)
                    .setMessage(if (restoring) R.string.replace else R.string.private_zip)
                    .setOnCancelListener { cancelArchive() }
                    .setNegativeButton(android.R.string.cancel) { _, _ -> cancelArchive() }
                    .setPositiveButton(android.R.string.ok) { _, _ ->
                        if (!accept()) return@setPositiveButton
                        main.removeCallbacks(timeout)
                        if (budget.expired) {
                            status(408)
                        } else if (!current()) {
                            status(410)
                        } else {
                            backend.beginArchive(request, budget, {
                                check(current())
                                val intent =
                                    Intent(
                                        if (restoring) {
                                            Intent.ACTION_OPEN_DOCUMENT
                                        } else {
                                            Intent.ACTION_CREATE_DOCUMENT
                                        },
                                    ).addCategory(Intent.CATEGORY_OPENABLE)
                                        .setType("application/zip")
                                if (!restoring) intent.putExtra(Intent.EXTRA_TITLE, "TorrPlay.zip")
                                val task = requireNotNull(backend.archive)
                                archivePicker.launch(task, !restoring) { picker.launch(intent) }
                            }, reply)
                        }
                    }.show()
            main.postDelayed(timeout, budget.remaining)
        }

        private fun confirmRecovery() {
            val owner = attachmentPrompts.password
            if (owner.active) return status(409)
            lateinit var dialog: AlertDialog
            val accept = owner.begin(::current) { dialog.dismiss() }
            dialog =
                AlertDialog
                    .Builder(dialogContext)
                    .setMessage(R.string.reset_password)
                    .setOnCancelListener { accept() }
                    .setNegativeButton(android.R.string.cancel) { _, _ -> accept() }
                    .setPositiveButton(android.R.string.ok) { _, _ ->
                        if (accept()) recover(backend, ::current)
                    }.show()
            status(204)
        }

        private fun confirmPassword() {
            val owner = attachmentPrompts.password
            if (owner.active) return status(409)
            confirmation = null
            val deadline = SystemClock.elapsedRealtime() + PROMPT_TIMEOUT_MS
            lateinit var shown: AlertDialog
            val timeout = Runnable { owner.clear() }
            val accept =
                owner.begin(::current) {
                    main.removeCallbacks(timeout)
                    shown.dismiss()
                    status(403)
                }

            fun decline() {
                if (!accept()) return
                main.removeCallbacks(timeout)
                status(499)
            }
            val dialog =
                AlertDialog
                    .Builder(dialogContext)
                    .setMessage(R.string.screen_lock)
                    .setOnCancelListener { decline() }
                    .setNegativeButton(android.R.string.cancel) { _, _ -> decline() }
            if (canAuthenticate()) {
                dialog.setPositiveButton(android.R.string.ok) { _, _ ->
                    if (!accept()) return@setPositiveButton
                    main.removeCallbacks(timeout)
                    if (current() && canAuthenticate() && SystemClock.elapsedRealtime() < deadline) {
                        confirmation =
                            java.util.UUID
                                .randomUUID()
                                .toString()
                        confirmUntil = SystemClock.elapsedRealtime() + CONFIRMATION_MS
                        reply(JSONObject().put("session", confirmation).put("status", 200))
                    } else {
                        status(403)
                    }
                }
            }
            shown = dialog.show()
            main.postDelayed(timeout, PROMPT_TIMEOUT_MS)
        }

        private fun forward() {
            if (request.optString("method") == "PUT" &&
                request.optString("path").substringBefore('?') == "/api/v1/password"
            ) {
                val approved = confirmation
                confirmation = null
                if (approved == null || approved != request.optString("confirmation") ||
                    SystemClock.elapsedRealtime() >= confirmUntil || !canAuthenticate()
                ) {
                    return status(403)
                }
            }
            backend.dispatch(request, reply, imports.current, snapshot)
        }
    }

    private fun canAuthenticate() =
        runCatching {
            getSystemService(BiometricManager::class.java)?.canAuthenticate(AUTH) == BiometricManager.BIOMETRIC_SUCCESS
        }.getOrDefault(false)

    private fun recover(
        backend: BackendService,
        current: () -> Boolean,
    ) {
        if (prompt != null) return
        if (backend.recoveryBlocked()) {
            Toast.makeText(dialogContext, R.string.blocked_recovery, Toast.LENGTH_LONG).show()
            showFallback.run()
            return
        }
        val signal = CancellationSignal()
        prompt = signal
        try {
            check(canAuthenticate())
            BiometricPrompt
                .Builder(this)
                .setTitle(dialogContext.getString(R.string.reset_password))
                .setAllowedAuthenticators(AUTH)
                .build()
                .authenticate(
                    signal,
                    mainExecutor,
                    object : BiometricPrompt.AuthenticationCallback() {
                        override fun onAuthenticationError(
                            code: Int,
                            message: CharSequence,
                        ) {
                            if (prompt === signal) prompt = null
                        }

                        override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult) {
                            if (prompt !== signal) return
                            prompt = null
                            if (!current() || backend.recoveryBlocked()) {
                                Toast.makeText(dialogContext, R.string.blocked_recovery, Toast.LENGTH_LONG).show()
                                return
                            }
                            backend.recover { ok ->
                                if (ok) {
                                    web?.evaluateJavascript(
                                        "document.dispatchEvent(new Event('torrplay-password-removed'))",
                                        null,
                                    )
                                } else {
                                    Toast
                                        .makeText(
                                            dialogContext,
                                            R.string.password_removal_failed,
                                            Toast.LENGTH_LONG,
                                        ).show()
                                }
                            }
                        }
                    },
                )
        } catch (_: RuntimeException) {
            prompt = null
            Toast.makeText(dialogContext, R.string.authentication_failed, Toast.LENGTH_LONG).show()
        }
    }

    override fun onWebViewCreate(webView: WebView) {
        fullscreen.exit()
        super.onWebViewCreate(webView)
        web = webView
        if (attached && visible) libraryView.attach(webView::reload)
        if (!WebViewFeature.isFeatureSupported(WebViewFeature.WEB_MESSAGE_LISTENER)) {
            AlertDialog
                .Builder(dialogContext)
                .setMessage(R.string.bridge_error)
                .setCancelable(false)
                .setPositiveButton(android.R.string.ok) { _, _ -> finish() }
                .show()
            return
        }
        WebViewCompat.addWebMessageListener(webView, "TorrPlayAndroid", setOf(ORIGIN)) {
            source,
            message,
            origin,
            mainFrame,
            proxy,
            ->
            if (source === web && mainFrame && origin.toString() == ORIGIN) {
                val request = runCatching { JSONObject(message.data ?: "") }.getOrNull()
                if (request != null) {
                    val reply: (JSONObject) -> Unit = { response ->
                        if (source === web && request.has("id")) {
                            proxy.postMessage(response.put("id", request.optLong("id")).toString())
                        }
                    }
                    dispatch(source, request, reply)
                }
            }
        }
    }
}
