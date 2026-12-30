// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import android.os.Handler
import org.json.JSONObject
import java.util.concurrent.Executor

internal class CheckpointRecovery(
    private val saves: Executor,
    private val main: Handler,
    private val endpoint: () -> Endpoint?,
    private val visible: () -> Boolean,
    private val archiving: () -> Boolean,
    private val failedSave: () -> Unit,
) {
    fun resume(
        server: Endpoint,
        message: JSONObject,
    ) {
        recovery++
        reconcile(server, message, server.checkpoints.pending().iterator(), recovery)
    }

    // Yield the save lane between records. A slow recovery must not fill
    // the queue or starve a new watch.
    @Volatile private var recovery = 0L

    private fun reconcile(
        server: Endpoint,
        message: JSONObject,
        paths: Iterator<String>,
        epoch: Long,
    ) {
        if (server !== endpoint() || !paths.hasNext() || epoch != recovery || !visible()) return
        try {
            saves.execute {
                if (server !== endpoint() || epoch != recovery || archiving()) return@execute
                val path = paths.next()
                runCatching { server.checkpoints.recover(server, message, path) }
                    .onFailure { failedSave() }
                reconcile(server, message, paths, epoch)
            }
        } catch (_: java.util.concurrent.RejectedExecutionException) {
            failedSave()
        }
    }

    fun recoverPath(
        server: Endpoint,
        message: JSONObject,
        reply: (JSONObject) -> Unit,
    ) {
        val failed = JSONObject().put("status", 503)
        val path = message.getString("path")
        saves.execute {
            val recovered =
                runCatching {
                    check(server === endpoint() && visible())
                    server.checkpoints.recover(server, message, path, handoff = true)
                    path !in server.checkpoints.pending()
                }.getOrDefault(false)
            main.post {
                reply(
                    if (recovered &&
                        server === endpoint()
                    ) {
                        JSONObject().put("status", 204)
                    } else {
                        failed
                    },
                )
            }
        }
    }
}
