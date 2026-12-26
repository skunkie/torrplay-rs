// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import android.os.Handler
import android.os.Looper
import org.json.JSONObject
import java.util.concurrent.Executor

// Own the bridge attempt through authorization, promotion and the storage
// receipt. Lifecycle transitions and notification calls stay on main.
internal class ForegroundRequests(
    private val service: BackendService,
    private val requests: Executor,
    private val endpoint: () -> Endpoint?,
    private val show: (JSONObject) -> Boolean,
    private val rollback: (Boolean) -> Unit,
    private val observe: (Endpoint, String) -> Unit,
) {
    private val lifecycle = service.lifecycle
    private val lan = service.lan
    private val main = Handler(Looper.getMainLooper())
    private val foregroundSetting get() = lifecycle.setting
    private val foregroundId get() = lifecycle.active
    private val preferenceId get() = lifecycle.preference

    private fun foregroundBusy() = lifecycle.promoting || foregroundId != null || lifecycle.recovering

    private fun existingForeground(
        message: JSONObject,
        resume: Boolean,
        current: () -> Boolean,
        answer: (Int) -> Unit,
    ): Boolean {
        val setup = message.has("lan")
        val active = foregroundId
        when {
            !lan.controller.mayResume -> {
                answer(503)
            }

            setup && message.optString("session") != foregroundSetting.orEmpty() -> {
                answer(409)
            }

            active != null && current() && (setup || resume) -> {
                lan.open(message, { current() && foregroundId == active }) { opened ->
                    if (opened && setup) observeIfHidden(active)
                    answer(if (opened || resume) 200 else 503)
                }
            }

            resume && (lifecycle.resumeBlocked || preferenceId == null || active != null) -> {
                answer(200)
            }

            else -> {
                return false
            }
        }
        return true
    }

    private fun observeIfHidden(active: String) {
        if (!lifecycle.visible) endpoint()?.let { observe(it, active) }
    }

    private fun promote(
        id: String,
        stats: JSONObject,
        message: JSONObject,
        resume: Boolean,
        current: () -> Boolean,
        done: (Boolean) -> Unit,
    ) {
        lifecycle.promotingSession(id)

        fun finish(saved: Boolean) {
            done(lifecycle.completePromotion(id, saved, rollback))
        }
        if (!show(stats)) return finish(false)
        if (message.has("lan") || resume) {
            lan.open(message, { current() && foregroundId == id }) { opened ->
                if (resume && !opened) {
                    service.report(R.string.lan_failed)
                }
                finish(opened || resume)
            }
        } else {
            lan.controller.keepForeground({ current() && foregroundId == id }, ::finish)
        }
    }

    internal fun enableForeground(
        message: JSONObject,
        current: () -> Boolean,
        start: ForegroundStart? = null,
        reply: (JSONObject) -> Unit,
    ) {
        fun answer(code: Int) {
            reply(
                JSONObject()
                    .put("status", code)
                    .put("lan", lan.status())
                    .put("session", foregroundSetting)
                    .put("active", foregroundId != null),
            )
        }
        if (existingForeground(message, start == null, current, ::answer)) return
        val unavailable = foregroundBusy()
        val server = endpoint()
        if (server == null || !current() || unavailable) {
            return answer(409)
        }
        val credential = message.optJSONObject("headers")?.optString("authorization").orEmpty()
        val attempt = if (start == null) lifecycle.begin(credential, resume = true) else start.begin(credential)
        if (attempt == null) return answer(409)
        val id =
            java.util.UUID
                .randomUUID()
                .toString()
        try {
            requests.execute {
                val stats = server.authorizedDownloads(id, message)
                main.post {
                    if (!lifecycle.finish(attempt)) return@post answer(409)
                    if (!current() || stats == null || server !== endpoint() || foregroundBusy()) {
                        return@post answer(503)
                    }
                    promote(id, stats, message, start == null, current) { promoted ->
                        if (promoted) observe(server, id)
                        answer(if (promoted) 200 else 503)
                    }
                }
            }
        } catch (_: java.util.concurrent.RejectedExecutionException) {
            lifecycle.finish(attempt)
            answer(503)
        }
    }
}
