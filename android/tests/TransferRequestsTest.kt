// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import org.torrplay.android.LifecycleCoordinator.Policy
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URI

private class TransferLink(
    private val status: Int?,
) : HttpURLConnection(URI("http://127.0.0.1/android-transfers").toURL()) {
    var closed = false
    var reads = 0

    override fun connect() = Unit

    override fun usingProxy() = false

    override fun disconnect() {
        check(!closed)
        closed = true
    }

    override fun getResponseCode() = status ?: throw IOException("No response")

    override fun getInputStream() = """{"revision":42}""".byteInputStream().also { reads++ }
}

private class TransferFixture(
    status: Int?,
) {
    val link = TransferLink(status)
    val failures = mutableListOf<Long>()
    val requests =
        TransferRequests({ path, method, timeout ->
            check(path == "/android-transfers")
            check(timeout == 15000)
            link.requestMethod = method
            link
        }, { failures.add(it) })

    fun verify(
        method: String,
        vararg headers: Pair<String, String>,
    ) {
        check(link.closed)
        check(link.requestMethod == method)
        check(link.requestProperties == headers.associate { (name, value) -> name to listOf(value) })
    }
}

private fun transferCommands() {
    val revision = "X-TorrPlay-Revision" to "42"
    val suspend = TransferFixture(204)
    suspend.requests.applyPolicy(Policy.SUSPEND, 42, null)
    suspend.verify("PUT", revision)
    val resume = TransferFixture(204)
    resume.requests.applyPolicy(Policy.LIBRARY, 42, null)
    resume.verify("DELETE", revision)
    val stage = TransferFixture(204)
    stage.requests.applyPolicy(Policy.STAGE_LIBRARY, 42, "foreground")
    stage.verify("DELETE", revision, "X-TorrPlay-Stage-Library" to "1")
    val restore = TransferFixture(204)
    restore.requests.prepareRestore(42)
    restore.verify("DELETE", revision, "X-TorrPlay-Preserve" to "1")
    for (fixture in listOf(suspend, resume, stage, restore)) {
        check(fixture.failures.isEmpty() && fixture.link.reads == 0)
    }
}

private fun transferFailures() {
    for (status in listOf(409, 503, 200, null)) {
        val fixture = TransferFixture(status)
        val error = runCatching { fixture.requests.prepareRestore(123) }.exceptionOrNull()
        check(error != null)
        if (status == 409) {
            check(error is TransferRequests.Superseded)
            check(fixture.failures.isEmpty())
        } else {
            check(fixture.failures == listOf(123L))
        }
        fixture.verify("DELETE", "X-TorrPlay-Revision" to "123", "X-TorrPlay-Preserve" to "1")
    }
}

private fun downloadCommands() {
    val session = "X-TorrPlay-Downloads" to "foreground"
    val snapshot = TransferFixture(200)
    check(snapshot.requests.downloads("foreground").getLong("revision") == 42L)
    snapshot.verify("GET", session)
    val wait = TransferFixture(200)
    check(wait.requests.waitForChange("foreground").getLong("revision") == 42L)
    wait.verify("GET", session, "X-TorrPlay-Wait" to "1")
    val apply = TransferFixture(200)
    apply.requests.applyPolicy(Policy.DOWNLOADS, 42, "foreground")
    apply.verify("PUT", session, "X-TorrPlay-Revision" to "42")
    check(apply.link.reads == 1)
    val refused = TransferFixture(204)
    check(runCatching { refused.requests.applyPolicy(Policy.DOWNLOADS, 42, "foreground") }.isFailure)
    check(refused.link.closed && refused.failures.isEmpty())
}

internal fun transferRequests() {
    val idle = TransferRequests({ _, _, _ -> error("Unexpected request") }, { error("Unexpected failure") })
    idle.applyPolicy(Policy.WAIT, 42, null)
    val missing = runCatching { idle.applyPolicy(Policy.DOWNLOADS, 42, null) }
    check(missing.exceptionOrNull() is IllegalArgumentException)
    transferCommands()
    transferFailures()
    downloadCommands()
}
