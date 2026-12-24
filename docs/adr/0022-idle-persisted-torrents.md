<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

# 22. Release idle memory torrents and register them on demand

- Status: accepted
- Accepted: 2026-12-24
- Date: 2026-12-23

## Context

A saved torrent can stay in the library for years between plays. Before this change,
restore registered each saved torrent with the engine. A started torrent in
memory storage can contact peers even though it never uploads or downloads
in the background. A library can therefore keep network and memory costs
proportional to the number of saved torrents even with no viewers.

[Temporary torrents](0017-player-choice.md#temporary-torrent-grace) already
stop peer activity after ten minutes by default. Their grace period ends
in removal. Applying that policy verbatim to saved torrents would risk
deleting library records. Also, a [disk torrent](../lifecycle.md#background-downloads)
can have work to do throughout a period without viewers.

## Decision

Keep a persisted torrent in the application registry as long as the user
keeps it. For a healthy, started **memory** torrent with verified metadata,
release its engine registration after 1,800 seconds (30 minutes) without
demand by default. Restore eligible records without starting the engine
registration. Register again on the first request that needs data.

Expose `memory_torrent_idle_timeout_seconds` in Settings under Playback and cache
→ Torrents in the library, directly above Torrents outside the library.
Both groups label the field Idle timeout and show minutes. The library
timeout accepts 0–1,440 minutes and defaults to 30.
Keep the API and stored values in seconds (0–86,400). Preserve exact
values when editing other settings, even if the displayed minutes are
rounded. Apply changes on the next sweep, counting time
already spent without demand. Zero disables automatic idle release.
Changing the setting never wakes an idle torrent or changes lazy restore,
disk downloads or temporary torrent expiry. Resetting it restores 1,800
seconds. The spike bypassed the timer.

| Case | Policy |
| --- | --- |
| Temporary | Keep the existing idle timeout, grace, promotion and removal rules. |
| Persisted memory, metadata available | Defer registration on restore and release it after idle use. |
| Persisted magnet awaiting metadata | Continue retrieval under its existing limits. Start idle timing once validated metainfo is saved. |
| Disk | Preserve background downloads, seeding, resume data and file ownership. |
| Manually paused or failed | Preserve the state and existing explicit recovery rules. Playback must never start it implicitly. |

A quiet disk torrent may be waiting for peers or for global playback to
finish. Zero transfer rate is insufficient evidence that it can stop.
Revisit disk storage only with an explicit policy for suspending uploads
and resuming background work.

### Eligibility and restore

Require both the configured and effective storage modes to be `memory`
and no pending storage transition. Check this on startup, backup restore
and each idle claim. If the modes differ, restore the registration eagerly
in the effective mode so `resume_transitions` can finish the interrupted
change in either direction. Reconsider eligibility only after success
or rollback has settled and both modes agree.

A saved magnet must become eligible without anyone opening the library.
Use a bounded, fair sweep of pending metadata retrievals to observe
completion even when no client polls. Validate the info hash and file IDs,
then persist the original metainfo before starting the idle clock. On a
store failure keep the registration, record the error and retry with
capped backoff. Recheck ID, hash and restore generation before publishing
a result. Retire pending work on deletion, replacement or shutdown.

### Preserve the cache capacity constraint

Keep a lightweight piece-length entry for each eligible memory torrent
whose registration is deferred or released. Include these lengths with
registered and pending layouts in the cache's capacity check under the
same lock. A length entry holds no buffer and charges no cache bytes.
Install it before relinquishing the registered layout. Keep it through
activation until the new layout protects the same constraint. A failed
wake leaves the entry intact. Remove it on confirmed deletion or committed
transition to disk. Preserve coverage during rollback and replace entries
with their owning records on restore.

During restore, inspect the metainfo and run the same memory storage
validation as an eager add before accepting a deferred record. Atomically
check capacity when installing its length entry. Surface an oversized
piece through the existing restore failure path. A concurrent shrink must
either precede that check or account for the entry. Keep the existing
settings rejection and rollback semantics.

### When to release

- Start the clock when the torrent becomes eligible or its last demand
  ends. Use elapsed time. Active streams, idle readers and every
  nonterminal preload protect the registration. Keep admitted demand
  continuously through `queued`, `downloading` and `ready`, even without
  pins. Release it on cancellation, failure or expiry. Preserve the
  original ID, queue order and deadline. Polling never extends a deadline.
- On the existing ten-second sweep, claim bounded batches without
  starving temporary cleanup. Skip busy torrents. Recheck demand, state,
  both storage modes, pending transitions and the registry generation
  under the per-torrent lifecycle guard. Serialize release with activation,
  configuration changes, backup restore and deletion. Never wait for
  engine I/O under a registry lock.
- Confirm that the original metainfo is recoverable from the store and
  matches the info hash. Preserve file identities, URLs, poster, library
  membership, progress, configuration and cumulative in-process statistics.
  Do not write a user pause, start a grace deadline or call the application
  deletion path.

### Internal readers

Require every internal reader, including progress inference and seek-index
generation, to acquire a non-waking claim under the same admission guard
as release. Acquire it before looking up the live handle. Hold it through
all range opens, reads and reader cleanup, including between ranges.
If release wins or the registration is absent, skip the work. Retry only
on a subsequent live opportunity for the same torrent and file generation.
Discard stale results on replacement. If the reader wins, defer release
until it finishes. Enforce the index timeout, release the claim on every
exit and prevent background retries from renewing the user idle deadline.
Once that deadline passes, refuse new internal claims until user demand
returns. Internal readers must close directly on drop, including on
success. They must never park as idle playback readers or extend an
existing parked reader's lifetime. Never hold a lifecycle lock across
the reads.

### Own the release through completion

Add a dedicated memory-only engine operation. Under the torrent operations
lock, verify registration identity and memory storage again before taking
the live handle. The operation must have no path to deleting disk data.
An application-owned task retains the lifecycle guard, engine operation
and any blocking deletion handle through settlement. A caller timeout or
cancellation stops that waiter only. Track tasks, surface failures and
join them before engine shutdown or registry replacement.

1. Quiesce torrent-specific discovery, retries, peers and writes. Capture
   final cumulative torrent counters, including bytes from earlier
   registrations, before deleting the session entry. Leave shared services
   running.
2. Confirm session removal, detach the cache and release the handle.
   Detached buffers remain charged through teardown. Return the counters
   with the release result. Publish them once with the idle record and
   carry the totals into the next registration. Session-wide counters
   already include these bytes.
3. On failure, keep the record and counter snapshot. Resume an existing
   handle only if it is still registered and usable. After confirmed
   removal, finish outstanding cleanup without reinstalling a stale
   handle. If ownership is uncertain, block re-registration of that hash
   and track reconciliation with bounded waits and retries. Surface an
   unresolved failure and keep the hash reserved until settled. Never
   fall back to temporary removal.

### Reads during release and activation

Give statistics and preload reads a consistent view without requiring
an engine handle. Before extracting the handle, publish a per-registration
snapshot of torrent state, counters and retained preload results under
the admission guard. Route reads to it through teardown. A read already
using the engine must recheck the generation and use the published view
if the handle changed, even on an engine error. Serialize publication
with updates so a stale sample cannot lower cumulative counters.

Replace the snapshot atomically with the settled idle view, including
final counters, zero rates and empty piece maps of the correct length.
Keep serving that view through activation until the replacement can
report its counters with the saved offset. Apply the same handoff on
rollback. Never expose a transient missing torrent or reset statistics
because a registration is absent. Real deletion invalidates the view.

Keep ended preloads visible across transitions for the existing bounded
[retention period](../lifecycle.md#preloads), subject to the same list
limits and deletion rules. Merge retained and new results by ID on wake.
A valid file with no results returns an empty collection. A missing or
canceled preload ID returns `404`. Neither lookup registers the torrent.

### When to register

Restore and validate stored metadata and file IDs before declaring the
library ready. Keep existing restore errors visible. Defer only the engine
work. Newly added torrents may register immediately for validation or
metadata retrieval. A promoted temporary torrent must lose its expiry
deadline, including when promotion occurs in grace.

An authorized content GET that needs a body or an admitted preload that
needs data can wake a started torrent. Share one bounded activation across
concurrent requests for the same hash. Bound concurrent activations and
queued waiters across all hashes, with a deadline and retryable overload
response. Recheck identity and desired state after asynchronous work.
A canceled request releases its demand without stranding the task or
canceling another reader. Explicit Resume and a switch to disk must also
be able to register the torrent. Preserve storage rollback and join
outstanding transitions during shutdown.

Answer listing, search, statistics, file metadata, token issuance, DLNA
browsing, HEAD, conditional hits and rejected ranges without waking peers.
Background inference must not wake the entire library. On a transient
activation failure, return a retryable error before sending content headers
and preserve the saved torrent. Keep permanent validation failures visible.

### Preload admission before activation

After authorization and validation, atomically reserve one slot against
both [preload limits](../lifecycle.md#preloads) before claiming demand,
starting or joining activation, or reconnecting peers. Use the same
accounting for active and unregistered torrents. Count pending reservations
alongside queued, downloading and ready preloads toward the limits of four
per file and 16 globally. If either limit is full, return
`409 too-many-preloads` without waking the torrent or resetting its timer.

Release the accounting lock before waiting. Under the admission guard,
recheck identity and eligibility, then claim demand before activation.
Bound the wait. On creation, atomically convert the reservation into a
live preload and transfer demand to it without counting it twice. On
cancellation, timeout, rejection or failure before creation, release the
reservation and any demand claim exactly once. A concurrent stream or
preload keeps its own claim.

### Configuration while unregistered

Serialize configuration writes with release and activation. Check
`If-Match` against the current configuration and commit the requested
fields together. An observed state change updates the torrent state ETag,
the affected listing versions and their page ETags. It leaves the
configuration ETag intact. Apply these rules to a healthy unregistered
record:

- Repeating `desired_state: started` on an idle torrent is a no-op.
  It neither wakes the torrent nor changes the configuration ETag.
  Library edits in the same patch still apply.
- Pause persists `paused` and reports `paused` without registering or
  contacting peers. Retain the piece-length constraint and statistics.
  GET and preload cannot wake it. Repeating pause is idempotent.
- Resume from `paused` to `started` explicitly requests activation.
  Validate and stage a paused memory registration, then store the
  change before allowing peer activity. Start the idle clock on success.
  If starting fails after commit, expose the existing failed state and
  recovery path. Never silently undo a committed desired state.
- For a disk switch, validate disk support and space from stored metadata.
  Stage a paused memory registration if needed. A combined pause and disk
  patch commits both fields before starting the existing asynchronous
  transition. Keep the torrent paused throughout. For a combined resume
  and switch, honor the committed desired state during the transition.
  On transition failure follow [storage rollback](../lifecycle.md#storage-mode-transitions),
  retaining the committed desired state and reporting the storage error.

A rejected preflight, stale write or failed transaction must leave the
winning configuration, ETag, observed state and piece-length constraint
intact. Keep the old view until commit. Reconcile and release any staged
handle under the same ownership rules as idle teardown. Confirm the
constraint remains covered before discarding a staged layout.

### Contract and clients

Use an observed state of `idle` for an eligible saved torrent whose
engine registration has been released or deferred. Its desired state
remains `started`. It has no live peers, readers, transfer rates or cached
pieces. Reserve `in_grace` for temporary torrents with an expiry deadline.
Do not classify idle torrents as actively downloading or manually paused.

Define the state, statistics, errors and transitions
in the glossary and OpenAPI contract. Update generated types, examples,
metrics, state counts, filters, both client languages, the demo and
adapters together.

## Evidence and alternatives

The [Linux ARM64 spike](../../bench/results/linux-idle-torrents.md)
compared four policies at 10, 50 and 100 torrents. It used the engine
directly with explicit loopback peers and idle reader retention disabled.
Lazy runs skipped warm-up. Each measured title woke at most once. The
large-metadata series measured registration without payload transfer.
Neither series exercised lazy restore and subsequent release together.

- **Keep all registrations active.** With 100 small torrents the active
  group retained 96 peer connections after four torrents completed.
  A previously unplayed torrent delivered its first byte in a median
  0.67 ms with its seed already connected. This favors immediate playback
  at the cost of maintaining peers for unwatched titles.
- **Pause and drain in place.** This stopped peer activity and preserved
  fast engine resume. With small torrents it retained only about 0.8 MiB
  more allocated memory than removal across 100 torrents. With 8,192
  pieces per torrent and no peers it retained 23.14 MiB above baseline,
  compared with 0.26 MiB after removal. The paused state still owns
  metadata, storage and the chunk tracker.
- **Unregister after idle use.** This released more allocations while
  preserving the same ID on re-add. Median first byte after either pause
  or removal was about 45 ms on loopback. At 100 torrents p90 was 87 ms
  after removal versus 49 ms after pause. Pause also had reads over
  87 ms at 10 and 50 torrents. Four processes per case cannot establish
  a consistent tail penalty. Public swarm discovery could take longer.
- **Also defer registration at startup.** With the larger metadata,
  deferring all 100 registrations kept median process RSS near 25 MiB.
  Eager startup followed by either pause or removal left it near 52 MiB.
  Allocator reuse and process RSS are different measures. Deferring work
  avoids the initial allocations and peer traffic.

Choose removal plus lazy restore for the prototype. The goal is bounded
work and reusable memory as the library grows. Immediate RSS reduction
after playback is not guaranteed.

## Implementation validation

1. Use a controlled clock to cover the boundary, reader reuse, long-lived
   preloads, activity during a sweep, manual pause, failure, promotion,
   metadata completion and unchanged temporary expiry. Verify a restored
   library can be browsed with no eligible engine registrations.
2. Complete a persisted magnet without subsequent requests. Inject a
   failed metainfo write, verify retry and restart from the stored bytes,
   and race a delayed result with deletion and backup restore.
3. With an idle 8 MiB-piece torrent, reject a shrink to 4 MiB. Race
   shrinking and failed settings writes against release, activation and
   rollback. Restore oversized metadata and verify the same failure as
   eager registration. Confirm deletion releases the constraint.
4. Restart after interruptions in both storage transition directions.
   Verify eager recovery, rollback, data preservation and eventual idle
   eligibility only for settled memory torrents.
5. Race concurrent GETs and preloads against cancellation, deletion,
   restore, storage changes and shutdown. Inject failures before and after
   session deletion, including a timeout while blocking work continues.
   Verify one registration per hash, monotonic counters without double
   counting, stable URLs, byte accuracy, cache accounting and task cleanup.
   Saturate activation across many hashes and verify bounded work and
   recovery after overload.
6. On another torrent, fill the preload budget with a newly ready preload
   that has no reader. Queue the target preload with an expiry longer
   than the idle interval. Advance only the idle eligibility and sweep
   clock past the idle deadline. Leave the engine clock untouched so the
   ready preload retains its 15-second protection. Verify the target is
   still queued after the sweep. Cancel the ready preload and verify that
   the target progresses under its original ID. Check that cancellation,
   expiry and failure restart the idle clock only when the last demand
   ends. Fill each preload limit
   separately and check that rejected requests cause no new registration,
   dial or idle deadline change. Race two idle torrents for the final
   global slot. Only the winner may wake. Cancel a pending winner and
   inject activation failure in separate runs. Verify the freed slot can
   be reused and no demand leaks.
7. Exercise repeated start, pause and resume while unregistered. Combine
   pause and resume with disk switches. Inject stale ETags, preflight
   rejection, write failure, failed start and transition rollback. Check
   peer silence while paused, state and configuration ETags, listing
   versions, page validators, capacity protection and restart.
8. Poll statistics, preload collections and individual IDs continuously
   through handle extraction, deletion from the session, activation and
   rollback. Check monotonic counters, retained results, expiry, empty
   collections and genuine 404s without spurious errors or extra wakes.
   At the normal 30-minute timeout, ended preloads have already aged
   out after five minutes. For the nonempty case only, inject a one-minute
   torrent idle interval, leaving preload retention unchanged. Fail the
   last preload, release and wake within five minutes of its end, and
   verify the same ID and `ended_at` until the original retention deadline.
9. Force a sweep before internal admission, between seek-index ranges and
   during an outstanding read. Exercise timeout, cancellation and restore.
   Set idle reader retention to one hour. After a successful index read
   and after cancellation verify that no internal reader parks, no user
   reader deadline moves and release proceeds on the original schedule.
   Check for stale publication, accidental wake and leaked demand claims.

### Benchmark the combined policy

Replay identical HTTP traces on matched release builds of the current
server and the prototype. Restore the same persisted mixed library with
normal idle reader retention, including disk downloads and seeds. In one
process per trial, browse without waking torrents, play, seek, wait for
release and reopen the same URLs repeatedly. Include preloads, concurrent
wakes of one and many titles, and short gaps that should avoid release.
Verify disk downloads and uploads follow existing playback rules.

Record restore-to-ready time, admission wait, registration time, peer
discovery and connection times, HTTP first byte, stalls and throughput.
Compare explicit loopback peers with controlled local tracker discovery,
delayed responses and unreachable seeds. Record overlapping phases
separately. Collect CPU, allocated bytes, RSS, cache usage, peer activity
and transferred bytes. Retain revisions, conditions, raw runs and latency
distributions across independent processes.

Observe a longer mixed-library run on Armbian. Check whether idle peer
activity subsides and memory levels off across cycles. Compare the 30-minute
default with shorter and longer intervals using the same access trace.
Reconsider pause in place if re-registration materially degrades playback.

### Implementation acceptance thresholds

These are engineering budgets for the prototype, set before measuring
the combined policy. The engine spike did not test them. Use the
[benchmark definitions](../acceptance.md#measurements) with the current
Rust server as the baseline. Keep warm requests separate from the first
play after restore and the first play after release. Compare the same
trace positions, even when the baseline still has a connected peer.

For latency and stalls, run at least 20 independent process pairs per
trace and network profile, alternating build order. Pool requests within
each build, trace, profile and latency class. Require 100 observations
per applicable cell, using five or more distinct restored titles per run
for cold starts. Compute nearest-rank p90 over requests for latency and
over whole runs for stall counts and durations. Also publish per-process
distributions. Missing quotas are inconclusive. Preserve outliers and
report failed runs.

In these short trials and controlled lifecycle tests, an injected clock
may advance only idle eligibility and sweep timing during inactive gaps.
Allow normal reader retention to finish first. Keep network I/O, playback,
request deadlines and all measured intervals on real clocks. Record each
advance and use identical request timing on both builds.

| Measure | Required result |
| --- | --- |
| Warm first byte and seek latency | Median at most 110% of baseline plus 10 ms, p90 at most 125% plus 25 ms. |
| First byte and first playable data after restore or release | Median at most 110% of baseline plus 100 ms, p90 at most 125% plus 250 ms on direct loopback. Apply the network allowances below to both limits. |
| Paced playback stalls over 500 ms | Zero on healthy loopback. On shaped links, p90 count per run must not increase and p90 total stall time per run must stay within 10% of baseline plus 500 ms. |
| Correctness | Zero unexpected errors, timeouts, byte mismatches, cache overruns, lost preloads or unclean shutdowns. Injected failures must produce the specified error and recover within the configured bounds. |

For cold playback on shaped links allow four additional configured
peer round trips at the median and six at p90 for connection setup and
request exchange. Use twice the configured one-way propagation delay per
round trip. Add one configured tracker response delay and one deliberate
seed availability delay to each cold limit where injected. Count each
delay only once. Use zero for absent delays and no allowance for measured
retries. Warm limits apply unchanged to every profile.

The warm budgets protect ordinary seeks. Cold budgets allow reconnection
and cover the roughly 45 ms median observed on loopback. Use ranges of at
least 2 MiB for first playable data. Include delayed but reachable peers
in timing results. Score intentional unreachability and overload against
their expected bounded failures separately.

Run the following checks separately from the latency matrix on the
Linux ARM64 VM with real clocks.

- With the 100 large-metadata fixtures, no payload reads and the same
  persisted records, run five fresh build pairs. Require median allocated
  bytes after lazy restore to be at least 16 MiB below eager restore.
  Sample 30 seconds after readiness with the same glibc measure as the
  spike. This keeps roughly two thirds of the observed 25 MiB opportunity.
- Run one matched pair of 30-cycle soaks on loopback with a fixed
  library, a 256 MiB cache and the 30-minute interval. Keep each process
  running across all cycles. Replay the same plays and gaps. Sample the
  prototype 30 seconds after each release settles and the baseline at
  the corresponding elapsed time. Report both. In the prototype compare
  the medians of cycles 26–30 and 6–10. Allow at most 8 MiB growth in
  allocated bytes and 32 MiB in RSS. The wider RSS budget allows for
  allocator retention. Keep the cache workload fixed and report cache
  charges separately.
- For the simultaneous expiry test only, set `idle_reader_limit` to 100
  and `idle_reader_timeout_seconds` to 3,600. Use one idle reader per
  eligible torrent and small enough ranges to avoid early eviction.
  Verify all 100 readers are parked, then set the timeout to zero in
  one settings update. Require all 100 releases within one second of
  applying the change. Record the spread and measure from the last
  reader release. With no competing work,
  require zero registrations, peers, queued dials and retry tasks by
  30 minutes plus 30 seconds from that instant. Allow at least 50
  eligible claims per ten-second sweep with bounded execution concurrency.
  Two sweeps can admit the batch with ten seconds left for settlement.
  No deferred torrent may initiate discovery before demand. Verify
  per-torrent cleanup independently of shared session activity.

These limits test growth after warm-up. They impose no fixed ratio of
RSS to cache capacity. A failed gate requires investigation and a new
review before rollout. Record any proposed budget change and its
rationale before another comparison.
