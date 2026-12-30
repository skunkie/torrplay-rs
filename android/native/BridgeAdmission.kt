// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import org.json.JSONObject
import java.util.Locale

internal fun dialogLocale(tag: String): Locale? =
    when (tag) {
        "en-US" -> Locale.US
        "ru" -> Locale.forLanguageTag("ru")
        else -> null
    }

// Ticket cancellation belongs to the caller. Sign-out belongs to a credential,
// including when a late sign-in response is being discarded.
internal class PendingPlayer {
    private class Launch(
        val ticket: String,
        val credential: String,
    )

    private var launch: Launch? = null
    val active get() = launch != null

    fun begin(
        ticket: String,
        credential: String,
    ) {
        launch = Launch(ticket, credential)
    }

    fun current(ticket: String) = launch?.ticket == ticket

    fun cancel(ticket: String) {
        if (current(ticket)) clear()
    }

    fun signedOut(credential: String) {
        if (credential.isNotEmpty() && launch?.credential == credential) clear()
    }

    fun clear() {
        launch = null
    }
}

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
    private data class Content(
        val streams: Int?,
        val down: Long?,
        val up: Long?,
        val language: Locale?,
    )

    private var displayed = Content(null, null, null, null)

    fun update(
        stats: JSONObject?,
        allowed: Boolean,
        force: Boolean = false,
        locale: Locale? = null,
        render: (JSONObject?) -> Unit,
    ) {
        val current = stats.takeIf { allowed }
        val next =
            Content(current?.getInt("streaming_torrents"), current?.optLong("down"), current?.optLong("up"), locale)
        if (!force && displayed == next) return
        render(current)
        displayed = next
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
