// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

private class ListenerFixture : LanTransport {
    val network = LanNetwork("boot", 12L, "wlan0", "192.0.2.10", 24, "Wi-Fi")
    val config = LanConfig(network.identity, network.host, 8642, "tv.example")
    var approved = true
    var prepared = false
    var running = false
    var rejectSave = false
    var uncertainSave = false
    var rejectBind = false
    var onBind: () -> Unit = {}
    var rejectActivation = false
    var rejectAuthorization = false
    var rejectListen = false
    var rejectPublish = false
    var afterSave: () -> Unit = {}
    private val watches = mutableSetOf<LanPermission>()
    val watching get() = watches.lastOrNull()
    var notifications = 0
    var afterPrepare: () -> Unit = {}
    var disk = EngineChoice()
    var resumed = false
    var publishedRevision: Long? = null
    val rollbacks = mutableListOf<String>()

    fun create(
        waitingOwner: () -> String? = { null },
        initial: EngineChoice? = disk,
    ) = LanController(initial, { value, _, done ->
        val saved = !rejectSave
        if (saved) {
            disk = EngineChoice.decode(value.encode())
            afterSave()
        }
        done(
            when {
                uncertainSave -> ChoiceWrite.UNCERTAIN
                saved -> ChoiceWrite.SAVED
                else -> ChoiceWrite.REJECTED
            },
        )
    }, this, {
        network.takeIf { candidate ->
            candidate.permits(it.network, approved, it.port)
        }
    }, { _, done ->
        afterPrepare()
        done(true)
    }) {
        waitingOwner()?.let { owner -> DeferredListener(owner) { rollbacks.add(owner) } }
    }

    private var currentTicket = 0L

    override fun permissionRevoked(ticket: Long) {
        if (ticket != 0L && ticket == currentTicket) stopLan(false, ticket)
        notifications++
    }

    var observerAvailable = true
    var dlna = false
    var goodbye: String? = null

    override fun discoveryEnabled() = dlna

    override fun watchPermission(approval: LanPermission): (() -> Unit)? {
        if (!observerAvailable) return null
        check(watches.add(approval))
        return { check(watches.remove(approval)) }
    }

    override fun validateLan(
        names: String,
        credential: String?,
    ) = names != "bad"

    override fun prepareLan(
        address: String,
        device: String,
        port: Int,
        hosts: String,
        credential: String?,
    ): Long {
        check(!running && address == network.address && device == network.device)
        prepared = !rejectBind
        onBind()
        return if (prepared) ++currentTicket else 0L
    }

    override fun listenLan(ticket: Long): Boolean {
        check(ticket == currentTicket && prepared && approved && !running)
        return !rejectListen
    }

    override fun activateLan(
        ticket: Long,
        credential: String?,
    ): Boolean {
        check(ticket == currentTicket && prepared && approved)
        resumed = credential == null
        return !rejectActivation
    }

    override fun authorizeLan(
        ticket: Long,
        confirmedDlna: Boolean,
    ) = ticket == currentTicket && prepared && approved && !rejectAuthorization

    override fun publishLan(
        ticket: Long,
        preparedRevision: Long,
    ): Boolean {
        check(ticket == currentTicket && prepared && approved && disk.lan != null)
        if (rejectPublish) return false
        publishedRevision = preparedRevision
        running = true
        prepared = false
        return true
    }

    override fun lanActive() = running

    override fun stopLan(
        orderly: Boolean,
        ticket: Long,
    ): Boolean {
        check(ticket == currentTicket)
        goodbye = network.identity.takeIf { orderly }
        val live = running
        prepared = false
        running = false
        return live
    }
}

private fun receipt(run: ((Boolean) -> Unit) -> Unit): Boolean {
    var result: Boolean? = null
    run { result = it }
    return checkNotNull(result)
}

private fun LanController.open(
    options: LanConfig,
    token: String,
) = receipt { open(options, token, false, { true }, it) }

private fun LanController.keepForeground() = receipt { keepForeground({ true }, it) }

private fun LanController.disable(foreground: Boolean) = receipt { disable(foreground, it) }

private fun failedPermissionWatchClearsPreviousBinding() {
    for (rejectClear in listOf(false, true)) {
        val fixture = ListenerFixture()
        val service = fixture.create()
        check(service.open(fixture.config, ""))
        fixture.observerAvailable = false
        fixture.rejectSave = rejectClear
        check(!service.open(fixture.config.copy(hosts = "new.example"), ""))
        check(!fixture.running && !service.monitoring)
        if (rejectClear) {
            check(service.reason == "reset_required" && !service.mayResume)
            check(
                fixture
                    .create()
                    .choice.lan
                    ?.host == fixture.network.host,
            )
        } else {
            check(service.reason == "permission_required")
            check(fixture.create().choice == EngineChoice(true))
        }
    }
}

private fun lanConsentChanges() {
    val fixture = ListenerFixture()
    val service = fixture.create()
    fixture.observerAvailable = false
    check(!service.open(fixture.config, ""))
    check(!fixture.running && !fixture.prepared && service.reason == "permission_required")
    fixture.observerAvailable = true
    check(service.open(fixture.config, ""))
    fixture.dlna = true
    val edit = fixture.config.copy(port = 9876)
    check(!service.open(edit, ""))
    check(fixture.running && fixture.disk.lan == fixture.config && fixture.goodbye == null)
    check(receipt { service.open(edit, "", true, { true }, it) })
    check(fixture.goodbye == fixture.network.identity)
    service.block("owner")
    check(fixture.goodbye == null)
    check(service.restore("owner", 0))
    check(service.disable(false))
    check(fixture.goodbye == fixture.network.identity)
    fixture.dlna = false
    fixture.afterPrepare = { fixture.dlna = true }
    check(!service.open(edit, "") && !fixture.running && fixture.disk.lan == null)
    fixture.dlna = false
    fixture.afterPrepare = {}
    fixture.afterSave = { fixture.dlna = true }
    check(!service.open(edit, "") && !fixture.running && fixture.disk.lan == null)
}

private fun signedOutStopRetry() {
    for (savedPreference in listOf(true, false)) {
        val fixture = ListenerFixture()
        val service = fixture.create()
        val lifecycle = LifecycleCoordinator()
        lifecycle.promotingSession("owner")
        if (savedPreference) lifecycle.promoted()
        check(service.nativeStopOwner(lifecycle) == "owner")
        lifecycle.endSession()
        fixture.rejectSave = true
        check(!lifecycle.disable(lifecycle.setting, service.disable(true)))
        check(service.reason == "stop_required")
        val retry = checkNotNull(service.nativeStopOwner(lifecycle))
        check(!lifecycle.disable("owner"))
        fixture.rejectSave = false
        check(lifecycle.disable(retry, service.disable(true)))
        check(service.nativeStopOwner(lifecycle) == null && service.reason == null)
    }
}

private fun lanAdmission() {
    val fixture = ListenerFixture()
    val service = fixture.create()
    fixture.afterPrepare = { fixture.approved = false }
    check(!service.open(fixture.config, ""))
    check(!fixture.running && !fixture.prepared && fixture.disk == EngineChoice())
    fixture.afterPrepare = {}
    fixture.approved = true
    fixture.rejectListen = true
    fixture.afterPrepare = { error("A failed listen must not publish approval") }
    check(!service.open(fixture.config, ""))
    check(!fixture.prepared && fixture.disk == EngineChoice())
    fixture.rejectListen = false
    fixture.afterPrepare = {}
    fixture.rejectActivation = true
    check(!service.open(fixture.config, ""))
    check(fixture.disk == EngineChoice())
    fixture.rejectActivation = false
    check(service.keepForeground())
    check(service.open(fixture.config, ""))
    check(!service.open(fixture.config.copy(hosts = "bad"), ""))
    check(fixture.running)
    fixture.rejectBind = true
    check(!service.open(fixture.config.copy(port = 9876), ""))
    check(!fixture.running && fixture.disk == EngineChoice(true))
    fixture.rejectBind = false
    check(fixture.create().mayResume)
    check(!fixture.running)
}

private fun lanRecordFailures() {
    val directory =
        java.nio.file.Files
            .createTempDirectory("lan-choice")
            .toFile()
    try {
        var failSync = false
        val record = AtomicRecord(directory, "engine.json") { if (failSync) error("sync failed") }
        val store = EngineChoiceStore(record)
        check(EngineChoice.load(record::read) == EngineChoice())
        failSync = true
        check(store.save(EngineChoice(true)) == ChoiceWrite.UNCERTAIN)
        check(EngineChoice.load(record::read) == EngineChoice())
        failSync = false
        record.write("invalid".encodeToByteArray())
        check(EngineChoice.load(record::read) == null)
        val previous = EngineChoice(true)
        check(store.save(previous) == ChoiceWrite.SAVED)
        record.prepare(EngineChoice(true, ListenerFixture().config).encode())
        val restarted = AtomicRecord(directory, "engine.json") {}
        check(EngineChoice.decode(checkNotNull(restarted.read())) == previous)
        val blocked = java.io.File(directory, "engine.json.new")
        check(blocked.delete())
        check(blocked.mkdir())
        val enabled = EngineChoice(true, ListenerFixture().config)
        check(store.save(enabled) == ChoiceWrite.REJECTED)
        check(EngineChoice.decode(checkNotNull(record.read())) == previous)
        failSync = true
        check(store.save(enabled) == ChoiceWrite.UNCERTAIN)
        check(EngineChoice.decode(checkNotNull(record.read())) == previous)
    } finally {
        directory.deleteRecursively()
    }
}

private fun lanFailedActivationCannotResume() {
    val fixture = ListenerFixture()
    fixture.rejectActivation = true
    fixture.afterPrepare = { error("Failed activation must never reach disk") }
    check(!fixture.create().open(fixture.config, ""))
    fixture.rejectActivation = false
    fixture.afterPrepare = { fixture.rejectAuthorization = true }
    check(!fixture.create().open(fixture.config, ""))
    fixture.rejectAuthorization = false
    check(fixture.create().mayResume)
    check(!fixture.running && fixture.disk == EngineChoice())
}

private fun failedHiddenPromotionStopsDownloads() {
    val state = LifecycleCoordinator()
    state.attach()
    state.promotingSession("new")
    state.detach()
    check(state.policy(true, false) == LifecycleCoordinator.Policy.DOWNLOADS)
    var stopped = false
    check(!state.completePromotion("old", false) { error("stale promotion") })
    check(
        !state.completePromotion("new", false) { hidden ->
            stopped = hidden
            state.endSession()
        },
    )
    check(stopped && state.policy(true, false) == LifecycleCoordinator.Policy.SUSPEND)
}

private fun homeDuringApprovalRetainsSocket() {
    val fixture = ListenerFixture()
    val lifecycle = LifecycleCoordinator()
    lifecycle.attach()
    lifecycle.promotingSession("owner")
    fixture.afterSave = { lifecycle.detach() }
    val service = fixture.create(lifecycle::waitingListenerOwner)
    check(service.open(fixture.config, ""))
    check(fixture.prepared && !fixture.running && !service.serving)
    val resuming = service.canRestore(lifecycle.active)
    check(lifecycle.policy(true, false, service.serving, resuming) == LifecycleCoordinator.Policy.STAGE_LIBRARY)
    fixture.rejectBind = true
    check(service.restore(lifecycle.active, 12))
    check(fixture.publishedRevision == 12L)
    check(fixture.running && service.serving)
    service.interrupt()
}

private fun reattachBeforeApprovalReceiptWaitsForLibrary() {
    val fixture = ListenerFixture()
    val lifecycle = LifecycleCoordinator()
    lifecycle.attach()
    lifecycle.promotingSession("owner")
    fixture.afterSave = {
        lifecycle.detach()
        lifecycle.fence(11)
        lifecycle.attach()
        lifecycle.fence(12, library = true)
        lifecycle.acknowledge(11)
    }
    val service = fixture.create(lifecycle::waitingListenerOwner)
    check(service.open(fixture.config, ""))
    check(fixture.prepared && !fixture.running && service.restoring)
    check(service.reason == null)
    check(service.canRestore(lifecycle.active))
    lifecycle.acknowledge(12)
    check(lifecycle.waitingListenerOwner == null)
    check(service.restore(lifecycle.active, 0))
    check(fixture.publishedRevision == 0L && service.serving)
    check(service.reason == null)
    service.interrupt()
}

private fun transientPermissionLossDuringBind() {
    val fixture = ListenerFixture()
    val service = fixture.create()
    fixture.onBind = {
        check(!service.permitted { false })
        check(!service.permitted { true })
    }
    check(!service.open(fixture.config, ""))
    check(!service.monitoring && !fixture.running && !fixture.prepared && fixture.watching == null)
    check(fixture.disk == EngineChoice())
    fixture.onBind = {}
    check(service.open(fixture.config, "") && service.serving)
    service.interrupt()
}

private fun missingDefaultBeforeBlock() {
    val fixture = ListenerFixture()
    val service = fixture.create()
    check(service.open(fixture.config, "") && service.serving)
    service.defaultUnavailable(replaced = false, owner = "owner")
    check(!service.serving && service.monitoring)
    service.block("owner")
    check(service.restore("owner", 10) && service.serving)
    service.defaultUnavailable(replaced = true, owner = "owner")
    check(!service.monitoring && !service.restore("owner", 11))
}

private fun blockDuringHiddenApproval() {
    val fixture = ListenerFixture()
    val service = fixture.create(waitingOwner = { "owner" })
    check(service.open(fixture.config, ""))
    check(fixture.prepared && service.restoring && !service.serving)
    // A delayed block for a replacement session cannot inherit this socket.
    service.block("other")
    check(!fixture.prepared && !service.monitoring && fixture.watching == null)
    check(!service.restore("other", 0) && !service.restore("owner", 0))

    check(service.open(fixture.config, ""))
    service.block("owner")
    service.block("owner")
    check(!fixture.prepared && service.monitoring && service.restoring)
    check(service.restore("owner", 10) && fixture.resumed)
    check(fixture.publishedRevision == 10L)
    check(service.serving && !service.restoring)
    service.interrupt()
    check(!service.monitoring && fixture.watching == null)
}

private fun stopSupersedesPendingRename() {
    val fixture = ListenerFixture()
    val writes = ArrayDeque<(ChoiceWrite) -> Unit>()
    val service =
        LanController(EngineChoice(), { _, _, done -> writes.addLast(done) }, fixture, { fixture.network }, { _, done ->
            done(true)
        })
    var opened: Boolean? = null
    var stopped: Boolean? = null
    service.open(fixture.config, "", false, { true }) { opened = it }
    check(service.saving && service.monitoring && fixture.prepared)
    service.disable(true) { stopped = it }
    check(!service.monitoring && !fixture.prepared && fixture.watching == null)
    writes.removeFirst()(ChoiceWrite.SAVED)
    check(opened == false && service.saving && !service.serving)
    check(!service.disable(false) && !service.disable(true))
    writes.removeFirst()(ChoiceWrite.REJECTED)
    check(stopped == false && !service.saving && !service.mayResume)
    check(!service.disable(false) && !service.mayResume)
    service.disable(true) { stopped = it }
    writes.removeFirst()(ChoiceWrite.SAVED)
    check(stopped == true && service.mayResume && service.choice == EngineChoice())
}

private fun lanDelayedReceipt() {
    val fixture = ListenerFixture()
    val writes = ArrayDeque<() -> Unit>()
    val service =
        LanController(EngineChoice(), { choice, _, done ->
            writes.addLast {
                fixture.disk = choice
                done(ChoiceWrite.SAVED)
            }
        }, fixture, { fixture.network }, { _, done -> writes.addLast { done(true) } })
    var opened: Boolean? = null
    var stopped: Boolean? = null
    var visible = true
    service.open(fixture.config, "", false, { visible }) { opened = it }
    visible = false
    writes.removeFirst()()
    check(opened == false && writes.isEmpty() && fixture.disk == EngineChoice())
    check(fixture.create().mayResume && !fixture.running)
    opened = null
    service.open(fixture.config, "", false, { true }) { opened = it }
    check(!service.serving && !fixture.running && fixture.prepared && opened == null)
    check(!service.open(fixture.config, ""))
    service.disable(true) { stopped = it }
    check(!fixture.prepared && !fixture.running && stopped == null)
    writes.removeFirst()()
    check(opened == false && !fixture.running && !service.mayResume)
    writes.removeFirst()()
    check(stopped == true && !fixture.running && fixture.disk == EngineChoice())
    check(writes.isEmpty() && service.mayResume)
    service.open(fixture.config, "", false, { true }) { opened = it }
    writes.removeFirst()()
    check(!fixture.running && fixture.disk.lan == null)
    writes.removeFirst()()
    check(opened == true && fixture.running)
    service.disable(true) { stopped = it }
    check(!fixture.running && !service.serving)
    writes.removeFirst()()
    check(stopped == true && writes.isEmpty())
}

private fun lanPersistence() {
    val initial = ListenerFixture()
    val first = initial.create()
    initial.rejectSave = true
    check(!first.open(initial.config, ""))
    check(!first.serving && first.mayResume)
    initial.rejectSave = false
    check(first.open(initial.config, ""))
    check(first.disable(true))

    val fixture = ListenerFixture()
    val service = fixture.create()
    check(service.keepForeground())
    fixture.rejectSave = true
    check(!service.open(fixture.config, ""))
    check(!fixture.running && !fixture.prepared)
    check(fixture.disk == EngineChoice(true))
    fixture.rejectSave = false
    val retry = service
    check(retry.open(fixture.config, ""))
    fixture.rejectSave = true
    check(!retry.disable(true))
    check(!retry.mayResume && !fixture.running)
    check(!retry.mayResume)
    fixture.rejectSave = false
    check(retry.disable(true))
    check(fixture.disk == EngineChoice())
}

private fun remoteRestoreAfterLanStop() {
    val fixture = ListenerFixture()
    val service = fixture.create()
    val view = LibraryRefresh.process.View()
    var reloads = 0
    val reload = {
        reloads++
        Unit
    }
    view.attach(reload)
    check(service.open(fixture.config, ""))
    check(service.disable(false))
    LibraryRefresh.process.committed(remote = true)
    check(reloads == 1)
    view.detach()
    LibraryRefresh.process.committed(remote = true)
    check(reloads == 1)
    // The same editor attaches to the next service after notification Stop.
    val replacement = fixture.create()
    check(replacement !== service)
    view.attach(reload)
    check(reloads == 2)
    view.detach()
    LibraryRefresh.process.committed(remote = false)
    view.attach(reload)
    check(reloads == 2)
    view.detach()
}

private fun unreadableChoiceRequiresDurableReset() {
    val fixture = ListenerFixture()
    fixture.disk = EngineChoice(true, fixture.config)
    val initial = EngineChoice.load { throw java.io.IOException("read failed") }
    val service = fixture.create(initial = initial)
    check(service.reason == "reset_required" && !service.choice.foreground)
    check(!service.canDisableLan("old", null))
    check(!service.canDisableLan("", "new"))
    check(service.canDisableLan("", null))
    fixture.onBind = { check(fixture.disk == EngineChoice()) }
    check(!service.open(fixture.config, ""))
    fixture.rejectSave = true
    check(!service.disable(false))
    check(!service.open(fixture.config, "") && !service.keepForeground())
    check(!fixture.prepared && !fixture.running && fixture.disk.lan == fixture.config)
    fixture.rejectSave = false
    check(service.disable(false))
    check(!service.canDisableLan("", null))
    check(service.open(fixture.config, "") && fixture.running)
    service.interrupt()
}

private fun lanResetAfterStorageFailure() {
    val fixture = ListenerFixture()
    val service = fixture.create()
    check(service.open(fixture.config, ""))
    fixture.rejectSave = true
    check(!service.open(fixture.config.copy(port = 9876), ""))
    check(!fixture.running && service.reason == "reset_required")
    check(!service.disable(false))
    fixture.rejectSave = false
    check(!service.open(fixture.config, ""))
    check(service.disable(false))
    check(service.reason == null && fixture.disk == EngineChoice(true))
    check(service.open(fixture.config, "") && fixture.running)
    fixture.rejectSave = true
    check(!service.disable(true))
    fixture.rejectSave = false
    check(!service.disable(false))
    check(service.disable(true) && fixture.disk == EngineChoice())
}

private fun permissionRevokedBeforeDispatch() {
    val fixture = ListenerFixture()
    val service = fixture.create()
    check(service.open(fixture.config, "token"))
    val old = checkNotNull(fixture.watching)
    service.block("owner")
    check(!service.permitted { false })
    check(!service.permitted { true })
    check(!service.restore("owner", 0))
    check(service.reason == "permission_required" && fixture.watching == null)
    check(service.open(fixture.config, "token"))
    val replaced = checkNotNull(fixture.watching)
    check(service.open(fixture.config.copy(port = 9797), "token"))
    old.revoke()
    replaced.revoke()
    check(service.permitted { true } && !service.checkBinding(true, listOf(fixture.network)))
    val current = checkNotNull(fixture.watching)
    check(fixture.running)
    current.revoke()
    // The main-thread callback has not run, but the socket is already fenced.
    check(!fixture.running && service.monitoring)
    check(!service.permitted { true } && fixture.notifications == 3)
    check(service.checkBinding(true, listOf(fixture.network)))
    check(!fixture.running && service.reason == "permission_required")
}

private fun uncertainApprovalRequiresReset() {
    val fixture = ListenerFixture()
    val service = fixture.create()
    fixture.uncertainSave = true
    check(!service.open(fixture.config, ""))
    check(fixture.disk.lan == fixture.config && service.reason == "reset_required")
    check(!service.serving && !fixture.prepared)
    fixture.uncertainSave = false
    fixture.onBind = { check(fixture.disk == EngineChoice()) }
    check(!service.open(fixture.config, "") && !service.keepForeground())
    check(service.disable(false) && fixture.disk == EngineChoice())
    check(service.open(fixture.config, "") && service.serving)
    service.interrupt()
}

private fun failedPublicationRestoresPrivateChoice() {
    for (foreground in listOf(false, true)) {
        val fixture = ListenerFixture()
        val previous = EngineChoice(foreground)
        fixture.disk = previous
        val service = fixture.create()
        fixture.rejectPublish = true
        check(!service.open(fixture.config, ""))
        check(!fixture.running && service.reason == "listener_failed")
        check(fixture.disk == previous && service.choice == previous && service.mayResume)
        fixture.afterSave = { fixture.rejectSave = true }
        check(!service.open(fixture.config, ""))
        check(service.reason == "reset_required" && !service.mayResume)
        fixture.rejectSave = false
        check(service.disable(false) && fixture.disk == previous)
    }
}

private fun interruptedFirstPublication() {
    for (foreground in listOf(false, true)) {
        for (blocked in listOf(false, true)) {
            checkInterruptedPublication(foreground, blocked)
        }
    }
}

private fun checkInterruptedPublication(
    foreground: Boolean,
    blocked: Boolean,
) {
    for (loss in listOf("permission", "address", "handoff", "eligibility")) {
        val fixture = ListenerFixture()
        fixture.disk = EngineChoice(foreground)
        val service = fixture.create(waitingOwner = { "owner" })
        check(service.open(fixture.config, ""))
        if (blocked) service.block("owner")
        when (loss) {
            "permission" -> {
                check(service.checkBinding(false, listOf(fixture.network)))
            }

            "address" -> {
                check(service.checkBinding(true, emptyList()))
            }

            "handoff" -> {
                service.bindingLost()
                service.interrupt()
                check(service.reason == "binding_changed")
            }

            else -> {
                fixture.approved = false
                check(!service.canRestore("owner"))
            }
        }
        check(!service.restore("owner", 12))
        check(!service.monitoring && !fixture.running)
        check(fixture.rollbacks == if (foreground) emptyList<String>() else listOf("owner"))
    }
}

private fun deferredPublicationRollback() {
    for (foreground in listOf(false, true)) {
        for (blocked in listOf(false, true)) {
            val fixture = ListenerFixture()
            fixture.disk = EngineChoice(foreground)
            val service = fixture.create(waitingOwner = { "owner" })
            check(service.open(fixture.config, ""))
            if (blocked) service.block("owner")
            fixture.rejectPublish = true
            check(!service.restore("owner", 12))
            check(fixture.rollbacks == if (foreground) emptyList<String>() else listOf("owner"))
            check(!fixture.running && !service.monitoring)
        }
    }
    val fixture = ListenerFixture()
    val service = fixture.create(waitingOwner = { "owner" })
    check(service.open(fixture.config, ""))
    check(service.restore("owner", 12))
    service.block("owner")
    fixture.rejectPublish = true
    check(!service.restore("owner", 13))
    check(fixture.rollbacks.isEmpty())
}

private fun interruptionAfterCommit() {
    val fixture = ListenerFixture()
    val service = fixture.create()
    fixture.afterSave = { fixture.approved = false }
    check(!service.open(fixture.config, ""))
    check(!fixture.running && service.reason == "binding_changed")
    fixture.afterSave = {}
    fixture.approved = true
    fixture.rejectPublish = true
    check(!service.open(fixture.config, ""))
    check(!fixture.running && service.reason == "listener_failed")
    fixture.rejectPublish = false
    fixture.afterSave = { if (fixture.disk.lan != null) fixture.watching?.revoke() }
    check(!service.open(fixture.config, ""))
    check(!fixture.running && service.reason == "permission_required")
    check(fixture.watching == null)
}

private fun blockedApprovalRevocation() {
    val fixture = ListenerFixture()
    val service = fixture.create()
    val addresses = listOf(fixture.network)
    for (permission in listOf(false, true)) {
        check(service.open(fixture.config, "token"))
        service.block("owner")
        check(!service.checkBinding(true, addresses) && service.restoring)
        val changed = if (permission) listOf(fixture.network.copy(prefix = 22)) else addresses
        check(service.checkBinding(permission, changed))
        check(service.reason == if (permission) "binding_changed" else "permission_required")
        service.block("owner")
        check(!service.checkBinding(true, addresses))
        check(!service.restore("owner", 0) && !fixture.running)
    }
    check(service.open(fixture.config, "token") && service.reason == null)
    fixture.running = false
    service.block("owner")
    check(service.reason == "listener_failed" && !service.restore("owner", 0))
    check(service.open(fixture.config, "token"))
    fixture.running = false
    check(service.checkBinding(true, addresses))
    check(service.reason == "listener_failed" && !service.serving)
}

private fun replacementLosesApprovalDuringClear() {
    for (permissionLost in listOf(false, true)) {
        val fixture = ListenerFixture()
        val service = fixture.create()
        check(service.open(fixture.config, ""))
        check(fixture.publishedRevision == 0L)
        val previous = checkNotNull(fixture.watching)
        fixture.afterSave = {
            check(fixture.disk == EngineChoice(true))
            if (permissionLost) {
                checkNotNull(fixture.watching).revoke()
            } else {
                check(service.checkBinding(true, emptyList()))
                check(!service.checkBinding(true, listOf(fixture.network)))
            }
        }
        fixture.onBind = { error("A lost approval must not reach bind") }
        check(!service.open(fixture.config.copy(port = 9876), ""))
        service.goodbyes.finish(previous.ticket)
        check(!fixture.running && !service.monitoring && fixture.watching == null)
        check(service.mayResume && service.choice == EngineChoice(true))
    }
}

private fun lanTemporaryBlock() {
    val fixture = ListenerFixture()
    val service = fixture.create()
    check(service.open(fixture.config, "token"))
    service.block("owner")
    check(!fixture.running && service.restoring)
    check(service.restore("owner", 10) && fixture.resumed)
    check(fixture.publishedRevision == 10L)
    service.block("owner")
    check(!service.restore("stale", 0))
    check(!fixture.running)
    check(service.mayResume)
    check(!fixture.running)
    val restarted = fixture.create()
    check(restarted.mayResume)
    check(restarted.choice.lan == fixture.config)
    check(restarted.reason == null && !restarted.serving && !restarted.restoring)
    check(!fixture.running)
    check(service.open(fixture.config, "token"))
    service.block("owner")
    fixture.approved = false
    check(!service.restore("owner", 0))
    fixture.approved = true
    check(!service.restore("owner", 0))
    check(!fixture.running)
}

private fun orderlyGoodbyes() {
    for (fullStop in listOf(false, true)) {
        val fixture = ListenerFixture()
        val service = fixture.create()
        val original = listOf(fixture.network)
        val changed = listOf(fixture.network.copy(prefix = fixture.network.prefix - 1))
        val retiring = service.goodbyes

        fun stop(): LanPermission {
            fixture.approved = true
            check(service.open(fixture.config, ""))
            val permission = checkNotNull(fixture.watching)
            check(service.disable(fullStop))
            // Hidden Stop also clears the service's active selection.
            if (fullStop) fixture.approved = false
            check(retiring.allows(permission.ticket, true, original))
            return permission
        }

        val first = stop()
        check(!service.checkBinding(true, changed))
        check(!retiring.allows(first.ticket, true, original) && fixture.watching == null)
        val revoked = stop()
        revoked.revoke()
        check(!retiring.allows(revoked.ticket, true, original) && fixture.watching == null)
        val denied = stop()
        check(!service.checkBinding(false, original))
        check(!retiring.allows(denied.ticket, true, original))
        val lost = stop()
        check(!service.permitted { false })
        check(!retiring.allows(lost.ticket, true, original))
        val blocked = stop()
        retiring.withdraw()
        check(!retiring.allows(blocked.ticket, true, original))
        val last = stop()
        retiring.finish(last.ticket)
        check(!retiring.active() && fixture.watching == null)
    }
}

private fun replacementGoodbyes() {
    val fixture = ListenerFixture()
    val service = fixture.create()
    val original = listOf(fixture.network)
    check(service.open(fixture.config, ""))
    val first = checkNotNull(fixture.watching)
    check(service.open(fixture.config.copy(port = 9000), ""))
    val second = checkNotNull(fixture.watching)
    val retiring = service.goodbyes
    check(retiring.allows(first.ticket, true, original))
    check(!retiring.allows(second.ticket, true, original))
    first.revoke()
    check(!retiring.allows(first.ticket, true, original))
    check(fixture.running && !second.revoked)
    check(service.disable(false))
    retiring.finish(first.ticket)
    check(retiring.allows(second.ticket, true, original))
    retiring.finish(second.ticket)
    check(fixture.watching == null)
}

private fun lanApproval() {
    val network = LanNetwork("boot", 12L, "wlan0", "192.0.2.10", 24, "Wi-Fi")
    for (ip in listOf("10.0.0.2", "172.16.1.1", "172.31.1.1", "192.168.1.2")) {
        check(network.copy(address = ip).supportsDlna)
    }
    for (ip in listOf("172.15.1.1", "172.32.1.1", "192.0.2.1", "2001:db8::1", "fd00::1")) {
        check(!network.copy(address = ip).supportsDlna)
    }
    val approval = network.identity
    check(network.permits(approval, true, 8642))
    check(!network.permits(null, true, 8642))
    check(!network.permits(approval, false, 8642))
    check(!network.permits(approval, true, 0))
    check(!network.permits(approval, true, 65536))
    val ipv6 = network.copy(address = "2001:db8::2", prefix = 64)
    check(ipv6.host == "[2001:db8::2]")
    for (changed in listOf(
        network.copy(epoch = "new"),
        network.copy(handle = 13L),
        network.copy(device = "eth0"),
        network.copy(address = "192.0.2.11"),
        network.copy(prefix = 25),
        network.copy(transport = "Ethernet"),
        ipv6,
    )) {
        check(!changed.permits(approval, true, 8642))
    }
}

internal fun lanLifecycle() {
    failedPermissionWatchClearsPreviousBinding()
    lanConsentChanges()
    signedOutStopRetry()
    lanAdmission()
    lanPersistence()
    lanRecordFailures()
    lanFailedActivationCannotResume()
    lanDelayedReceipt()
    stopSupersedesPendingRename()
    missingDefaultBeforeBlock()
    blockDuringHiddenApproval()
    transientPermissionLossDuringBind()
    homeDuringApprovalRetainsSocket()
    reattachBeforeApprovalReceiptWaitsForLibrary()
    failedHiddenPromotionStopsDownloads()
    replacementLosesApprovalDuringClear()
    lanTemporaryBlock()
    blockedApprovalRevocation()
    permissionRevokedBeforeDispatch()
    uncertainApprovalRequiresReset()
    failedPublicationRestoresPrivateChoice()
    interruptedFirstPublication()
    deferredPublicationRollback()
    interruptionAfterCommit()
    unreadableChoiceRequiresDurableReset()
    lanResetAfterStorageFailure()
    remoteRestoreAfterLanStop()
    orderlyGoodbyes()
    replacementGoodbyes()
    lanApproval()
}
