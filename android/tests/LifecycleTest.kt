// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android
import org.json.JSONObject
import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.InputStream
import java.io.OutputStream
import java.nio.file.Files
import java.util.Base64
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executor
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.TimeUnit

private fun pickerReturnRestartsBoundService() {
    var started = false
    var bindings = 0

    fun enter(bound: Boolean) =
        startAndBindBackend(
            bound,
            { started = true },
            {
                check(started)
                bindings++
                true
            },
        )
    val bound = enter(false)
    check(bound && started && bindings == 1)
    // The archive deadline expires while the picker retains its binding.
    started = false
    check(enter(bound))
    check(started && bindings == 1)
}

private fun blockedMeteredStartup() {
    val saved = restoredMeteredHandle(4, 4, 123L, null)
    check(saved == 123L)
    check(restoredMeteredHandle(4, 4, saved, 123L) == saved)
    check(restoredMeteredHandle(4, 4, saved, 456L) == null)
    check(restoredMeteredHandle(5, 4, saved, null) == null)
    check(restoredMeteredHandle(null, 4, saved, null) == null)
    check(restoredMeteredHandle(4, 4, 0L, null) == null)
}

private fun promotionAndAttachment() {
    val lifecycle = LifecycleCoordinator()
    lifecycle.restorePreference()
    check(lifecycle.unclaimed(false, false, false))
    check(!lifecycle.unclaimed(true, false, false))
    check(lifecycle.begin("A", true) == null)
    lifecycle.attach()
    val signedOut = checkNotNull(lifecycle.begin("A", true))
    check(lifecycle.recoveryBlocked(false))
    lifecycle.signedOut("A")
    val current = checkNotNull(lifecycle.begin("B", true))
    check(!lifecycle.finish(signedOut))
    lifecycle.signedOut("A")
    check(lifecycle.finish(current))
    check(!lifecycle.recoveryBlocked(false))
    check(lifecycle.recoveryBlocked(true))
    val interrupted = checkNotNull(lifecycle.begin("B", false))
    lifecycle.interrupt()
    check(!lifecycle.finish(interrupted))
    lifecycle.attach()
    check(lifecycle.begin("B", true) == null)
    lifecycle.detach()
    lifecycle.attach()
    val pending = checkNotNull(lifecycle.begin("B", true))
    check(lifecycle.disable(lifecycle.setting))
    check(!lifecycle.finish(pending))
    check(lifecycle.setting == null)
    lifecycle.promotingSession("first")
    lifecycle.promoted()
    lifecycle.endSession()
    lifecycle.promotingSession("next")
    check(!lifecycle.disable("first"))
    check(lifecycle.active == "next")
    check(lifecycle.recoveryBlocked(false))
    lifecycle.fence(4)
    check(!lifecycle.accepts(true, 2))
    check(!lifecycle.accepts(false, 4))
    check(lifecycle.accepts(true, 4))
    check(lifecycle.observation(true, "next", 2) == LifecycleCoordinator.Observation.RESTART)
    check(lifecycle.observation(true, "first", 4) == LifecycleCoordinator.Observation.IGNORE)
    check(lifecycle.observation(false, "next", 4) == LifecycleCoordinator.Observation.IGNORE)
    check(lifecycle.observation(true, "next", 4) == LifecycleCoordinator.Observation.APPLY)
    check(!showForegroundStop(false, false, false, false))
    check(!showForegroundStop(true, true, true, true))
    check(showForegroundStop(true, false, true, true))
    check(showForegroundStop(true, true, false, true))
    check(showForegroundStop(true, true, true, false))
}

private fun staleStopDuringNetworkReplacement() {
    val owner = LifecycleCoordinator()
    owner.promotingSession("new")
    owner.detach()
    // No bound activity or runtime while waiting for network verification.
    check(!owner.disable("old"))
    check(!owner.unclaimed(false, true, false))
    check(!owner.unclaimed(false, false, false))
    check(owner.disable("new"))
    owner.endSession()
    check(owner.unclaimed(false, false, false))
}

private fun transferPolicy() {
    val owner = LifecycleCoordinator()
    check(owner.allowsRequest("cancelExternal", false, false))
    check(!owner.allowsRequest("reserve", false, false))
    check(!owner.allowsRequest("external", false, false))
    check(owner.allowsRequest("external", true, false))
    for (foreground in listOf(false, true)) {
        owner.attach()
        if (foreground) owner.promotingSession("foreground")
        check(owner.policy(true, false) == LifecycleCoordinator.Policy.LIBRARY)
        check(owner.policy(false, false) == LifecycleCoordinator.Policy.WAIT)
        owner.fence(20)
        owner.detach()
        owner.invalidate()
        check(!owner.accepts(true, 20))
        val hidden = if (foreground) LifecycleCoordinator.Policy.LIBRARY else LifecycleCoordinator.Policy.SUSPEND
        check(owner.policy(true, false, serving = true) == hidden)
        val staged = if (foreground) LifecycleCoordinator.Policy.STAGE_LIBRARY else LifecycleCoordinator.Policy.SUSPEND
        check(owner.policy(true, false, resuming = true) == staged)
        check(owner.policy(false, false, resuming = true) == LifecycleCoordinator.Policy.WAIT)
        check(owner.policy(false, false, serving = true) == LifecycleCoordinator.Policy.WAIT)
        check(owner.policy(true, true, serving = true) == LifecycleCoordinator.Policy.WAIT)
        check(
            owner.policy(true, false) ==
                if (foreground) {
                    LifecycleCoordinator.Policy.DOWNLOADS
                } else {
                    LifecycleCoordinator.Policy.SUSPEND
                },
        )
    }
}

private fun finalSampleDuringDetach() {
    val window = FinalSampleWindow()
    window.retire("first", 1000)
    check(window.accept("first", true, 1001))
    check(!window.accept("other", true, 1001))
    check(!window.accept("first", false, 1001))
    window.retire(null, 2100)
    window.retire("first", 2200)
    check(window.accept("first", true, 2999))
    check(!window.accept("first", true, 3000))
    window.retire("next", 3000)
    check(!window.accept("first", true, 3001))
    window.clear()
    check(!window.accept("next", true, 3002))
}

private fun failedProviderCloseReleasesImport() {
    val directory = Files.createTempDirectory("provider-close").toFile()
    try {
        val provider =
            object : ByteArrayInputStream(byteArrayOf(1)) {
                override fun close(): Unit = throw java.io.IOException("Provider close failed")
            }
        lateinit var item: TorrentImport
        val result =
            readTorrentImport { staged ->
                provider.use { input ->
                    item = TorrentImport.stage(directory, input) { false }
                    staged(item)
                }
            }
        check(result == null && !item.available(item.id))
    } finally {
        check(directory.delete())
    }
}

private fun nativeImports() {
    check(fitsMagnetLimit("x".repeat(8192)))
    check(!fitsMagnetLimit("x".repeat(8193)))
    val link = "magnet:?xt=urn:btih:" + "a".repeat(40) + "&dn="
    val boundary = link + "x".repeat(8191 - link.length) + "🎬"
    check(fitsMagnetLimit(boundary))
    check(!fitsMagnetLimit(boundary + "x"))
    val directory = Files.createTempDirectory("imports").toFile()
    try {
        val bytes = byteArrayOf(0, -1, 9, 10, 13, 92)
        val canceled = mutableListOf<String>()
        val slot = ImportSlot { canceled.add(it) }
        val first = TorrentImport.stage(directory, ByteArrayInputStream(bytes)) { false }
        slot.replace(first)
        slot.replace(null)
        check(slot.current === first && first.available(first.id))
        val replacement = TorrentImport.stage(directory, ByteArrayInputStream(bytes)) { false }
        slot.replace(replacement)
        slot.discard(first.id)
        check(canceled == listOf(first.id))
        check(!first.available(first.id) && replacement.available(replacement.id))
        slot.discard()
        check(canceled == listOf(first.id, replacement.id))
        check(!replacement.available(replacement.id))
        TorrentImport.stage(directory, ByteArrayInputStream(bytes)) { false }.use { staged ->
            check(directory.list()!!.isEmpty())

            fun write(
                id: String,
                create: Boolean,
                storage: String = "disk",
            ): String {
                val output = ByteArrayOutputStream()
                var size = 0L
                staged.upload(id, create, "persisted", storage) { _, length ->
                    size = length
                    output
                }
                check(output.size().toLong() == size)
                return output.toString(Charsets.ISO_8859_1)
            }
            check(runCatching { write("wrong", true) }.isFailure)
            check(write(staged.id, false).contains(String(bytes, Charsets.ISO_8859_1)))
            check(
                runCatching {
                    staged.upload(staged.id, true, "persisted", "disk") { _, _ -> error("offline") }
                }.isFailure,
            )
            check(staged.available(staged.id))
            check(write(staged.id, true).contains("name=\"storage_mode\"\r\n\r\ndisk"))
            check(runCatching { write(staged.id, true) }.isFailure)
            staged.complete(409)
            check(staged.available(staged.id))
            check(write(staged.id, true, "memory").contains("memory"))
            staged.complete(201)
            check(!staged.available(staged.id))
            check(runCatching { write(staged.id, true) }.isFailure)
        }
        TorrentImport.stage(directory, ByteArrayInputStream(bytes)) { false }.use { staged ->
            val failed =
                runCatching {
                    staged.upload(staged.id, true, "temporary", "") { _, _ ->
                        object : OutputStream() {
                            override fun write(b: Int) = error("lost connection")
                        }
                    }
                }
            check(failed.isFailure && !staged.available(staged.id))
        }

        fun sized(length: Int) =
            object : InputStream() {
                var left = length

                override fun read(): Int = error("Unexpected unbuffered read")

                override fun read(
                    buffer: ByteArray,
                    offset: Int,
                    count: Int,
                ): Int {
                    if (left == 0) return -1
                    return minOf(left, count).also { left -= it }
                }
            }
        TorrentImport.stage(directory, sized(TorrentImport.LIMIT)) { false }.use { staged ->
            staged.upload(staged.id, false, "", "") { _, n ->
                check(n > TorrentImport.LIMIT)
                OutputStream.nullOutputStream()
            }
        }
        check(
            runCatching {
                TorrentImport.stage(directory, sized(TorrentImport.LIMIT + 1)) { false }
            }.exceptionOrNull() is IllegalArgumentException,
        )
        check(runCatching { TorrentImport.stage(directory, sized(100)) { true } }.isFailure)
    } finally {
        check(directory.delete())
    }
}

private fun overlappingServicesShareJournal() {
    val directory = Files.createTempDirectory("journal").toFile()
    val owner = CheckpointCoordinator { _: java.io.File -> mutableListOf<String>() }
    val old = owner.open(directory)
    val draining = CountDownLatch(1)
    val release = CountDownLatch(1)
    val network = CountDownLatch(1)
    try {
        val slow = owner.saves.submit { check(network.await(5, TimeUnit.SECONDS)) }
        val first =
            owner.journal.submit {
                draining.countDown()
                check(release.await(5, TimeUnit.SECONDS))
                old.add("final")
            }
        check(draining.await(5, TimeUnit.SECONDS))
        val replacement = owner.open(directory)
        val second = owner.journal.submit { replacement.add("next") }
        release.countDown()
        first.get(2, TimeUnit.SECONDS)
        second.get(2, TimeUnit.SECONDS)
        check(replacement == listOf("final", "next"))
        network.countDown()
        slow.get(2, TimeUnit.SECONDS)
    } finally {
        release.countDown()
        network.countDown()
        for (executor in listOf(owner.journal, owner.saves)) {
            executor.shutdown()
            check(executor.awaitTermination(5, TimeUnit.SECONDS))
        }
        check(directory.delete())
    }
}

private fun replayJournalAfterTimeout(
    sameProcess: Boolean,
    deferDuringPut: Boolean = false,
) {
    val file =
        object : CheckpointFile {
            private var saved: ByteArray? = null

            override fun read() = saved?.copyOf()

            override fun write(bytes: ByteArray) {
                saved = bytes.copyOf()
            }
        }
    val path = "/api/v1/profiles/p/torrents/t/progress/f"
    val attempts = mutableListOf<JSONObject>()
    val api =
        object : CheckpointApi {
            override val generation = "backend"
            var onPut: (() -> Unit)? = null
            var revision = 0
            var viewed = false

            override fun checkpointRequest(call: JSONObject): JSONObject {
                val body =
                    when {
                        call.getString("method") == "PUT" -> {
                            val update = JSONObject(String(Base64.getDecoder().decode(call.getString("body"))))
                            attempts.add(update)
                            onPut?.invoke()
                            if (!deferDuringPut && attempts.size <= 2) throw java.net.SocketTimeoutException()
                            check(update.getString("expected_revision") == "r$revision")
                            val sample = update.getJSONObject("progress")
                            check(sample.getBoolean("viewed") == viewed)
                            if (sample.getDouble("position_seconds") == 90.198) viewed = true
                            revision++
                            JSONObject().put("revision", "r$revision").put("viewed", viewed)
                        }

                        call.getString("path") == "$path/snapshot" -> {
                            JSONObject().put("revision", "r$revision").put("temporary", false)
                        }

                        else -> {
                            JSONObject("""{"info_hashes":[{"value":"test"}]}""")
                        }
                    }
                return JSONObject()
                    .put("status", 200)
                    .put("body", Base64.getEncoder().encodeToString(body.toString().toByteArray()))
            }
        }
    val journal = Checkpoints(file)
    val message = JSONObject().put("path", path).put("generation", api.generation).put("headers", JSONObject())
    val snapshot = journal.snapshot(api, message)
    message.put("writer", snapshot.getString("writer")).put("duration", 100.22)
    journal.record(message.put("position", 10.0))
    if (deferDuringPut) {
        api.onPut = {
            api.onPut = null
            val window = FinalSampleWindow()
            window.retire(api.generation, 1000)
            window.retire(null, 1250)
            val final = JSONObject(message.toString()).put("final", true).put("position", 90.198)
            check(window.accept(final.getString("generation"), final.getBoolean("final"), 1500))
            val stale = JSONObject(final.toString()).put("writer", "obsolete")
            check(runCatching { journal.defer(stale) }.exceptionOrNull() is StaleWriter)
            journal.defer(final)
            window.clear()
            check(!window.accept(api.generation, true, 1600))
        }
        check(journal.save(api, message) == SaveOutcome.JOURNALED)
        check(attempts.size == 1 && journal.pending() == listOf(path))
        journal.recover(api, message, path, handoff = true)
        check(attempts.size == 2 && journal.pending().isEmpty())
        check(attempts.last().getJSONObject("progress").getDouble("position_seconds") == 90.198)
        return
    }
    check(journal.save(api, message) == SaveOutcome.JOURNALED)
    for (sample in listOf(20.0, 30.0, 40.0)) {
        val before = file.read()
        message.put("position", sample)
        check(runCatching { journal.record(message) }.exceptionOrNull() is IllegalStateException)
        check(runCatching { journal.defer(message) }.exceptionOrNull() is IllegalStateException)
        check(before.contentEquals(file.read()))
    }
    journal.recover(api, message, path)
    check(attempts.size == 2)
    journal.record(message.put("final", true).put("position", 90.198))
    journal.record(message.put("position", 45.0))
    check(journal.save(api, message) == SaveOutcome.JOURNALED)
    check(attempts.size == 2)
    val reopened = if (sameProcess) journal else Checkpoints(file)
    val replacement =
        object : CheckpointApi by api {
            override val generation = "replacement"
        }
    reopened.recover(replacement, message, path)
    check(reopened.pending().isEmpty())
    check(
        attempts
            .take(3)
            .map { it.getString("checkpoint_id") }
            .distinct()
            .size == 1,
    )
    check(
        attempts.drop(2).map { it.getJSONObject("progress").getDouble("position_seconds") } ==
            listOf(10.0, 90.198, 45.0),
    )
    check(attempts.last().getJSONObject("progress").getBoolean("viewed"))
}

private fun blockedMediaRelease() {
    val lifecycle = LifecycleCoordinator()
    lifecycle.fence(2, library = true)
    val key = "/android-media/" + "a".repeat(64)

    fun allowed(message: JSONObject): Boolean {
        val action = message.optString("action")
        return lifecycle.allowsRequest(action, false, message.localRelease()) &&
            !lifecycle.waitsForLibrary(action, message.localRelease()) && message.localRelease()
    }
    check(allowed(JSONObject().put("action", "endWatch").put("owner", "watch")))
    check(!allowed(JSONObject().put("action", "endWatch")))
    val cancel = JSONObject().put("action", "cancelSubtitle").put("owner", "watch")
    check(!allowed(cancel))
    check(allowed(cancel.put("selection", "one")))
    val request = JSONObject().put("path", key).put("method", "DELETE")
    check(allowed(request))
    check(!allowed(request.put("method", "GET")))
    check(!allowed(request.put("method", "DELETE").put("path", key + "?extra")))
    check(!allowed(request.put("path", "/api/v1/torrents/t")))
}

private fun saveReceiptAfterReplacement() {
    for (case in listOf(
        "committed",
        "replaced",
        "full",
        "stale",
        "timeout",
        "unknown",
        "record failure",
        "retirement failure",
    )) {
        val file =
            object : CheckpointFile {
                var contents: ByteArray? = null

                override fun read() = contents

                override fun write(bytes: ByteArray) {
                    if (case == "record failure" || (case == "retirement failure" && contents != null)) return
                    contents = bytes
                }
            }
        val journal = Checkpoints(file)
        var puts = 0
        val api =
            object : CheckpointApi {
                override val generation = "old"

                override fun checkpointRequest(call: JSONObject): JSONObject {
                    val put = call.getString("method") == "PUT"
                    if (put && ++puts > 2) error("repeated submission")
                    if (put && case == "timeout") throw java.net.SocketTimeoutException()
                    if (put && case == "unknown") return JSONObject().put("status", 200)
                    val body =
                        when {
                            put && case == "stale" -> {
                                JSONObject().put("type", "test/stale-progress-save")
                            }

                            put -> {
                                JSONObject().put("revision", "r2").put("viewed", false)
                            }

                            call.getString("path").endsWith("/snapshot") -> {
                                JSONObject()
                                    .put("revision", "r1")
                                    .put("temporary", false)
                            }

                            else -> {
                                JSONObject("""{"info_hashes":[{"value":"hash"}]}""")
                            }
                        }
                    return JSONObject()
                        .put("status", if (put && case == "stale") 409 else 200)
                        .put("body", Base64.getEncoder().encodeToString(body.toString().toByteArray()))
                }
            }

        fun watch(id: String): JSONObject {
            val request =
                JSONObject()
                    .put("headers", JSONObject())
                    .put("generation", api.generation)
                    .put("path", "/api/v1/profiles/p/torrents/t/progress/$id")
            return request.put("writer", journal.snapshot(api, request).getString("writer"))
        }
        val first = watch("a").put("position", 10).put("duration", 100)
        if (case == "record failure") {
            check(runCatching { journal.record(first) }.isFailure)
            check(puts == 0 && journal.pending().isEmpty())
            continue
        }
        val receipt = journal.record(first)
        val queued = JSONObject(first.toString()).put("position", 95).put("final", true)
        val later = if (case == "stale") journal.record(queued) else null
        var sameEndpoint = case != "replaced"
        var deliver: Runnable? = null
        val replies = mutableListOf<SaveOutcome>()
        journal.submitRecorded(api, first, receipt, {
            if (case == "full") throw java.util.concurrent.RejectedExecutionException()
            it.run()
        }, { sameEndpoint }, { deliver = it }) { replies.add(it) }
        sameEndpoint = false
        val next = watch("b")
        check(!journal.owns(first) && journal.owns(next))
        if (later != null) {
            var outcome: SaveOutcome? = null
            journal.submitRecorded(api, queued, later, { it.run() }, { false }, { it.run() }) { outcome = it }
            check(outcome == SaveOutcome.STALE && puts == 1 && journal.owns(next))
        }
        requireNotNull(deliver).run()
        val expected =
            when (case) {
                "committed" -> SaveOutcome.CONFIRMED
                "stale" -> SaveOutcome.STALE
                "unknown", "retirement failure" -> SaveOutcome.UNKNOWN
                else -> SaveOutcome.JOURNALED
            }
        if (case == "retirement failure") check(puts == 1)
        check(replies.single() == expected) { case }
        check(journal.pending().isEmpty() == (case == "committed" || case == "stale"))
    }
}

private fun checkpointRecovery() {
    check(!reachedEnd(90.197, 100.22))
    check(reachedEnd(90.198, 100.22))
    check(!reachedEnd(10.0, 100.22))
}

private fun blockedProviderAndSignOut() {
    val session = ArchiveSession("Bearer mine")
    val lifecycle = LifecycleCoordinator()
    check(!session.cancel("Bearer other"))
    check(!session.cancel(""))
    check(lifecycle.permitsDuringArchive(true, true))
    check(!lifecycle.permitsDuringArchive(true, false))
    var opened = false
    val provider =
        object : ByteArrayInputStream(byteArrayOf(1)) {
            override fun read(
                buffer: ByteArray,
                offset: Int,
                length: Int,
            ): Int {
                check(session.cancel("Bearer mine"))
                return super.read(buffer, offset, length)
            }
        }
    val attempt =
        runCatching {
            session.upload(Long.MAX_VALUE, provider, { true }, {}) {
                opened = true
                OutputStream.nullOutputStream()
            }
        }
    check(attempt.isFailure && !opened && !session.submitted)

    val uploading = ArchiveSession("Bearer mine")
    val interrupted =
        runCatching {
            uploading.upload(1024L, ByteArrayInputStream(byteArrayOf(1)), { true }, {
                check(uploading.cancel("Bearer mine"))
            }) { OutputStream.nullOutputStream() }
        }
    check(interrupted.isFailure && uploading.submitted)
}

private fun restoreCommitBoundary() {
    fun transfer(
        bytes: Int,
        loseReply: Boolean = false,
    ): String {
        val session = ArchiveSession("")
        var left = bytes
        val provider =
            object : InputStream() {
                override fun read(): Int = error("Expected a bounded read")

                override fun read(
                    buffer: ByteArray,
                    offset: Int,
                    length: Int,
                ): Int {
                    if (left == 0) return -1
                    return minOf(left, length).also { left -= it }
                }
            }
        var written = 0
        var closed = false
        val result =
            runCatching {
                session.upload(ARCHIVE_CHUNK_BYTES.toLong(), provider, { true }, {}) {
                    object : OutputStream() {
                        override fun write(value: Int) = error("Expected a bounded write")

                        override fun write(
                            buffer: ByteArray,
                            offset: Int,
                            length: Int,
                        ) {
                            written += length
                        }

                        override fun close() {
                            closed = true
                            if (loseReply) throw java.io.IOException()
                        }
                    }
                }
            }
        check(written == minOf(bytes, ARCHIVE_CHUNK_BYTES))
        check(session.submitted == closed)
        return when (val error = result.exceptionOrNull()) {
            is Capacity -> {
                check(!closed)
                error.reason
            }

            is java.io.IOException -> {
                check(closed)
                "uncertain"
            }

            null -> {
                check(closed)
                "sent"
            }

            else -> {
                throw error
            }
        }
    }
    check(transfer(ARCHIVE_CHUNK_BYTES + 1) == "pickerZip:$ARCHIVE_CHUNK_BYTES:${ARCHIVE_CHUNK_BYTES + 1}")
    check(transfer(ARCHIVE_CHUNK_BYTES) == "sent")
    check(transfer(ARCHIVE_CHUNK_BYTES, true) == "uncertain")
}

private fun replacementUnderLoad() {
    val rates = EndpointStats<Int>()
    rates.replace("old", 500)
    check(rates.read("old") == 500)
    check(rates.read(null) == null && rates.read("replacement") == null)
    rates.replace("replacement", 12)
    check(rates.read("replacement") == 12)

    val lanes = RequestWorkers()
    val release = CountDownLatch(1)
    try {
        val workers = List(3) { lanes.requests.submit { check(release.await(5, TimeUnit.SECONDS)) } }
        val backlog = List(24) { lanes.requests.submit {} }
        check(
            runCatching { lanes.requests.execute {} }.exceptionOrNull() is RejectedExecutionException,
        )
        check(lanes.readiness.submit<Int> { 200 }.get(2, TimeUnit.SECONDS) == 200)
        release.countDown()
        for (task in workers + backlog) task.get(2, TimeUnit.SECONDS)
    } finally {
        release.countDown()
        lanes.shutdown()
        check(lanes.requests.awaitTermination(5, TimeUnit.SECONDS))
        check(lanes.readiness.awaitTermination(5, TimeUnit.SECONDS))
    }
}

private fun policyBurstDuringArchivePreparation() {
    val lanes = RequestWorkers()
    val release = CountDownLatch(1)
    val entered = CountDownLatch(1)
    val latest = CountDownLatch(1)
    val applied = mutableListOf<Int>()
    try {
        val preparation = lanes.archivePreparation.submit { check(release.await(5, TimeUnit.SECONDS)) }
        check(lanes.acceptsArchive)
        val next = lanes.archivePreparation.submit {}
        check(!lanes.acceptsArchive)
        val policy =
            lanes.policies.submit {
                entered.countDown()
                check(latest.await(5, TimeUnit.SECONDS))
            }
        check(entered.await(2, TimeUnit.SECONDS))
        for (i in 1..1000) lanes.policies.execute { applied.add(i) }
        check(lanes.policies.queue.size == 1)
        latest.countDown()
        policy.get(2, TimeUnit.SECONDS)
        lanes.policies.shutdown()
        check(lanes.policies.awaitTermination(2, TimeUnit.SECONDS))
        check(applied == listOf(1000) && !preparation.isDone)
        release.countDown()
        preparation.get(2, TimeUnit.SECONDS)
        next.get(2, TimeUnit.SECONDS)
        check(lanes.acceptsArchive)
    } finally {
        release.countDown()
        latest.countDown()
        lanes.shutdown()
        check(!lanes.acceptsArchive)
        check(lanes.archivePreparation.awaitTermination(5, TimeUnit.SECONDS))
        check(lanes.policies.awaitTermination(5, TimeUnit.SECONDS))
    }
}

private fun libraryAdmissionAfterHome() {
    val owner = LifecycleCoordinator()
    owner.attach()
    owner.promotingSession("downloads")
    owner.detach()
    owner.fence(1)
    owner.attach()
    owner.fence(2, library = true)
    owner.acknowledge(1)
    // A closes during restoration. No delayed grant may displace B afterwards.
    for (grant in listOf("video", "subtitle")) {
        check(owner.libraryAdmission("", false, grant) == LifecycleCoordinator.Admission.REJECT)
    }
    check(owner.libraryAdmission("endWatch", true, "") == LifecycleCoordinator.Admission.RUN)
    check(owner.libraryAdmission("", false, "") == LifecycleCoordinator.Admission.WAIT)
    check(owner.libraryAdmission("external", false, "") == LifecycleCoordinator.Admission.REJECT)
    // Hold the library acknowledgment while Add and both players arrive.
    for (action in listOf("", "bind", "snapshot", "reserve")) check(owner.waitsForLibrary(action, false))
    for (action in listOf("cancelExternal", "endWatch", "checkpoint")) check(!owner.waitsForLibrary(action, false))
    check(!owner.waitsForLibrary("", true))
    owner.fence(3, library = true)
    owner.acknowledge(2)
    check(owner.waitsForLibrary("reserve", false))
    owner.acknowledge(3)
    check(owner.libraryAdmission("", false, "video") == LifecycleCoordinator.Admission.RUN)
    check(!owner.waitsForLibrary("reserve", false))
    check(!owner.waitsForLibrary("", false))
}

private fun promoteDuringPlayback() {
    val notice = JSONObject().put("action", "promoted").put("torrent", "saved").put("hash", "test")
    val path = "/api/v1/profiles/p/torrents/t/progress/f"
    val file =
        object : CheckpointFile {
            var bytes =
                JSONObject()
                    .put(path, JSONObject("""{"temporary":true,"hash":"test","body":{"checkpoint_id":"pending"}}"""))
                    .toString()
                    .toByteArray()

            override fun read() = bytes

            var writable = false

            override fun write(bytes: ByteArray) {
                check(writable)
                this.bytes = bytes
            }
        }
    Checkpoints(file).promoted("saved", "unrelated")
    check(runCatching { Checkpoints(file).promoted("saved", "test") }.isFailure)
    check(Checkpoints(file).pending() == listOf(path))
    file.writable = true
    Checkpoints(file).promoted(notice.getString("torrent"), notice.getString("hash"))
    file.writable = false
    Checkpoints(file).promoted("saved", "test")
    val saved = path.replace("/t/", "/saved/")
    check(Checkpoints(file).pending() == listOf(saved))
    check(!JSONObject(String(file.bytes)).getJSONObject(saved).getBoolean("temporary"))
}

private class MemoryCheckpointFile : CheckpointFile {
    private var contents: ByteArray? = null

    override fun read() = contents

    override fun write(bytes: ByteArray) {
        contents = bytes
    }
}

private fun externalPlaybackAfterSlowPreload() {
    for (state in listOf("idle", "downloading", "in_grace")) {
        check(permitsExternalPlayback(state, "started"))
        check(!permitsExternalPlayback(state, "paused"))
    }
    for (state in listOf("paused", "failed", "retrieving_metadata")) {
        check(!permitsExternalPlayback(state, "started"))
    }
}

private fun recoveredPromotion(openWatch: Boolean) {
    val path = "/api/v1/profiles/p/torrents/t/progress/f"
    val other = path.replace("/p/", "/q/")
    val file = MemoryCheckpointFile()
    val entry = JSONObject("""{"temporary":true,"hash":"hash","body":{"checkpoint_id":"pending"}}""")
    file.write(
        JSONObject()
            .put(path, entry)
            .put(other, entry)
            .toString()
            .toByteArray(),
    )
    val api =
        object : CheckpointApi {
            override val generation = "restart"
            var removed = false
            var writes = 0

            override fun checkpointRequest(call: JSONObject): JSONObject {
                val target = call.getString("path")
                if (call.getString("method") == "PUT") {
                    writes++
                    return JSONObject().put("status", 503)
                }
                val missing = removed && target == "/api/v1/torrents/t"
                val body =
                    when {
                        missing -> JSONObject("""{"type":"/not-found"}""")
                        target.endsWith("/snapshot") -> JSONObject().put("temporary", removed).put("revision", "r1")
                        else -> JSONObject("""{"info_hashes":[{"value":"hash"}]}""")
                    }
                return JSONObject()
                    .put("status", if (missing) 404 else 200)
                    .put("body", Base64.getEncoder().encodeToString(body.toString().toByteArray()))
            }
        }
    val message = JSONObject().put("generation", api.generation).put("headers", JSONObject()).put("path", path)
    for (invalid in listOf(
        entry.getJSONObject("body"),
        JSONObject(entry.toString()).apply { remove("temporary") },
        JSONObject(entry.toString()).apply { remove("hash") },
        JSONObject(entry.toString()).apply { remove("body") },
    )) {
        val incomplete = MemoryCheckpointFile()
        incomplete.write(JSONObject().put(path, invalid).toString().toByteArray())
        val pending = Checkpoints(incomplete)
        pending.recover(api, message, path)
        check(!pending.snapshot(api, message).has("writer"))
        check(api.writes == 0 && pending.pending() == listOf(path))
    }
    val journal = Checkpoints(file)
    // A WebView that lost its queue cannot transfer a pending checkpoint
    // to a later registration with the same hash.
    val later =
        JSONObject(message.toString()).put("path", path.replace("/t/", "/new/")).put("uncertainPromotions", true)
    check(!journal.journalClear())
    check(!journal.snapshot(api, later).has("writer"))
    check(runCatching { journal.promoted("new", "hash", uncertain = true) }.isFailure)
    check(journal.pending().toSet() == setOf(path, other))
    api.removed = true
    check(!Checkpoints(file).snapshot(api, later).has("writer"))
    check(api.writes == 0)
    api.removed = false
    // A different persisted torrent with the same hash proves nothing.
    journal.snapshot(api, JSONObject(message.toString()).put("path", path.replace("/t/", "/new/")))
    check(JSONObject(String(checkNotNull(file.read()))).getJSONObject(path).getBoolean("temporary"))
    if (openWatch) {
        check(!journal.snapshot(api, message).has("writer"))
    } else {
        check(runCatching { journal.recover(api, message, path) }.isFailure)
    }
    check(api.writes == 2)
    api.removed = true
    val reopened = Checkpoints(file)
    for (key in listOf(path, other)) reopened.recover(api, message, key)
    check(reopened.journalClear())
    val added = message.put("path", path.replace("/t/", "/again/"))
    check(reopened.snapshot(api, added).has("writer"))
    check(api.writes == 2)
}

private fun snapshotUnderPressure() {
    val checkpoints = Checkpoints(MemoryCheckpointFile())
    val api =
        object : CheckpointApi {
            override val generation = "server"
            var interrupt: (() -> Unit)? = null

            override fun checkpointRequest(call: JSONObject): JSONObject {
                check(call.getString("method") == "GET")
                val body =
                    if (call.getString("path").endsWith("/snapshot")) {
                        JSONObject("""{"revision":"r1","temporary":false,"progress":{"position_seconds":12}}""")
                    } else {
                        interrupt?.invoke()
                        JSONObject("""{"info_hashes":[{"value":"hash"}]}""")
                    }
                return JSONObject()
                    .put("status", 200)
                    .put("body", Base64.getEncoder().encodeToString(body.toString().toByteArray()))
            }
        }

    fun message(profile: String) =
        JSONObject()
            .put("generation", api.generation)
            .put("headers", JSONObject())
            .put("path", "/api/v1/profiles/$profile/torrents/t/progress/f")
    val direct = java.util.concurrent.Executor { it.run() }
    readOnlySnapshot(checkpoints, api, ::message)
    api.interrupt = checkpoints::resetLibrary
    val stale = checkpoints.snapshot(api, message("prior"))
    check(stale.getInt("status") == 409 && !stale.has("writer"))
    api.interrupt = null
    // The journal is held while a later built-in request takes the
    // network lane. A's eventual completion must not displace B's writer.
    var held: Runnable? = null
    val replies = mutableListOf<JSONObject>()
    checkpoints.openWatch(
        api,
        message("a"),
        WatchExecutors({
            held = it
        }, direct, direct),
        {},
        { true },
    ) { replies.add(it) }
    checkpoints.attempts.detach(api.generation)
    val attempt = checkpoints.attempts.begin(api.generation)
    val replacement = message("b")
    replacement.put("writer", checkpoints.snapshot(api, replacement, attempt).getString("writer"))
    requireNotNull(held).run()
    check(!replies.single().has("writer") && checkpoints.owns(replacement))
    checkpoints.record(replacement.put("duration", 100).put("position", 42).put("final", true))
    val abandoned = checkpoints.attempts.begin(api.generation)
    checkpoints.attempts.detach(api.generation)
    check(runCatching { checkpoints.snapshot(api, message("c"), abandoned) }.isFailure)
    check(checkpoints.owns(replacement))

    for (condition in listOf("full", "queued", "running", "healthy")) {
        var timer: (() -> Unit)? = null
        var delayed: Runnable? = null
        val replies = mutableListOf<JSONObject>()
        val lane =
            java.util.concurrent.Executor {
                when (condition) {
                    "full" -> throw java.util.concurrent.RejectedExecutionException()
                    "queued" -> delayed = it
                    else -> it.run()
                }
            }
        api.interrupt =
            if (condition == "running") {
                {
                    timer?.invoke()
                    Unit
                }
            } else {
                null
            }
        checkpoints.openWatch(api, message("a"), WatchExecutors(direct, lane, direct), {
            timer = it
        }, { true }) { replies.add(it) }
        api.interrupt = null
        timer?.invoke()
        val reply = replies.single()
        check(reply.getInt("status") == 200 && reply.has("writer") == (condition == "healthy"))
        check(
            JSONObject(String(Base64.getDecoder().decode(reply.getString("body"))))
                .getJSONObject("progress")
                .getInt("position_seconds") == 12,
        )
        val other = message("other")
        other.put("writer", checkpoints.snapshot(api, other).getString("writer"))
        delayed?.run()
        check(replies.size == 1 && checkpoints.owns(other))
    }
}

private fun stopDuringInitialPromotion() {
    val lifecycle = LifecycleCoordinator()
    lifecycle.attach()
    lifecycle.promotingSession("first")
    lifecycle.interrupt()
    lifecycle.endSession()
    lifecycle.disable(lifecycle.setting, false)
    val retry = checkNotNull(lifecycle.setting)
    check(retry != "first" && lifecycle.active == null && lifecycle.preference == null)
    lifecycle.detach()
    lifecycle.attach()
    check(lifecycle.begin("", resume = true) == null)
    check(!lifecycle.disable("first"))
    lifecycle.disable(lifecycle.setting, true)
    check(lifecycle.setting == null)
}

private fun signOutBeforeDetach() {
    val lifecycle = LifecycleCoordinator()
    lifecycle.attach()
    lifecycle.promotingSession("downloads")
    lifecycle.signedOut("Bearer mine")
    lifecycle.detach()
    check(lifecycle.active == "downloads")
}

private fun restoreRefusals() {
    for (status in listOf(408, 413, 507, 204, 500, null)) {
        val session = ArchiveSession("")
        session.upload(1024L, ByteArrayInputStream(byteArrayOf(1)), { true }, {}) {
            OutputStream.nullOutputStream()
        }
        if (status != null) session.response(status)
        check(session.submitted == (status in listOf(204, 500, null)))
        val result = archiveResult(status ?: 408, session.submitted, null)
        check(result.optBoolean("uncertain") == (status == 500 || status == null))
    }
}

private fun promptAfterHome() {
    val metered = MeteredPrompt<String>()
    var closed = 0
    val old = metered.begin("cell") { closed++ }
    check(metered.stillNeeded("cell"))
    check(!metered.stillNeeded(null) && closed == 1)
    val replaced = metered.begin("cell") { closed++ }
    check(!metered.stillNeeded("other") && closed == 2)
    val fresh = metered.begin("other") { closed++ }
    check(!old("cell") && !replaced("cell") && fresh("other"))
    val changed = metered.begin("cell") { closed++ }
    check(!changed(null))
    val prompt = ActivityPrompt()
    var dismissed = 0
    val beforeHome = prompt.begin { dismissed++ }
    check(prompt.active)
    prompt.clear()
    check(!prompt.active && dismissed == 1)
    val afterReturn = prompt.begin { dismissed++ }
    check(!beforeHome() && prompt.active)
    check(afterReturn() && !afterReturn() && !prompt.active)
}

private fun foregroundPermissionAfterConfirmation() {
    val prompt = ActivityPrompt()
    var canceled = 0
    val confirm = prompt.begin { canceled++ }
    check(confirm())
    val lifecycle = LifecycleCoordinator()
    lifecycle.attach()
    val permission = ForegroundStart(lifecycle, prompt) { canceled++ }
    // Home while the notification permission sheet is visible.
    prompt.clear()
    check(canceled == 1 && !prompt.active)
    val queued = ForegroundStart(lifecycle, prompt) { canceled++ }
    check(!permission.finish() && prompt.active)
    val first = checkNotNull(queued.begin("token"))
    check(lifecycle.recoveryBlocked(false))
    // The deadline fires after permission, before queued work completes.
    prompt.clear()
    check(canceled == 2 && !lifecycle.recoveryBlocked(false))
    val retry = ForegroundStart(lifecycle, prompt) { canceled++ }
    val replacement = checkNotNull(retry.begin("token"))
    check(!lifecycle.finish(first) && !queued.finish())
    check(lifecycle.finish(replacement) && retry.finish())
    prompt.clear()
    check(canceled == 2)
}

private fun foregroundPromptExpiry() {
    val prompt = ActivityPrompt()
    var dismissed = 0
    var now = 0L
    val expired = prompt.begin({ now < 35000L }) { dismissed++ }
    now = 35000L
    // The elapsed deadline can pass before Android runs the handler callback.
    check(!expired() && dismissed == 1 && !prompt.active)
    prompt.clear()
    check(dismissed == 1)
    val pending = prompt.begin({ true }) { dismissed++ }
    prompt.clear()
    check(!pending() && dismissed == 2)
    val next = prompt.begin({ true }) { dismissed++ }
    check(!expired() && next() && dismissed == 2)
}

private fun detachedPasswordRecovery() {
    for (success in listOf(true, false)) {
        val lifecycle = LifecycleCoordinator()
        val events = mutableListOf<String>()
        val release = {
            events.add("release")
            Unit
        }
        lifecycle.attach()
        lifecycle.beginRecovery { events.add("result=$it") }
        lifecycle.detach()
        lifecycle.backendStopped(false, { events.add("remove") }, { error("unexpected restart") }, release)
        lifecycle.releaseIfIdle(release)
        lifecycle.attach()
        check(lifecycle.recoveryBlocked(false))
        lifecycle.detach()
        lifecycle.releaseIfIdle(release)
        check(events == listOf("remove"))
        lifecycle.finishRecovery(success)
        lifecycle.releaseIfIdle(release)
        check(events == listOf("remove", "result=$success", "release"))
        check(!lifecycle.recoveryBlocked(false))
    }
}

private fun archiveConflictsAndTimeouts() {
    for (status in listOf(502, 499, 408, 413, 507)) {
        check(archiveResult(status, true, null).getBoolean("uncertain"))
        check(!archiveResult(status, false, null).has("uncertain"))
    }
    for (status in listOf(204, 400, 409, 422)) {
        check(!archiveResult(status, true, null).has("uncertain"))
    }
    check(archiveConflict(true).getString("conflict") == "foreground")
    check(!archiveConflict(false).has("conflict"))
    val picker = ArchiveSession("")
    picker.cancel()
    check(picker.timeoutStatus == 499)
    val complete = ArchiveSession("")
    complete.selectedExport()
    check(complete.finishExport(200) { error("must keep a completed export") } == 200)
    check(complete.timeoutStatus == 499)
    for (deleted in listOf(true, false)) {
        val session = ArchiveSession("")
        session.selectedExport()
        session.cancel()
        // The timeout can run during a provider write or during cleanup.
        check(session.timeoutStatus == 424)
        val result =
            session.finishExport(200) {
                check(session.timeoutStatus == 424)
                deleted
            }
        check(result == if (deleted) 499 else 424)
        check(session.timeoutStatus == result)
    }
}

private fun archiveAdmission() {
    // Advance elapsed time without running a Handler callback. A blocked
    // provider and a confirmed commit need different results on reattach.
    for (committed in listOf(false, true)) {
        var elapsed = 0L
        val session = ArchiveSession("", ArchiveDeadline { elapsed })
        session.upload(1024L, ByteArrayInputStream(byteArrayOf(1)), { true }, {}) { OutputStream.nullOutputStream() }
        check(session.expiredStatus == null)
        if (committed) session.response(204)
        session.cancel()
        elapsed += 15 * 60_000L
        val status = checkNotNull(session.expiredStatus)
        check(status == if (committed) 204 else 499)
        check(archiveResult(status, session.submitted, null).optBoolean("uncertain") == !committed)
    }
    var now = 0L
    val deadline = ArchiveDeadline { now }
    now += 2 * 60_000
    check(deadline.remaining == 12 * 60_000L)
    val delayed = ArchiveSession("", deadline)
    now += 13 * 60_000
    check(deadline.expired && delayed.cancelled)
    var opened = false
    for (scenario in listOf("expired", "policy", "cancel", "late", "network")) {
        val budget = ArchiveDeadline { now }
        val session = if (scenario == "expired") delayed else ArchiveSession("", budget)
        var online = true
        var prepared = false
        val result =
            runCatching {
                session.upload(1024L, ByteArrayInputStream(byteArrayOf(1)), { online }, {}, prepare = {
                    prepared = true
                    when (scenario) {
                        "policy" -> error("superseded revision")
                        "cancel" -> session.cancel()
                        "late" -> now += budget.remaining
                        "network" -> online = false
                    }
                }) {
                    opened = true
                    OutputStream.nullOutputStream()
                }
            }
        check(result.isFailure && !opened && !session.submitted) { scenario }
        check(prepared == (scenario != "expired"))
    }
}

private fun checkedJournalPublication() {
    val directory =
        java.nio.file.Files
            .createTempDirectory("checkpoints")
            .toFile()
    try {
        val destination = directory.resolve("checkpoints-v1.json")
        var syncs = 0
        val journal =
            AndroidCheckpointFile(directory) { parent ->
                check(parent == directory)
                syncs++
                check(destination.readBytes().single().toInt() == syncs)
                if (syncs == 3) throw java.io.IOException("directory sync failed")
            }
        journal.write(byteArrayOf(1))
        journal.write(byteArrayOf(2))
        check(journal.read().contentEquals(byteArrayOf(2)))
        check(syncs == 2)
        check(runCatching { journal.write(byteArrayOf(3)) }.exceptionOrNull() is java.io.IOException)
        check(destination.delete() && destination.mkdir())
        check(runCatching { journal.write(byteArrayOf(3)) }.isFailure)
        check(destination.isDirectory)
    } finally {
        check(directory.deleteRecursively())
    }
}

private fun hiddenInterruptionSurvivesCleanupAndRecreation() {
    val prefs = mutableMapOf<String, String?>()

    fun alerts() = ServiceAlerts({ prefs[it] }, { key, value -> prefs[key] = value })
    for (reason in listOf("timeout", "network", "transfer_failed", "foreground_stop_failed")) {
        alerts().remember(reason, true)
        alerts().remember("late cleanup", false)
        check(alerts().take() == reason)
        check(alerts().take() == null)
    }
    val lifecycle = LifecycleCoordinator()
    lifecycle.attach()
    lifecycle.promotingSession("downloads")
    lifecycle.promoted()
    lifecycle.detach()
    check(lifecycle.backendFailed())
    check(lifecycle.resumeBlocked)
    lifecycle.endSession()
    check(!lifecycle.backendFailed())
}

private fun recreatedTorrentPicker() {
    val pending = ImportDelivery(7, 7)
    val restored = ImportDelivery(pending.generation, pending.ticket)
    check(restored.consume())
    check(!restored.consume())
    pending.generation++
    val superseded = ImportDelivery(pending.generation, pending.ticket)
    check(!superseded.consume())
    check(superseded.ticket == null)
    check(!ImportDelivery().consume())
}

private fun pendingImportAcrossRecreation() {
    val directory = Files.createTempDirectory("pending-import").toFile()
    val timers = mutableMapOf<Any, Runnable>()

    fun inbox() = PendingImport(ImportDelivery(), { timers.remove(it) }) { key, expire -> timers[key] = expire }
    try {
        val original = inbox()
        val file = TorrentImport.stage(directory, ByteArrayInputStream(byteArrayOf(42))) { false }
        original.offer(JSONObject().put("handle", file.id), file)
        original.detach(true)
        check(PendingImport.restore("wrong") == null)
        val restored = checkNotNull(PendingImport.restore(original.key))
        check(PendingImport.restore(original.key) == null)
        check(restored.delivery.takeInbox(false) == null)
        check(restored.delivery.takeInbox(true)?.getString("handle") == file.id)
        check(restored.files.current?.available(file.id) == true)
        restored.detach(true)
        check(timers.isEmpty() && !file.available(file.id))
        val interrupted = inbox()
        interrupted.offer(JSONObject().put("kind", "magnet"))
        interrupted.beginRead()
        interrupted.detach(true)
        check(PendingImport.restore(interrupted.key) == null)
        check(timers.isEmpty())
        val magnet = inbox()
        magnet.offer(JSONObject().put("kind", "magnet"))
        magnet.detach(true)
        check(
            PendingImport
                .restore(magnet.key)
                ?.delivery
                ?.inbox
                ?.getString("kind") == "magnet",
        )
        magnet.detach(true)
        timers.values.single().run()
        check(PendingImport.restore(magnet.key) == null && timers.isEmpty())
    } finally {
        directory.deleteRecursively()
    }
}

private fun recreatedArchivePicker() {
    val immediate = Executor { it.run() }
    var deletes = 0
    var warnings = 0
    val deadlines = mutableListOf<Runnable>()
    val schedule: (Runnable, Long) -> Unit = { task, delay ->
        check(delay > 0)
        deadlines.add(task)
    }
    for (export in listOf(false, true)) {
        val original = ArchivePicker<String>()
        original.launch("task", export) {}
        val restored = ArchivePicker<String>(original.export)
        check(original.detach() == "task")
        check(restored.detach() == null)
        check(runCatching { restored.launch("other", !export) {} }.isFailure)
        if (restored.consume()) {
            discardExport(immediate, schedule, {
                deletes++
                false
            }) { warnings++ }
        }
        check(!restored.consume())
        check(deletes == if (export) 1 else 0)
        check(warnings == deletes)
    }
    val results = mutableListOf<Int>()
    rejectedTransfer(true, immediate, schedule, { error("never delete an input") }) { results.add(it) }
    rejectedTransfer(false, immediate, schedule, { true }) { results.add(it) }
    rejectedTransfer(false, immediate, schedule, { false }) { results.add(it) }
    deadlines.forEach { it.run() }
    check(results == listOf(502, 502, 424))
    var cleaned = 0
    discardExport(immediate, schedule, { true }, { cleaned++ }) { warnings++ }
    deadlines.last().run()
    check(cleaned == 1)
    check(warnings == 1)
    discardExport(immediate, schedule, { error("provider unavailable") }) { warnings++ }
    discardExport({ error("executor closed") }, schedule, { false }) { warnings++ }
    deadlines.forEach { it.run() }
    check(warnings == 3)
    // No provider response by the deadline. A later failure must not
    // produce a second warning for the same document.
    lateinit var stalled: Runnable
    discardExport({ stalled = it }, schedule, { false }) { warnings++ }
    check(warnings == 3)
    deadlines.last().run()
    check(warnings == 4)
    stalled.run()
    check(warnings == 4)
}

private fun clearsRatesAfterLastStream() {
    val idle = JSONObject().put("streaming_torrents", 0)
    val streaming = JSONObject().put("streaming_torrents", 1).put("down", 42)
    val cached = JSONObject().put("streaming_torrents", 1)
    val display = TransferDisplay()
    val shown = mutableListOf<JSONObject?>()
    for (stats in listOf(idle, cached, streaming, cached, idle, idle)) {
        display.update(stats, allowed = true) { shown.add(it) }
    }
    check(shown == listOf(idle, cached, streaming, cached, idle))
}

private fun restoresRatesAfterNetworkBlock() {
    val display = TransferDisplay()
    val shown = mutableListOf<JSONObject?>()
    val downloading = JSONObject().put("streaming_torrents", 0).put("down", 42)
    val idle = JSONObject().put("streaming_torrents", 0).put("down", 0)
    display.update(downloading, allowed = true) { shown.add(it) }
    display.update(downloading, allowed = false) { shown.add(it) }
    display.update(idle, allowed = false) { shown.add(it) }
    display.update(idle, allowed = true) { shown.add(it) }
    display.update(idle, allowed = true) { shown.add(it) }
    check(shown == listOf(downloading, null, idle))
}

private fun failedLaunchRevokesOnlyItsOwnGrant() {
    val revoked = mutableListOf<String>()
    var attempts = 0
    check(
        !dispatchExternal("stale", { false }, revoked::add) {
            attempts++
            true
        },
    )
    check(!dispatchExternal("lost", { true }, revoked::add) { false })
    check(
        !dispatchExternal("missing", { true }, revoked::add) {
            attempts++
            error("No handler")
        },
    )
    check(
        dispatchExternal("sent", { true }, revoked::add) {
            attempts++
            true
        },
    )
    check(attempts == 2)
    check(revoked == listOf("stale", "lost", "missing"))
}

private fun importSurvivesLockedWebViewPolls() {
    val delivery = ImportDelivery()
    val item = JSONObject().put("kind", "androidFile").put("handle", "staged")
    delivery.inbox = item
    repeat(2) { check(delivery.takeInbox(false) == null) }
    check(delivery.takeInbox(true) === item)
    check(delivery.takeInbox(true) == null)
}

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
    options: LanConfig?,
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
    check(fixture.create().open(null, ""))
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
    check(fixture.create().open(null, ""))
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
    check(!service.disable(false) && !service.open(null, ""))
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
    check(fixture.create().open(null, "") && !fixture.running)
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
    check(!retry.open(null, ""))
    fixture.rejectSave = false
    check(retry.disable(true))
    check(fixture.disk == EngineChoice())
}

private fun remoteRestoreAfterLanStop() {
    val fixture = ListenerFixture()
    val service = fixture.create()
    val refresh = LibraryRefresh()
    var reloads = 0
    val reload = {
        reloads++
        true
    }
    refresh.reload = reload
    check(service.open(fixture.config, ""))
    check(service.disable(false))
    refresh.committed(remote = true)
    check(reloads == 1)
    refresh.reload = null
    refresh.committed(remote = true)
    check(reloads == 1)
    refresh.reload = reload
    check(reloads == 2)
    refresh.committed(remote = false)
    refresh.reload = reload
    check(reloads == 2)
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
    check(service.open(null, "token"))
    check(!fixture.running)
    val restarted = fixture.create()
    check(restarted.open(null, "token"))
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

fun main() {
    failedPermissionWatchClearsPreviousBinding()
    lanConsentChanges()
    signedOutStopRetry()
    lanAdmission()
    lanPersistence()
    lanRecordFailures()
    lanFailedActivationCannotResume()
    lanDelayedReceipt()
    stopSupersedesPendingRename()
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
    importSurvivesLockedWebViewPolls()
    pickerReturnRestartsBoundService()
    blockedMeteredStartup()
    failedLaunchRevokesOnlyItsOwnGrant()
    clearsRatesAfterLastStream()
    restoresRatesAfterNetworkBlock()
    recoveredPromotion(true)
    recoveredPromotion(false)
    externalPlaybackAfterSlowPreload()
    pendingImportAcrossRecreation()
    recreatedArchivePicker()
    recreatedTorrentPicker()
    hiddenInterruptionSurvivesCleanupAndRecreation()
    checkedJournalPublication()
    policyBurstDuringArchivePreparation()
    detachedPasswordRecovery()
    archiveConflictsAndTimeouts()
    archiveAdmission()
    promptAfterHome()
    foregroundPromptExpiry()
    foregroundPermissionAfterConfirmation()
    snapshotUnderPressure()
    stopDuringInitialPromotion()
    signOutBeforeDetach()
    restoreRefusals()
    libraryAdmissionAfterHome()
    promoteDuringPlayback()
    replayJournalAfterTimeout(true, deferDuringPut = true)
    replayJournalAfterTimeout(false)
    replayJournalAfterTimeout(true)
    blockedMediaRelease()
    checkpointRecovery()
    saveReceiptAfterReplacement()
    blockedProviderAndSignOut()
    restoreCommitBoundary()
    replacementUnderLoad()
    overlappingServicesShareJournal()
    promotionAndAttachment()
    staleStopDuringNetworkReplacement()
    transferPolicy()
    finalSampleDuringDetach()
    failedProviderCloseReleasesImport()
    nativeImports()
}

private fun readOnlySnapshot(
    checkpoints: Checkpoints,
    api: CheckpointApi,
    message: (String) -> JSONObject,
) {
    val prior = message("prior")
    prior.put("writer", checkpoints.snapshot(api, prior).getString("writer"))
    val later = message("later").put("pendingPromotions", JSONObject().put("hash", true))
    check(!checkpoints.snapshot(api, later).has("writer"))
    prior.put("position", 21).put("duration", 100)
    check(runCatching { checkpoints.record(prior) }.isFailure)
    checkpoints.record(prior.put("final", true))
    checkpoints.promoted("previous", "hash")
    later.remove("pendingPromotions")
    check(checkpoints.snapshot(api, later).has("writer"))
    check(!checkpoints.owns(prior))
}
