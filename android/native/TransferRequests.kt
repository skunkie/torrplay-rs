// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import org.json.JSONObject
import org.torrplay.android.LifecycleCoordinator.Policy
import java.net.HttpURLConnection

private const val POLICY_TIMEOUT_MS = 15000
private const val TRANSFERS = "/android-transfers"

internal class TransferRequests(
    private val connection: (String, String, Int) -> HttpURLConnection,
    private val failed: (Long) -> Unit,
) {
    fun applyPolicy(
        policy: Policy,
        revision: Long,
        session: String?,
    ) {
        when (policy) {
            Policy.WAIT -> return
            Policy.SUSPEND -> suspendAll(revision)
            Policy.LIBRARY -> resumeLibrary(revision)
            Policy.STAGE_LIBRARY -> stageLibrary(revision)
            Policy.DOWNLOADS -> applyDownloads(requireNotNull(session), revision)
        }
    }

    fun suspendAll(revision: Long) = change(revision, "PUT")

    private fun resumeLibrary(revision: Long) = change(revision, "DELETE")

    private fun stageLibrary(revision: Long) = change(revision, "DELETE", "X-TorrPlay-Stage-Library")

    // Register replacement handles without reopening network traffic.
    fun prepareRestore(revision: Long) = change(revision, "DELETE", "X-TorrPlay-Preserve")

    internal class Superseded : Exception()

    private fun change(
        revision: Long,
        method: String,
        flag: String? = null,
    ) {
        val link = connection(TRANSFERS, method, POLICY_TIMEOUT_MS)
        var accepted = false
        try {
            link.setRequestProperty("X-TorrPlay-Revision", revision.toString())
            if (flag != null) link.setRequestProperty(flag, "1")
            val code = link.responseCode
            // A newer revision owns the fence. Abort this caller without
            // shutting down the replacement for a lost reply.
            accepted = code == 204 || code == 409
            if (code == 409) throw Superseded()
            check(code == 204)
        } finally {
            if (!accepted) failed(revision)
            link.disconnect()
        }
    }

    fun downloads(id: String) = stats(id, "GET") {}

    fun waitForChange(id: String) = stats(id, "GET") { it.setRequestProperty("X-TorrPlay-Wait", "1") }

    private fun applyDownloads(
        id: String,
        revision: Long,
    ) {
        stats(id, "PUT") { it.setRequestProperty("X-TorrPlay-Revision", revision.toString()) }
    }

    private fun stats(
        id: String,
        method: String,
        configure: (HttpURLConnection) -> Unit,
    ): JSONObject {
        val link = connection(TRANSFERS, method, POLICY_TIMEOUT_MS)
        try {
            link.setRequestProperty("X-TorrPlay-Downloads", id)
            configure(link)
            check(link.responseCode == 200)
            return link.inputStream.bufferedReader().use { JSONObject(it.readText()) }
        } finally {
            link.disconnect()
        }
    }
}
