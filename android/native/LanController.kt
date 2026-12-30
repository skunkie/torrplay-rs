// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import org.json.JSONObject
import java.util.concurrent.atomic.AtomicBoolean

internal const val DEFAULT_LAN_PORT = 8642

internal data class LanConfig(
    val network: String,
    val host: String,
    val port: Int,
    val hosts: String,
)

internal data class EngineChoice(
    val foreground: Boolean = false,
    val lan: LanConfig? = null,
) {
    fun encode(): ByteArray =
        JSONObject()
            .put("foreground", foreground)
            .put("network", lan?.network)
            .put("host", lan?.host)
            .put("port", lan?.port)
            .put("hosts", lan?.hosts)
            .toString()
            .encodeToByteArray()

    companion object {
        fun load(read: () -> ByteArray?): EngineChoice? =
            runCatching { read()?.let(::decode) ?: EngineChoice() }.getOrNull()

        fun decode(bytes: ByteArray): EngineChoice {
            val data = JSONObject(bytes.decodeToString())
            val foreground = data.getBoolean("foreground")
            val lan =
                if (foreground && data.has("network")) {
                    LanConfig(
                        data.getString("network"),
                        data.getString("host"),
                        data.getInt("port"),
                        data.getString("hosts"),
                    )
                } else {
                    null
                }
            return EngineChoice(foreground, lan)
        }
    }
}

internal enum class ChoiceWrite { SAVED, REJECTED, UNCERTAIN }

// A failed rename leaves the prior record intact. A failed directory
// sync can instead leave the new approval visible. Remove only records
// that could grant access after a failed write or failed Stop.
internal class EngineChoiceStore(
    private val record: AtomicRecord,
) {
    fun save(
        value: EngineChoice,
        prepared: Boolean = false,
    ): ChoiceWrite {
        val keepPrivate =
            value.foreground && runCatching { record.read()?.let(EngineChoice::decode)?.foreground }.getOrNull() == true
        val write = runCatching { if (prepared) record.replace() else record.write(value.encode()) }
        if (write.isSuccess) return ChoiceWrite.SAVED
        val disk = runCatching { record.read()?.let(EngineChoice::decode) }
        val visible = disk.getOrNull()
        val newlyEnabled = visible?.foreground == true && !keepPrivate
        if (value.foreground && disk.isSuccess && visible?.lan == null && !newlyEnabled) return ChoiceWrite.REJECTED
        val removed = runCatching { record.remove() }.isSuccess
        // Even when directory sync fails after rename, leave the prior
        // private foreground preference available without LAN approval.
        val restored = keepPrivate && runCatching { record.write(EngineChoice(true).encode()) }.isSuccess
        return when {
            removed && !value.foreground -> ChoiceWrite.SAVED
            removed || restored -> ChoiceWrite.REJECTED
            else -> ChoiceWrite.UNCERTAIN
        }
    }
}

internal interface LanPermissionObserver {
    fun permissionRevoked(ticket: Long)

    fun watchPermission(approval: LanPermission): (() -> Unit)?
}

internal interface LanTransport : LanPermissionObserver {
    fun discoveryEnabled(): Boolean

    fun validateLan(
        names: String,
        credential: String?,
    ): Boolean

    fun prepareLan(
        address: String,
        device: String,
        port: Int,
        hosts: String,
        credential: String?,
    ): Long

    fun listenLan(ticket: Long): Boolean

    fun activateLan(
        ticket: Long,
        credential: String?,
    ): Boolean

    fun authorizeLan(
        ticket: Long,
        confirmedDlna: Boolean,
    ): Boolean

    fun publishLan(
        ticket: Long,
        preparedRevision: Long,
    ): Boolean

    fun lanActive(): Boolean

    fun stopLan(
        orderly: Boolean,
        ticket: Long,
    ): Boolean
}

// JNI and app-op callbacks may run off main. Latch a denial on the
// approval that observed it, even if permission returns before dispatch.
internal class LanPermission(
    private val transport: LanPermissionObserver,
) {
    private val denied = AtomicBoolean()
    val revoked get() = denied.get()

    // A temporary block can replace the socket under the same approval.
    // Stage rechecks denial after installing each new ticket.
    @Volatile var ticket = 0L

    fun revoke() {
        if (!denied.compareAndSet(false, true)) return
        transport.permissionRevoked(ticket)
    }
}

// A ticket exists until publication. An approval may retain its
// bound socket while the library is prepared. A blocked one never does.
private class Approval(
    val config: LanConfig,
    val network: LanNetwork,
    val permission: LanPermission,
    val unwatch: () -> Unit,
)

internal class DeferredListener(
    val owner: String,
    val rollback: () -> Unit,
)

private sealed interface Listener {
    class Closed(
        val reason: String? = null,
    ) : Listener

    sealed class Approved(
        val approval: Approval,
    ) : Listener

    class Binding(
        approval: Approval,
    ) : Approved(approval)

    class Staged(
        approval: Approval,
        val ticket: Long,
    ) : Approved(approval)

    class Serving(
        approval: Approval,
    ) : Approved(approval)

    sealed class Suspended(
        approval: Approval,
        val owner: String,
        val rollback: (() -> Unit)?,
    ) : Approved(approval)

    class Waiting(
        val staged: Staged,
        owner: String,
        rollback: (() -> Unit)?,
    ) : Suspended(staged.approval, owner, rollback)

    class Blocked(
        approval: Approval,
        owner: String,
        rollback: (() -> Unit)?,
    ) : Suspended(approval, owner, rollback)
}

// Closing a socket cannot cancel a rename already submitted to storage.
// Each pending write has its own identity, including a superseding Stop.
private sealed interface Storage {
    object Ready : Storage

    class Writing : Storage

    class Clearing(
        val foreground: Boolean,
    ) : Storage

    object ResetRequired : Storage

    object StopRequired : Storage
}

// All transitions run on the service main handler. The durable record is
// replaced as a unit. Never read a failed write back as the user's choice.
internal class LanController(
    initial: EngineChoice?,
    private val save: (EngineChoice, Boolean, (ChoiceWrite) -> Unit) -> Unit,
    private val transport: LanTransport,
    private val eligible: (LanConfig) -> LanNetwork?,
    private val prepare: (EngineChoice, (Boolean) -> Unit) -> Unit,
    private val deferredListener: () -> DeferredListener? = { null },
) {
    val goodbyes = LanGoodbyes()
    var choice = initial ?: EngineChoice()
        private set

    @Volatile private var listener: Listener = Listener.Closed()

    // A missing file has a known default. An unreadable file may still
    // contain a previous binding and must be cleared before any new bind.
    private var storage: Storage = if (initial == null) Storage.ResetRequired else Storage.Ready
    private val approval get() = (listener as? Listener.Approved)?.approval
    val reason get() =
        when (storage) {
            Storage.ResetRequired -> "reset_required"
            Storage.StopRequired -> "stop_required"
            else -> (listener as? Listener.Closed)?.reason
        }
    val saving get() = storage is Storage.Writing || storage is Storage.Clearing
    val serving get() = listener is Listener.Serving
    val monitoring get() = listener is Listener.Approved
    val mayResume get() = storage === Storage.Ready
    val restoring get() = listener is Listener.Suspended

    // The file sync runs before final authorization. Once the rename
    // is authorized, a later detach cannot cancel the user's choice.
    private fun persist(
        value: EngineChoice,
        authorize: () -> Boolean,
        done: (Boolean) -> Unit,
    ) {
        val write = Storage.Writing()
        storage = write
        prepare(value) { prepared ->
            if (storage !== write) return@prepare done(false)
            if (!prepared || !authorize()) {
                storage = Storage.Ready
                return@prepare done(false)
            }
            save(value, true) { result ->
                if (storage !== write) return@save done(false)
                storage = if (result == ChoiceWrite.UNCERTAIN) Storage.ResetRequired else Storage.Ready
                if (result == ChoiceWrite.SAVED) choice = value
                done(result == ChoiceWrite.SAVED)
            }
        }
    }

    fun keepForeground(
        current: () -> Boolean,
        done: (Boolean) -> Unit,
    ) {
        if (!mayResume || choice.foreground) return done(mayResume)
        persist(EngineChoice(true), current, done)
    }

    fun permitted(read: () -> Boolean): Boolean {
        val observed = approval?.permission
        if (!read()) {
            goodbyes.withdraw()
            observed?.revoke()
            return false
        }
        return observed?.revoked != true
    }

    // A network handoff can arrive without an address update for the old
    // interface. Fail any pending first publication before backend teardown.
    fun bindingLost() {
        if (listener is Listener.Approved) revoke("binding_changed")
    }

    fun interrupt() {
        if (listener is Listener.Approved) revoke(null)
    }

    private fun revoke(
        cause: String?,
        suspended: Listener.Suspended? = listener as? Listener.Suspended,
        orderly: Boolean = false,
    ) {
        val previous = listener
        listener = Listener.Closed(cause)
        if (previous is Listener.Approved) retire(previous, orderly)
        // A failed first publication deferred by Home still owns the new
        // service. Explicit Stop and replacement manage their own choices.
        if (cause != null) suspended?.rollback?.invoke()
    }

    private fun retire(
        previous: Listener.Approved,
        orderly: Boolean,
    ) {
        val old = previous.approval
        val ticket = old.permission.ticket
        if (orderly && previous is Listener.Serving && !old.permission.revoked) {
            // Transfer the original watch before retiring the socket.
            goodbyes.begin(old.network, old.permission, old.unwatch)
            if (!transport.stopLan(true, ticket)) goodbyes.finish(ticket)
            return
        }
        when (previous) {
            is Listener.Binding, is Listener.Blocked -> Unit
            is Listener.Staged, is Listener.Waiting, is Listener.Serving -> transport.stopLan(false, ticket)
        }
        old.unwatch()
    }

    // A failed Stop has no running session. Keep its retry handle available
    // to the native fallback even if the owner cannot sign in.
    fun nativeStopOwner(lifecycle: LifecycleCoordinator) =
        if (storage === Storage.StopRequired) lifecycle.setting else lifecycle.active

    // Failed startup reads have no foreground session to identify.
    fun canDisableLan(
        session: String,
        owner: String?,
    ) = if (owner == null) session.isEmpty() && storage === Storage.ResetRequired else session == owner

    fun disable(
        foreground: Boolean,
        done: (Boolean) -> Unit,
    ) {
        // Only a full Stop can supersede an approval or a LAN-only reset.
        val pending = storage
        if (pending is Storage.Clearing && pending.foreground) return done(false)
        if (!foreground && (saving || pending === Storage.StopRequired)) return done(false)
        revoke(null, orderly = true)
        clearChoice(foreground, done)
    }

    private fun clearChoice(
        foreground: Boolean,
        done: (Boolean) -> Unit,
    ) {
        val clear = Storage.Clearing(foreground)
        storage = clear
        val target = EngineChoice(!foreground && choice.foreground)
        save(target, false) { result ->
            if (storage !== clear) return@save done(false)
            val saved = result == ChoiceWrite.SAVED
            if (saved) choice = target
            storage =
                when {
                    saved -> Storage.Ready
                    foreground -> Storage.StopRequired
                    else -> Storage.ResetRequired
                }
            done(saved)
        }
    }

    // A blocked default may disappear before its blocked-status callback.
    // Only a confirmed replacement or onLost invalidates the network itself.
    fun defaultUnavailable(
        replaced: Boolean,
        owner: String?,
    ) {
        if (replaced) bindingLost() else block(owner)
    }

    fun block(owner: String?) {
        val current = listener as? Listener.Approved ?: return
        if (owner == null || current is Listener.Staged || current is Listener.Binding) return interrupt()
        if (current is Listener.Suspended && current.owner != owner) return revoke("binding_changed")
        if (current is Listener.Blocked) return
        val live = transport.stopLan(false, current.approval.permission.ticket)
        listener = Listener.Blocked(current.approval, owner, (current as? Listener.Waiting)?.rollback)
        if (current is Listener.Serving && !live) revoke("listener_failed")
    }

    private fun restorable(owner: String?): Listener.Suspended? {
        val current = listener as? Listener.Suspended ?: return null
        if (owner != current.owner || !valid(current.approval)) {
            revoke(bindingFailure())
            return null
        }
        return current
    }

    fun canRestore(owner: String?) = restorable(owner) != null

    // Reopening an approved choice never waits on storage.
    fun restore(
        owner: String?,
        preparedRevision: Long,
    ): Boolean {
        val current = restorable(owner) ?: return false
        val opened =
            when (current) {
                is Listener.Waiting -> {
                    publish(current.staged, preparedRevision)
                }

                is Listener.Blocked -> {
                    val staged = stage(current.approval, null)
                    staged != null && authorize(staged, transport.discoveryEnabled()) &&
                        publish(staged, preparedRevision)
                }
            }
        if (!opened) revoke(bindingFailure("listener_failed"), current)
        return opened
    }

    // A blocked network cannot serve requests. Its identity and permission
    // must nevertheless remain valid continuously until the unblock.
    fun checkBinding(
        permission: Boolean,
        addresses: List<LanNetwork>,
    ): Boolean {
        goodbyes.observe(permission, addresses)
        val approved = approval ?: return false
        when {
            !permission || approved.permission.revoked -> revoke("permission_required")
            approved.network !in addresses -> revoke("binding_changed")
            serving && !transport.lanActive() -> revoke("listener_failed")
            else -> return false
        }
        return true
    }

    fun open(
        options: LanConfig,
        credential: String,
        confirmedDlna: Boolean,
        current: () -> Boolean,
        done: (Boolean) -> Unit,
    ) {
        if (!mayResume || !current()) return done(false)
        // Saved addresses are drafts. Only restore(owner) can reopen a
        // temporarily blocked listener without a fresh local confirmation.
        val network = eligible(options) ?: return done(false)
        if (!transport.validateLan(options.hosts, credential)) return done(false)
        // A second settings client may have changed sharing while the
        // owner read the dialog. Reject that edit before closing the old port.
        if (transport.discoveryEnabled() != confirmedDlna) return done(false)
        revoke(null, orderly = true)
        // Keep observing the new approval throughout the durable clear.
        // The same address or permission may return before storage replies.
        val observation = LanPermission(transport)
        val unwatch = transport.watchPermission(observation)
        if (unwatch == null) {
            listener = Listener.Closed("permission_required")
            if (choice.lan != null) return clearChoice(false) { done(false) }
            return done(false)
        }
        val approved = Approval(options, network, observation, unwatch)
        listener = Listener.Binding(approved)
        if (choice.lan == null) {
            approve(approved, credential, confirmedDlna, current, done)
        } else {
            clearChoice(false) { saved ->
                if (approval !== approved) return@clearChoice done(false)
                if (!saved || !current()) {
                    interrupt()
                    return@clearChoice done(false)
                }
                approve(approved, credential, confirmedDlna, current, done)
            }
        }
    }

    private fun bindingFailure(fallback: String = "binding_changed") =
        if (approval?.permission?.revoked == true) "permission_required" else fallback

    private fun approve(
        approved: Approval,
        credential: String,
        confirmedDlna: Boolean,
        current: () -> Boolean,
        done: (Boolean) -> Unit,
    ) {
        val staged = stage(approved, credential)
        if (staged == null) {
            interrupt()
            return done(false)
        }
        val previous = choice
        persist(EngineChoice(true, approved.config), {
            current() && transport.discoveryEnabled() == confirmedDlna && authorize(staged, confirmedDlna)
        }) { saved ->
            // Only this ticket may publish after the rename. An interrupted
            // write can still commit a draft, never a new approval.
            if (listener === staged) {
                val deferred = deferredListener()
                when {
                    !saved -> {
                        interrupt()
                    }

                    !valid(approved) || transport.discoveryEnabled() != confirmedDlna -> {
                        revoke(bindingFailure())
                    }

                    deferred != null -> {
                        listener =
                            Listener.Waiting(
                                staged,
                                deferred.owner,
                                deferred.rollback.takeUnless { previous.foreground },
                            )
                    }

                    !publish(staged, 0) -> {
                        revoke(bindingFailure("listener_failed"))
                    }
                }
            } else if (saved && reason == null) {
                revoke("binding_changed")
            }
            if (saved && !serving && !restoring) {
                // A successful rename alone cannot promote a private service.
                // Reset must also target the original preference if rollback fails.
                choice = previous
                clearChoice(false) { done(false) }
            } else {
                done(saved)
            }
        }
    }

    private fun authorize(
        staged: Listener.Staged,
        confirmedDlna: Boolean,
    ): Boolean = listener === staged && valid(staged.approval) && transport.authorizeLan(staged.ticket, confirmedDlna)

    private fun valid(approved: Approval) =
        eligible(approved.config) == approved.network && !approved.permission.revoked

    private fun stage(
        approved: Approval,
        credential: String?,
    ): Listener.Staged? {
        // JNI permission reads during socket setup must see this approval.
        listener = Listener.Binding(approved)
        if (!valid(approved)) return null
        val network = approved.network
        val next = approved.config
        val ticket = transport.prepareLan(network.address, network.device, next.port, next.hosts, credential)
        if (ticket == 0L) return null
        approved.permission.ticket = ticket
        val staged = Listener.Staged(approved, ticket)
        listener = staged
        return staged.takeIf {
            valid(approved) && transport.listenLan(ticket) &&
                valid(approved) && transport.activateLan(ticket, credential)
        }
    }

    private fun publish(
        staged: Listener.Staged,
        preparedRevision: Long,
    ): Boolean {
        if (!valid(staged.approval) || !transport.publishLan(staged.ticket, preparedRevision)) return false
        listener = Listener.Serving(staged.approval)
        return true
    }
}
