// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import android.content.Intent
import android.net.Uri
import android.os.Handler
import android.util.Base64
import org.json.JSONObject
import java.util.concurrent.Executor
import java.util.concurrent.RejectedExecutionException

private const val GRANT_TIMEOUT_MS = 4000

internal class ExternalPlayback(
    private val worker: Executor,
    private val main: Handler,
    private val prepareGrant: () -> String?,
    private val revokeGrant: (String) -> Unit,
) {
    fun launch(
        server: Endpoint,
        message: JSONObject,
        serviceId: String,
        current: () -> Boolean,
        dispatch: (Intent) -> Unit,
        reply: (Boolean) -> Unit,
    ) {
        try {
            worker.execute {
                val ticket = prepareGrant()
                val uri = ticket?.let { runCatching { grant(server, message, serviceId, it) }.getOrNull() }
                main.post {
                    val sent =
                        dispatchExternal(ticket, current, revokeGrant) {
                            if (uri == null) return@dispatchExternal false
                            dispatch(Intent(Intent.ACTION_VIEW).setDataAndType(uri, "video/*"))
                            true
                        }
                    reply(sent)
                }
            }
        } catch (_: RejectedExecutionException) {
            reply(false)
        }
    }

    private fun grant(
        server: Endpoint,
        message: JSONObject,
        serviceId: String,
        ticket: String,
    ): Uri {
        val path = message.getString("path")
        require(path.matches(Regex("/api/v1/torrents/[A-Za-z0-9_-]+/files/[A-Za-z0-9_-]+/content")))
        val torrent = path.substringBefore("/files/")

        fun request(target: String) =
            JSONObject()
                .put("headers", message.getJSONObject("headers"))
                .put("path", target)

        fun read(target: String): JSONObject {
            val result = server.request(request(target).put("method", "GET"), timeout = GRANT_TIMEOUT_MS)
            check(result.getInt("status") == 200)
            return JSONObject(String(Base64.decode(result.getString("body"), Base64.DEFAULT)))
        }
        val state = read(torrent).getString("observed_state")
        val desired = read("$torrent/configuration").getString("desired_state")
        check(permitsExternalPlayback(state, desired))
        val grant =
            request(path)
                .put("method", "HEAD")
                .put("grant", "external")
                .put("owner", serviceId)
                .put("ticket", ticket)
        return Uri.parse(server.request(grant, timeout = GRANT_TIMEOUT_MS).getString("url"))
    }
}
