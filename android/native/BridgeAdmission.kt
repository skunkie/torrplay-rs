// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import org.json.JSONObject

internal fun JSONObject.revokesToken() =
    !has("action") && !has("grant") && optString("method") == "DELETE" &&
        optString("path").matches(Regex("/api/v1/access-tokens/[A-Za-z0-9_-]+"))

// Local cleanup remains available while peer traffic is fenced. Only
// exact media capability paths may bypass network admission.
internal fun JSONObject.localRelease() =
    (
        optString("action") == "cancelSubtitle" &&
            optString("owner").isNotEmpty() && optString("selection").isNotEmpty()
    ) ||
        revokesToken() || (optString("action") == "endWatch" && optString("owner").isNotEmpty()) ||
        (
            !has("action") && !has("grant") && optString("method") == "DELETE" &&
                optString("path").matches(Regex("/android-media/[0-9a-f]{64}"))
        )

// A temporary preload can expire while the player chooser is open.
// The first content GET resumes grace only for a started registration.
internal fun permitsExternalPlayback(
    observed: String,
    desired: String,
): Boolean = desired == "started" && observed in listOf("downloading", "idle", "in_grace")

// Polls continue while Android blocks the network. Compare with the last
// notification so unchanged rates reappear when access returns.
internal class TransferDisplay {
    private var displayed: JSONObject? = null

    fun update(
        stats: JSONObject?,
        allowed: Boolean,
        force: Boolean = false,
        render: (JSONObject?) -> Unit,
    ) {
        val current = stats.takeIf { allowed }
        val previous = displayed
        if (!force && previous?.getInt("streaming_torrents") == current?.getInt("streaming_torrents") &&
            previous?.optLong("down") == current?.optLong("down") &&
            previous?.optLong("up") == current?.optLong("up")
        ) {
            return
        }
        render(current)
        displayed = current
    }
}

internal fun dispatchExternal(
    ticket: String?,
    current: () -> Boolean,
    revoke: (String) -> Unit,
    dispatch: () -> Boolean,
): Boolean {
    if (ticket == null) return false
    val sent = runCatching { current() && dispatch() }.getOrDefault(false)
    if (!sent) revoke(ticket)
    return sent
}
