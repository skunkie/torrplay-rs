// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import org.json.JSONObject
import java.util.Base64
import java.util.UUID
import java.util.concurrent.Executor
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.atomic.AtomicBoolean

private val SERVER_ERRORS = 500..599
private const val MAX_ENTRIES = 64
private const val MAX_JOURNAL_BYTES = 128 * 1024
private const val MIN_DURATION_SECONDS = 0.0005
private const val MAX_DURATION_SECONDS = 1000000.0

internal interface CheckpointFile {
    fun read(): ByteArray?

    fun write(bytes: ByteArray)
}

internal interface CheckpointApi {
    val generation: String

    fun checkpointRequest(call: JSONObject): JSONObject
}

// Queued saves keep the rejection of their own writer across watch changes.
internal class WriterReceipt {
    @Volatile var rejected = false
}

internal class WatchExecutors(
    val journal: Executor,
    val saves: Executor,
    val reads: Executor,
)

// One journal for this installation. The disk worker can record a final
// sample while the network worker is waiting for an earlier reply. Never
// hold the journal lock over HTTP, or persist the caller's credentials.
internal class Checkpoints(
    private val file: CheckpointFile,
) {
    private val route = Regex("/api/v1/profiles/([\\w-]{1,64})/torrents/([\\w-]{1,64})/progress/([\\w-]{1,64})")
    private var active: Watch? = null
    val attempts = WatchAttempts()

    private class Watch(
        val generation: String,
        val path: String,
        val hash: String,
        var temporary: Boolean,
        var revision: String,
        var viewed: Boolean,
    ) {
        val id = UUID.randomUUID().toString()
        val receipt = WriterReceipt()
        var suspended = false
        var ended = false
    }

    private fun load() = file.read()?.let { JSONObject(String(it, Charsets.UTF_8)) } ?: JSONObject()

    private fun persist(entries: JSONObject) {
        val bytes = entries.toString().toByteArray()
        require(entries.length() <= MAX_ENTRIES && bytes.size < MAX_JOURNAL_BYTES)
        file.write(bytes)
        // A stale read after retiring an entry must not replay it forever.
        check(bytes.contentEquals(file.read()))
    }

    private fun decode(reply: JSONObject) = JSONObject(String(Base64.getDecoder().decode(reply.getString("body"))))

    private fun request(
        server: CheckpointApi,
        message: JSONObject,
        path: String,
        body: JSONObject? = null,
    ): JSONObject {
        val headers = JSONObject().put("authorization", message.getJSONObject("headers").opt("authorization"))
        val call =
            JSONObject()
                .put("method", if (body == null) "GET" else "PUT")
                .put("headers", headers)
                .put("path", path)
        if (body != null) {
            headers.put("content-type", "application/json")
            call.put("body", Base64.getEncoder().encodeToString(body.toString().toByteArray()))
        }
        return server.checkpointRequest(call)
    }

    private fun checkpoint(
        base: String,
        sample: JSONObject,
        viewed: Boolean,
    ) = JSONObject()
        .put("checkpoint_id", UUID.randomUUID().toString().replace("-", ""))
        .put("expected_revision", base)
        .put("progress", sample.put("viewed", viewed))

    // A path alone cannot establish which registration owned an interrupted save.
    private fun JSONObject.belongsTo(hash: String): Boolean =
        opt("hash") == hash && opt("temporary") is Boolean &&
            optJSONObject("body")?.opt("checkpoint_id") is String

    @Synchronized private fun rebind(
        path: String,
        hash: String,
        temporary: Boolean,
    ): Boolean {
        var entries = load()
        val parts = requireNotNull(route.matchEntire(path)).groupValues
        // A crash may lose the promotion notification. Only the same
        // registration changing retention proves promotion. Commit that
        // evidence across profiles before a retry can fail or lose its reply.
        if (!temporary && observedPromotion(entries, parts[2], hash)) {
            promoted(parts[2], hash)
            entries = load()
        }
        val old =
            entries.keys().asSequence().firstOrNull { key ->
                val previous = route.matchEntire(key)?.groupValues ?: return@firstOrNull false
                val record = entries.getJSONObject(key)
                previous[1] == parts[1] && previous[3] == parts[3] &&
                    temporary && record.belongsTo(hash) && record.getBoolean("temporary")
            }
        if (old != null && old != path) {
            require(!entries.has(path))
            entries.put(path, entries.remove(old))
            persist(entries)
        }
        if (!entries.has(path)) return false
        val entry = entries.getJSONObject(path)
        require(entry.belongsTo(hash) && entry.getBoolean("temporary") == temporary)
        return true
    }

    private fun observedPromotion(
        entries: JSONObject,
        id: String,
        hash: String,
    ): Boolean =
        entries.keys().asSequence().any { key ->
            val record = entries.getJSONObject(key)
            record.belongsTo(hash) && record.getBoolean("temporary") &&
                route.matchEntire(key)?.groupValues?.get(2) == id
        }

    @Synchronized fun promoted(
        id: String,
        hash: String,
        uncertain: Boolean = false,
    ) {
        check(!uncertain || !conflictingPromotion(id, hash))
        require(id.matches(Regex("[A-Za-z0-9_-]{1,64}")))
        val entries = load()
        var changed = false
        for (key in entries.keys().asSequence().toList()) {
            val record = entries.getJSONObject(key)
            if (!record.belongsTo(hash) || !record.getBoolean("temporary")) continue
            val path = key.substringBefore("/torrents/") + "/torrents/$id/progress/" + key.substringAfterLast('/')
            require(path == key || !entries.has(path))
            entries.remove(key)
            entries.put(path, record.put("temporary", false))
            changed = true
        }
        if (changed) persist(entries)
        active?.takeIf { it.temporary && it.hash == hash }?.let { writer ->
            // An old registration's revision cannot authorize a new save
            // on the promoted registration. Preserve already journaled work.
            if (route.matchEntire(writer.path)?.groupValues?.get(2) == id) {
                writer.temporary = false
            } else {
                rejectWriter(writer.path)
            }
        }
    }

    @Synchronized fun resetLibrary() {
        // The endpoint survives a remote restore. Reject snapshots already
        // in flight under the same lock used for writer publication.
        attempts.reset()
        active?.receipt?.rejected = true
        active = null
        persist(JSONObject())
    }

    // Only the journal can establish that a missing WebView recovery
    // marker is safe to recreate. A final sample may still follow a watch.
    @Synchronized fun journalClear() = active?.temporary != true && load().length() == 0

    @Synchronized private fun conflictingPromotion(
        torrent: String,
        hash: String,
    ): Boolean {
        val entries = load()

        fun different(path: String) = route.matchEntire(path)?.groupValues?.get(2) != torrent
        if (active?.let { it.temporary && it.hash == hash && different(it.path) } == true) return true
        return entries.keys().asSequence().any { path ->
            val entry = entries.getJSONObject(path)
            different(path) && entry.belongsTo(hash) && entry.getBoolean("temporary")
        }
    }

    @Synchronized fun pending(): List<String> = load().keys().asSequence().toList()

    private fun missing(reply: JSONObject) =
        reply.getInt("status") == 404 &&
            decode(reply).optString("type").endsWith("/not-found")

    private fun rejectWriter(path: String) {
        val writer = active?.takeIf { it.path == path } ?: return
        writer.receipt.rejected = true
        active = null
    }

    private fun retireIfRemoved(
        server: CheckpointApi,
        message: JSONObject,
        path: String,
    ) {
        val parts = requireNotNull(route.matchEntire(path)).groupValues
        val before = synchronized(this) { load().optJSONObject(path) } ?: return
        val removed =
            missing(request(server, message, "/api/v1/profiles/" + parts[1])) ||
                (
                    before.has("temporary") && !before.getBoolean("temporary") &&
                        missing(request(server, message, "/api/v1/torrents/" + parts[2]))
                )
        if (!removed) return
        synchronized(this) {
            val entries = load()
            val current = entries.optJSONObject(path) ?: return
            if (current.toString() != before.toString()) return
            entries.remove(path)
            persist(entries)
            rejectWriter(path)
        }
    }

    // Startup recovery shares the save executor, never installs a writer
    // and never treats a missing file or missing metadata as deletion.
    fun recover(
        server: CheckpointApi,
        message: JSONObject,
        path: String,
        handoff: Boolean = false,
    ) {
        if (!handoff &&
            synchronized(this) {
                active?.let { it.generation == server.generation && it.path == path && it.suspended } == true
            }
        ) {
            return
        }
        val entry = synchronized(this) { load().optJSONObject(path) } ?: return
        val parts = requireNotNull(route.matchEntire(path)).groupValues
        val call = JSONObject().put("path", path).put("headers", message.getJSONObject("headers"))
        val torrent = request(server, call, "/api/v1/torrents/" + parts[2])
        if (torrent.getInt("status") != 200) {
            if (missing(torrent)) retireIfRemoved(server, call, path)
            return
        }
        val hash = decode(torrent).getJSONArray("info_hashes").getJSONObject(0).getString("value")
        if (!entry.belongsTo(hash)) return
        val snapshot = request(server, call, "$path/snapshot")
        if (snapshot.getInt("status") != 200) {
            if (missing(snapshot)) retireIfRemoved(server, call, path)
            return
        }
        val temporary = decode(snapshot).getBoolean("temporary")
        if (temporary && !entry.getBoolean("temporary")) return
        if (rebind(path, hash, temporary)) check(flush(server, call) == SaveOutcome.CONFIRMED)
    }

    // One reply owns the decision to install a writer. A timed-out or
    // rejected save lane cannot prevent a read of committed progress.
    fun openWatch(
        server: CheckpointApi,
        message: JSONObject,
        workers: WatchExecutors,
        schedule: (() -> Unit) -> Unit,
        current: () -> Boolean,
        attempt: WatchAttempts.Attempt = attempts.begin(server.generation),
        reply: (JSONObject) -> Unit,
    ) {
        val claimed = AtomicBoolean()
        val failed = JSONObject().put("status", 503)

        fun fallback() {
            if (!claimed.compareAndSet(false, true)) return
            attempts.cancel(attempt)
            try {
                workers.reads.execute {
                    val response =
                        runCatching {
                            check(current())
                            val path = message.getString("path")
                            require(route.matches(path))
                            request(server, message, "$path/snapshot")
                        }.getOrDefault(failed)
                    reply(readOnlyResponse(attempt, response, current))
                }
            } catch (_: RejectedExecutionException) {
                reply(readOnlyResponse(attempt, failed, current))
            }
        }
        schedule(::fallback)
        try {
            workers.journal.execute {
                if (claimed.get()) return@execute
                try {
                    workers.saves.execute save@{
                        if (claimed.get()) return@save
                        var publishing = false
                        val result =
                            runCatching {
                                check(current())
                                snapshot(server, message, attempt) {
                                    publishing = current() && claimed.compareAndSet(false, true)
                                    publishing
                                }
                            }.getOrDefault(failed)
                        if (publishing || claimed.compareAndSet(false, true)) reply(result)
                    }
                } catch (_: RejectedExecutionException) {
                    fallback()
                }
            }
        } catch (_: RejectedExecutionException) {
            fallback()
        }
    }

    private fun readOnlyResponse(
        attempt: WatchAttempts.Attempt,
        response: JSONObject,
        current: () -> Boolean,
    ): JSONObject {
        val body = attempt.confirmedBody ?: return response
        return if (response.optInt("status") in SERVER_ERRORS && current()) {
            JSONObject().put("status", 200).put("body", body)
        } else {
            response
        }
    }

    private fun confirmedSnapshot(
        reply: JSONObject,
        receipt: JSONObject,
    ): String {
        val snapshot =
            decode(reply)
                .put("revision", receipt.getString("revision"))
                .put("progress", receipt)
        return Base64.getEncoder().encodeToString(snapshot.toString().toByteArray())
    }

    fun snapshot(
        server: CheckpointApi,
        message: JSONObject,
        attempt: WatchAttempts.Attempt = attempts.begin(server.generation),
        publish: () -> Boolean = { true },
    ): JSONObject {
        check(attempt.generation == server.generation && attempts.current(attempt))
        val path = message.getString("path")
        val parts = requireNotNull(route.matchEntire(path)).groupValues
        val torrent = request(server, message, "/api/v1/torrents/" + parts[2])
        if (torrent.getInt("status") != 200) return torrent
        val hash = decode(torrent).getJSONArray("info_hashes").getJSONObject(0).getString("value")
        var reply = request(server, message, "$path/snapshot")
        if (reply.getInt("status") != 200) return reply
        val temporary = decode(reply).getBoolean("temporary")
        val enabled =
            runCatching {
                // A later registration may share a hash with an unresolved
                // promotion. Keep it read-only until the older journal is bound.
                if (message.optJSONObject("pendingPromotions")?.has(hash) == true) return@runCatching false
                if (message.optBoolean("uncertainPromotions") && conflictingPromotion(parts[2], hash)) {
                    return@runCatching false
                }
                if (rebind(path, hash, temporary)) {
                    // A predecessor may commit before the final PUT fails.
                    // Keep its receipt for read-only playback even when offline.
                    val outcome =
                        flush(server, message) {
                            attempt.confirmedBody = confirmedSnapshot(reply, it)
                        }
                    if (outcome != SaveOutcome.CONFIRMED) return@runCatching false
                    val refreshed = request(server, message, "$path/snapshot")
                    if (refreshed.getInt("status") in SERVER_ERRORS) return@runCatching false
                    reply = refreshed
                }
                true
            }.getOrDefault(false)
        if (!enabled) attempt.confirmedBody?.let { reply.put("body", it) }
        val watch =
            if (enabled && reply.getInt("status") == 200) {
                val snapshot = decode(reply)
                Watch(
                    server.generation,
                    path,
                    hash,
                    snapshot.getBoolean("temporary"),
                    snapshot.getString("revision"),
                    snapshot.optJSONObject("progress")?.optBoolean("viewed") ?: false,
                )
            } else {
                null
            }
        val accepted =
            synchronized(this) {
                attempts.publish(attempt) {
                    if (publish()) {
                        if (watch != null) {
                            active = watch
                            reply.put("writer", watch.id)
                        } else {
                            // No successor owns the journal yet. A late final
                            // sample may still follow the last periodic save.
                            active?.suspended = true
                        }
                    }
                }
            }
        if (!accepted) return JSONObject().put("status", 409)
        return reply
    }

    @Synchronized fun owns(message: JSONObject): Boolean {
        val watch = active ?: return false
        return watch.generation == message.optString("generation") &&
            watch.id == message.optString("writer") && watch.path == message.optString("path")
    }

    @Synchronized fun suspendWriter(message: JSONObject) {
        if (owns(message)) active?.suspended = true
    }

    // record() finished on the journal lane. Never reinterpret its
    // receipt using the writer or endpoint at UI delivery time.
    fun submitRecorded(
        server: CheckpointApi,
        message: JSONObject,
        receipt: WriterReceipt,
        saves: Executor,
        current: () -> Boolean,
        delivery: Executor,
        reply: (SaveOutcome) -> Unit,
    ) {
        fun deliver(outcome: SaveOutcome) {
            delivery.execute { reply(outcome) }
        }
        try {
            saves.execute {
                if (receipt.rejected) {
                    deliver(SaveOutcome.STALE)
                } else if (current()) {
                    deliver(save(server, message))
                } else {
                    suspendWriter(message)
                    deliver(SaveOutcome.JOURNALED)
                }
            }
        } catch (_: RejectedExecutionException) {
            suspendWriter(message)
            deliver(SaveOutcome.JOURNALED)
        }
    }

    // Only explicit recovery or a fresh snapshot may retry an uncertain
    // checkpoint. Already queued periodic work must honor the same barrier.
    fun save(
        server: CheckpointApi,
        message: JSONObject,
    ): SaveOutcome {
        val result =
            runCatching {
                synchronized(this) {
                    if (!owns(message)) {
                        return if (load().has(message.getString("path"))) SaveOutcome.JOURNALED else SaveOutcome.UNKNOWN
                    }
                    if (active?.suspended == true) return SaveOutcome.JOURNALED
                }
                flush(server, message, fromWriter = true)
            }.getOrDefault(SaveOutcome.UNKNOWN)
        if (result != SaveOutcome.CONFIRMED) suspendWriter(message)
        return result
    }

    @Synchronized fun defer(message: JSONObject) {
        try {
            record(message)
        } finally {
            suspendWriter(message)
        }
    }

    @Synchronized fun record(message: JSONObject): WriterReceipt {
        val watch = active?.takeIf { owns(message) } ?: throw StaleWriter()
        check(!watch.suspended || message.optBoolean("final")) { "Periodic checkpoint writer is suspended" }
        val path = watch.path
        val duration = message.getDouble("duration")
        val position = message.getDouble("position")
        require(duration in MIN_DURATION_SECONDS..MAX_DURATION_SECONDS && position in 0.0..duration)
        // An acknowledged completion has no journal entry left, but a
        // closing reset still belongs to the same playback.
        if (watch.ended && position == 0.0 && message.optBoolean("final") && !message.optBoolean("replay")) {
            return watch.receipt
        }
        val sample = JSONObject().put("position_seconds", position).put("duration_seconds", duration)
        val entries = load()
        if (!entries.has(path)) {
            entries.put(
                path,
                JSONObject()
                    .put("hash", watch.hash)
                    .put("temporary", watch.temporary)
                    .put("body", checkpoint(watch.revision, sample, watch.viewed)),
            )
        } else {
            val entry = entries.getJSONObject(path)
            val prior = entry.optJSONObject("next")
            // Preserve completion across a subsequent backward seek.
            if (prior != null && reachedEnd(prior.getDouble("position_seconds"), prior.getDouble("duration_seconds")) &&
                !reachedEnd(position, duration)
            ) {
                entry.put("after", sample)
            } else {
                entry.put("next", sample)
                entry.remove("after")
            }
        }
        persist(entries)
        watch.ended = position == duration
        return watch.receipt
    }

    // Only the network executor calls flush. A queued sample acquires its
    // revision and viewed flag from the confirmed predecessor, never a GET.
    private fun flush(
        server: CheckpointApi,
        message: JSONObject,
        fromWriter: Boolean = false,
        confirmed: (JSONObject) -> Unit = {},
    ): SaveOutcome {
        val path = message.getString("path")
        while (true) {
            val body =
                synchronized(this) { load().optJSONObject(path)?.getJSONObject("body") } ?: return SaveOutcome.CONFIRMED
            val reply =
                (1..2).firstNotNullOfOrNull {
                    // A deferred final may arrive during the previous PUT.
                    if (fromWriter && synchronized(this) { !owns(message) || active?.suspended == true }) {
                        return@firstNotNullOfOrNull null
                    }
                    runCatching { request(server, message, path, body) }.getOrNull()?.takeIf {
                        it.getInt("status") < 500
                    }
                } ?: return SaveOutcome.JOURNALED
            val status = reply.getInt("status")
            if (status == 404) {
                retireIfRemoved(server, message, path)
                return if (path in pending()) SaveOutcome.JOURNALED else SaveOutcome.STALE
            }
            val saved = decode(reply)
            if (status == 200 || status == 201) confirmed(saved)
            synchronized(this) {
                val entries = load()
                val entry = entries.getJSONObject(path)
                require(entry.getJSONObject("body").getString("checkpoint_id") == body.getString("checkpoint_id"))
                if (status != 200 && status != 201) {
                    if (status == 409 && saved.optString("type").endsWith("/stale-progress-save")) {
                        entries.remove(path)
                        persist(entries)
                        rejectWriter(path)
                        return SaveOutcome.STALE
                    }
                    return SaveOutcome.JOURNALED
                }
                val revision = saved.getString("revision")
                val viewed = saved.getBoolean("viewed")
                val next = entry.optJSONObject("next")
                if (next == null) {
                    entries.remove(path)
                } else {
                    entry.put("body", checkpoint(revision, next, viewed))
                    entry.put("next", entry.remove("after"))
                }
                persist(entries)
                active?.takeIf { it.path == path }?.let {
                    it.revision = revision
                    it.viewed = viewed
                }
            }
        }
    }
}
