// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import android.app.AppOpsManager
import android.content.pm.PackageManager
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.os.Build
import android.os.Handler
import android.os.Looper
import org.json.JSONArray
import org.json.JSONObject
import java.net.Inet4Address
import java.util.UUID
import java.util.concurrent.Executors

internal const val LAN_PERMISSION = "android.permission.ACCESS_LOCAL_NETWORK"
private const val LAN_PERMISSION_API = 37

// Only the service's main thread owns the binding. Never persist a token
// or infer approval from the destination address alone.
internal class LanAccess(
    private val context: BackendService,
    private val networks: ConnectivityManager,
    boot: Int?,
    private val syncDirectory: (java.io.File) -> Unit,
    private val current: () -> Network?,
) : LanTransport {
    private val epoch = boot?.toString() ?: UUID.randomUUID().toString()

    private companion object {
        val storage = Executors.newSingleThreadExecutor()
    }

    private val main = Handler(Looper.getMainLooper())
    private val record by lazy { AtomicRecord(context.noBackupFilesDir, "engine-choice.json", syncDirectory) }
    private val store by lazy { EngineChoiceStore(record) }

    @Volatile var controller = controllerFor(EngineChoice())
        private set

    private fun controllerFor(initial: EngineChoice?) =
        LanController(initial, ::save, this, ::eligible, ::prepare) {
            context.lifecycle.waitingListenerOwner?.let { owner ->
                DeferredListener(owner) {
                    if (owner == context.foregroundId) context.disableForeground(owner)
                }
            }
        }

    override fun permissionRevoked(ticket: Long) {
        if (ticket != 0L) revokeLan(ticket)
        main.post { context.permissionChanged() }
    }

    private fun hasPermission() =
        Build.VERSION.SDK_INT < LAN_PERMISSION_API ||
            context.checkSelfPermission(LAN_PERMISSION) == PackageManager.PERMISSION_GRANTED

    fun permitted(): Boolean = controller.permitted(::hasPermission)

    private var multicastLock: android.net.wifi.WifiManager.MulticastLock? = null

    @Synchronized
    fun multicast(
        acquire: Boolean,
        approved: Network?,
    ): Boolean {
        if (!acquire) {
            multicastLock?.release()
            multicastLock = null
            return true
        }
        val network = approved ?: return false
        val capabilities = networks.getNetworkCapabilities(network) ?: return false
        if (!capabilities.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)) {
            return capabilities.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)
        }
        val wifi = context.applicationContext.getSystemService(android.net.wifi.WifiManager::class.java) ?: return false
        multicastLock = wifi.createMulticastLock("TorrPlay:DLNA").apply { acquire() }
        return true
    }

    fun finishGoodbye() = controller.goodbyes.withdraw()

    // Called from the native discovery worker for an orderly goodbye.
    @Suppress("unused")
    private fun goodbyeAllowed(ticket: Long): Boolean {
        val addresses = runCatching { currentNetworks(networks.activeNetwork) }.getOrDefault(emptyList())
        return controller.goodbyes.allows(ticket, hasPermission(), addresses)
    }

    @Suppress("unused")
    private fun goodbyeFinished(ticket: Long) {
        main.post { controller.goodbyes.finish(ticket) }
    }

    override fun watchPermission(approval: LanPermission): (() -> Unit)? {
        if (Build.VERSION.SDK_INT < LAN_PERMISSION_API) return {}
        val op = AppOpsManager.permissionToOp(LAN_PERMISSION) ?: return null
        val manager = context.getSystemService(AppOpsManager::class.java) ?: return null
        // A mode change followed by an immediate regrant can be delivered
        // after the permission reads as granted again. Require fresh consent.
        val listener = AppOpsManager.OnOpChangedListener { _, _ -> approval.revoke() }
        runCatching { manager.startWatchingMode(op, context.packageName, listener) }.onFailure {
            approval.revoke()
            return null
        }
        return { runCatching { manager.stopWatchingMode(listener) } }
    }

    fun initialize(ready: () -> Unit) {
        storage.execute {
            val initial = EngineChoice.load(record::read)
            main.post {
                controller = controllerFor(initial)
                ready()
            }
        }
    }

    private fun prepare(
        choice: EngineChoice,
        done: (Boolean) -> Unit,
    ) {
        storage.execute {
            val prepared = runCatching { record.prepare(choice.encode()) }.isSuccess
            main.post { done(prepared) }
        }
    }

    private fun save(
        choice: EngineChoice,
        prepared: Boolean,
        done: (ChoiceWrite) -> Unit,
    ) {
        storage.execute {
            val saved = runCatching { store.save(choice, prepared) }.getOrDefault(ChoiceWrite.UNCERTAIN)
            main.post { done(saved) }
        }
    }

    external override fun listenLan(ticket: Long): Boolean

    external override fun validateLan(
        names: String,
        credential: String?,
    ): Boolean

    external override fun prepareLan(
        address: String,
        device: String,
        port: Int,
        hosts: String,
        credential: String?,
    ): Long

    external override fun activateLan(
        ticket: Long,
        credential: String?,
    ): Boolean

    private external fun revokeLan(ticket: Long)

    external override fun stopLan(
        orderly: Boolean,
        ticket: Long,
    ): Boolean

    private external fun lanReady(): Boolean

    external override fun discoveryEnabled(): Boolean

    external override fun authorizeLan(
        ticket: Long,
        confirmedDlna: Boolean,
    ): Boolean

    external override fun publishLan(
        ticket: Long,
        preparedRevision: Long,
    ): Boolean

    external override fun lanActive(): Boolean

    private fun candidates() = runCatching { currentNetworks(current()) }.getOrDefault(emptyList())

    fun checkBinding(
        network: Network?,
        properties: LinkProperties?,
        capabilities: NetworkCapabilities?,
    ): Boolean {
        if (!controller.monitoring && !controller.goodbyes.active()) return false
        val observed = runCatching { currentNetworks(network, properties, capabilities) }.getOrDefault(emptyList())
        return controller.checkBinding(permitted(), observed)
    }

    private fun eligible(config: LanConfig) =
        candidates().firstOrNull {
            it.permits(config.network, permitted(), config.port)
        }

    private fun currentNetworks(
        network: Network?,
        links: LinkProperties? = null,
        capabilities: NetworkCapabilities? = null,
    ): List<LanNetwork> {
        if (network == null) return emptyList()
        val caps = capabilities ?: networks.getNetworkCapabilities(network) ?: return emptyList()
        val wifi = caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)
        val ethernet = caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)
        if ((!wifi && !ethernet) || caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN)) return emptyList()
        val properties = links ?: networks.getLinkProperties(network) ?: return emptyList()
        val device = properties.interfaceName ?: return emptyList()
        val transport = if (wifi) "Wi-Fi" else "Ethernet"
        return properties.linkAddresses.sortedBy { it.address !is Inet4Address }.mapNotNull { link ->
            val ip = link.address
            if (ip.isLoopbackAddress || ip.isMulticastAddress || ip.isLinkLocalAddress ||
                ip.isAnyLocalAddress
            ) {
                return@mapNotNull null
            }
            val address = ip.hostAddress ?: return@mapNotNull null
            LanNetwork(epoch, network.networkHandle, device, address, link.prefixLength, transport)
        }
    }

    fun selected(identity: String) = candidates().firstOrNull { it.identity == identity }

    fun status(): JSONObject {
        val granted = permitted()
        if (!granted) context.permissionChanged()
        val choices = candidates()
        val saved = controller.choice.lan
        val approved = choices.firstOrNull { it.identity == saved?.network }
        val next = approved ?: choices.firstOrNull()
        val active = approved?.takeIf { controller.serving && granted && lanReady() }
        val addresses = JSONArray()
        choices.forEach { addresses.put(JSONObject().put("network", it.identity).put("host", it.host)) }
        return JSONObject()
            .put("enabled", controller.serving || controller.restoring)
            .put("reason", controller.reason)
            .put("network", next?.identity)
            .put("savedHost", saved?.host?.takeIf { active == null })
            .put("host", next?.host)
            .put("addresses", addresses)
            .put("port", saved?.port ?: DEFAULT_LAN_PORT)
            .put("hosts", saved?.hosts.orEmpty())
            .put("origin", active?.let { "http://${it.host}:${saved?.port}" })
    }

    fun open(
        request: JSONObject,
        current: () -> Boolean,
        done: (Boolean) -> Unit,
    ) {
        val options =
            request.optJSONObject("lan")?.let {
                val network = selected(it.optString("network")) ?: return done(false)
                LanConfig(network.identity, network.host, it.optInt("port", 0), it.optString("hosts"))
            } ?: return done(false)
        val credential = request.optJSONObject("headers")?.optString("authorization").orEmpty()
        controller.open(options, credential, request.optBoolean("confirmedDlna"), current, done)
    }
}
