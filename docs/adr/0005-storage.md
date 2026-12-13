<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

# 5. Storage

- Status: accepted on 2026-10-20. The milestone 2 spike confirmed the
  engine behavior this record depends on, as ADR 2's capability report
  records. Milestone 4 decided how torrents with pieces longer than the
  cache are reported, fixed the defaults, and implemented the record; its
  end-to-end scenarios and exit-criterion test pass the memory streaming
  gate. [ADR 7](0007-feasibility-decision.md) records the milestone 5
  benchmarks and the readahead change they prompted. One deviation remains,
  as ADR 2's gaps record:
  librqbit drops a failed torrent's storage, so its verified pieces leave
  the cache instead of staying as eviction candidates. Milestone 6 made
  cache capacity a setting, decided how it changes at runtime, and
  implemented [capacity changes](#capacity-changes).
- Date: 2026-10-19

## Context

Memory storage streams torrents without writing their content to disk.
It must keep memory bounded while several readers seek through files larger
than the memory available, and it must stay byte-correct when pieces leave
memory and are downloaded again. The implementation plan makes this the
feasibility gate: byte-correct streams must progress under sustained
eviction while cache usage stays within cache capacity.
[ADR 9](0009-disk-storage.md) defines disk storage for persisted torrents.

Earlier records constrain the design:

- [ADR 2](0002-engine-selection.md) selects librqbit as the candidate engine.
  Its `TorrentStorage` trait is synchronous, learns about verified pieces
  only through `on_piece_completed`, and cannot tell the engine that a piece
  was evicted. Eviction therefore needs the completion invalidation patch. A
  partial piece evicted before verification fails its hash check and gets the
  peer that sent it disconnected, and a failed write fails the whole torrent.
  Memory storage must return an error for every read of a piece it does not
  hold, never zeros, which also makes librqbit discard a stale saved bitfield
  after a restart.
- [ADR 3](0003-peer-behavior-for-evicted-pieces.md) decides that torrents in
  `memory` storage mode do not upload, so no peer learns about a piece that
  the piece cache may evict.
- The [lifecycle](../lifecycle.md) defines readers, idle readers, the piece
  wait bound, pausing, deletion, and the rule that unpinned pieces of paused
  and failed torrents are evicted first.
- `api/openapi.yaml` reports `capacity_bytes`, `usage_bytes`,
  `pinned_bytes`, and `eviction_count` in the cache statistics and defines
  the `memory` and `disk` storage modes.

## Decision

### One global piece cache

All torrents in `memory` storage mode share one piece cache with one cache
capacity. There are no per-torrent quotas: a single torrent being watched
may use the whole capacity, and torrents nobody reads lose their pieces
first. The `cache_capacity_bytes` setting sets the capacity, at runtime
too, as [capacity changes](#capacity-changes) describes.

The piece cache holds one piece buffer per resident piece, sized to the
piece's length, and is the storage that librqbit reads and writes through
`TorrentStorage` for every torrent in `memory` storage mode. Readers read
from the same piece buffers, so a piece is held in memory once however many
readers need it.

Piece buffers use the system heap. On Linux with glibc, macOS, and Windows,
a dedicated thread samples process memory and cache usage every 100 ms.
This lets idle Tokio blocking workers retire between bursts of work.
The baseline is the largest observed excess of process memory
over cache usage before the first completed buffer release. After a
buffer is freed, including when a torrent is removed, it asks the system
allocator to return free pages when the excess stays above that baseline
by at least 32 MiB or one eighth of the configured cache capacity,
whichever is greater, for two samples in a row. Each trim requires a
new buffer release and waits at least 500 ms after the previous attempt.
The worker runs outside the cache lock and retries failed memory samples
after one second. A failed trim call on Windows still requires another
buffer release before the next attempt.

Linux uses anonymous RSS and glibc heap trimming. macOS uses physical
footprint and malloc zone pressure relief. Windows uses private committed
bytes and asks the default process heap to optimize its caches and
decommit free memory where possible. Debug logging records the observed
before-and-after memory when the sampled value falls after a trim.
Trimming is best effort and does not set a process memory limit.

### Cache usage

Cache usage counts these bytes against cache capacity:

- **Pending allocations.** Capacity reserved for a piece whose piece buffer
  does not exist yet. A piece's full length is reserved before the engine
  requests the piece.
- **Resident piece buffers.** Every piece buffer that holds piece data,
  verified or partial, counted at the piece's full length.
- **Retained reusable buffers.** Freed piece buffers kept for reuse to avoid
  repeated allocation of large blocks. The pool is bounded, and it is
  emptied before any piece is evicted to make room. Buffers removed from
  the pool stay charged until their memory is released.
- **Detached piece buffers.** Buffers removed from their slots after
  eviction, peer disconnect, or torrent removal. They stay charged until
  freed. The blocking worker frees them once no copy holds them. During
  shutdown, the worker hands off buffers still in use so the last holder
  frees each buffer and releases its charge.

A piece's full length is counted exactly once from its reservation through
allocation, use, and teardown. The charge moves with a buffer that is kept
for reuse. Bytes yet to be written to a partial piece are included in the
full length already charged.

The cache reserves capacity when the engine selects a piece to request.
The engine asks under its torrent state lock. If the reservation needs
more room, it queues the piece and wakes the evictor without reclaiming
any buffers on the peer task. The evictor releases retained buffers on a
blocking worker and admits the pieces that now fit before evicting.
The worker credits buffers already being freed toward the shortfall and
evicts to cover any remaining deficit. Those buffers stay charged until
teardown finishes.
An admission counts as a pending allocation until the peer claims it,
the request is canceled, or one second passes without a claim.
Those torrents select pieces again. Their remaining requests keep their
queue positions, so lower-priority requests wait until the peers renew
them or one second passes. A renewed request keeps its original wait
time for ordering among pieces with equal priority. The
[bounded fallback](#bounded-fallback) covers pieces that still need room.
Shutdown waits for any running pass to finish. A write without a
reservation can wait for concurrent retained-buffer teardown if it needs
that capacity. The wait releases the cache lock.

Cache capacity does not bound the process. Hash verification, peer
connections, HTTP responses, metadata, and engine bookkeeping allocate
outside the piece cache and are not counted. The cache statistics report
cache usage, and the acceptance document measures process resident set size
(RSS) separately.

### Partial pieces

A partial piece stays resident until it passes or fails hash verification;
it is never evicted. On success it becomes a verified piece and eviction
candidate. On failure its piece buffer is released or returned to the
retained reusable buffers, and its reservation ends. The engine requests
the piece again only after a new reservation, like any other piece.

A partial piece that can no longer complete is discarded rather than kept:
when its torrent is paused, fails, or is deleted, the engine stops writing
to it, marks its blocks missing in its piece completion records, and the
cache ends its reservation. Detached partial buffers, including those from
a peer disconnect, stay charged until they are freed. Starting the torrent
again requests the piece from the start. A partial piece of a started
torrent that receives no block for the piece wait bound, for example because
its peers left, is discarded the same way, so stalled pieces cannot hold
capacity indefinitely. Other partial pieces of started torrents stay resident.

### Pinning

Eviction skips pinned pieces. Readers and preloads in memory storage
pin cache pieces. A pin is released when its owner is released, canceled,
replaced, or expires:

- **Current pieces.** Each active or idle reader always pins the piece at
  its current position.
- **File-boundary ranges.** Within the torrent's readahead budget, a reader
  also pins the first and last pieces of the file it reads, which players
  read repeatedly for container headers and indexes.
- **Next pieces.** Within what remains of the budget, a reader pins the
  piece after its current one.
- **Preload ranges.** From milestone 6, each active preload pins its range.

The rest of a reader's readahead window has the reader's piece priority.
Eviction can remove those pieces. As memory readers come and go, the
scheduler recalculates their shares of the readahead budget. A window
covers at least the current and next pieces when both fit within the
file, even if its share is smaller.

A piece covered by several pinned ranges is pinned once. Because eviction
works on whole pieces, `pinned_bytes` reports the full length of every
resident piece that at least one pinned range covers, each piece once; it is
not the sum of the pinned ranges' lengths. The contract's description of
`pinned_bytes` must state this before milestone 4 implements it. A pinned
piece that is not yet resident has the highest piece priority among its
owners; pinning reserves no capacity until the piece is downloaded.

### Eviction order

Only verified, unpinned pieces are evicted, in this order:

1. Pieces of paused and failed torrents.
2. Pieces of started torrents.

Within each class the least recently used piece goes first, where use is a
reader reading from the piece or the piece being verified. Pieces of a
deleted torrent are not evicted: the adapter releases them as soon as the
engine has deleted the torrent, without waiting for the engine's tasks to
end, and they do not increase `eviction_count`.

An eviction performs completion invalidation in the engine, which, under
the torrent state lock, calls the storage to remove the piece from the
cache index and then marks it missing; only then is the piece buffer freed
or reused. A reader whose read finds the piece gone therefore finds it
missing when it checks again, and no write for the piece can begin until it
is requeued. The cache never holds its own lock while it takes the engine's
torrent state lock, so the lock order is always torrent state, then cache,
as the E3 findings in ADR 2 confirm.
[Background downloads](../lifecycle.md#background-downloads) run only in
disk storage and do not use the piece cache.

### Bounded fallback

Demand from pinned ranges and partial pieces can exceed cache capacity,
for example with many concurrent readers, large pieces, or a small
capacity. The cache still enforces the capacity bound described under
[capacity changes](#capacity-changes) while allowing readers to make
progress where possible.

Readahead pins are bounded ahead of time, as [pinning](#pinning)
describes: each torrent's pins stay within its readahead budget except for
its readers' current pieces, and next pieces lose their pins before
file-boundary pieces do. Every pinned piece beyond the budget is therefore
a reader's current piece, which an active reader can read and leave and an
idle reader gives up through the first step below, so pins cannot deadlock
the cache; the spike showed it with six active readers whose current
pieces alone needed more than the capacity. When a shortfall remains after
crediting buffers already being freed and there are no evictable pieces,
the cache reduces other pins in this order.

1. Release the oldest idle readers, with their pins, as the idle reader
   limits already do. This is a third release condition beside the idle
   timeout and the idle reader limits, as the lifecycle states. The evictor
   releases one idle reader at a time, including when the reservation is
   for the idle reader's own readahead.
2. When there is no idle reader to release, end the newest preload that
   pins cache pieces. End one at a time, as the
   [lifecycle](../lifecycle.md#preloads) describes.

If the current pieces of active readers and the partial pieces still
exceed capacity, the cache admits no new piece, and the engine does not
request pieces it cannot store. A reader whose piece cannot be stored waits
like any reader for a missing piece and is canceled when the piece wait
bound expires. When capacity becomes available, the cache readmits waiting
pieces in priority order. Among pieces of equal priority, it uses the order
in which they started waiting.

### Capacity changes

A change of cache capacity applies at once, to the piece cache and to the
readahead budget, which stays half of the capacity. The scheduler
rebalances all reader windows and the cache pins of memory readers.

- **Growing** admits waiting pieces in the order the bounded fallback
  readmits them.
- **Shrinking** may leave cache usage above the new capacity. The evictor
  then treats the excess like a waiting reservation: it releases retained
  reusable buffers, evicts verified, unpinned pieces in eviction order, and
  releases the oldest idle readers when nothing is evictable, until usage is
  within capacity. Buffers detached while usage exceeds capacity are
  freed instead of retained. Partial pieces and active readers' current pieces
  stay resident during a shrink. Usage can remain above capacity while buffers
  await teardown, partial pieces are in progress, or active readers pin their
  current pieces. No reservation is admitted while usage exceeds capacity.

Usage above capacity after a shrink is bounded by the usage at the moment
of the change. The cache checks each new charge against the capacity in
effect.

The engine refuses a capacity below the piece length of a memory torrent
registered in the cache. The check and the change happen under the cache
lock using the recorded piece lengths. A memory torrent added
concurrently is checked again against the capacity in effect when its
storage exists, as [pieces longer than the cache](#pieces-longer-than-the-cache)
describes.

The application stores a shrink only after the engine accepted it, and
other changes before applying them, since only a shrink can be refused; a
failed write applies the previous settings again, as the lifecycle's
Settings section describes.

The cache never answers a write it cannot hold with a failure, because a
failed write fails the whole torrent. Instead, capacity is reserved before the
engine requests the piece, so the engine never receives blocks it cannot
store. A write to a piece without a reservation credits buffers already
being freed and evicts to cover any remaining shortfall. If capacity is
still unavailable, the write is dropped and logged rather than failed.
The piece then fails its hash check and is fetched again with a reservation. Patch
P12 keeps the engine from requesting a piece while its hash is checked, the
race that once left a peer writing to an unreserved piece and, with the cache
full, stopped a stream. A memory torrent whose piece length exceeds cache
capacity cannot stream any piece, so it is refused, as [pieces longer than the
cache](#pieces-longer-than-the-cache) describes.

### Pieces longer than the cache

A piece is the unit of verification and eviction. In memory storage, a
torrent with pieces longer than the cache cannot hold even one piece:

- **Uploaded torrent files** are rejected at creation as
  `unsupported-torrent`, whose detail names the piece length and the cache
  capacity. The torrent is never created.
- **Magnet torrents** learn their piece length only from the retrieved
  metadata. When it exceeds cache capacity, the torrent fails with a
  `failure` detail naming both lengths, and retrieval is not retried, as for
  other invalid retrieved metadata. Pausing and starting it does not help
  until cache capacity grows; deleting it works as for any torrent.

The check compares the piece length with cache capacity alone. A piece that
fits the capacity but not the room left beside pinned pieces waits, as the
bounded fallback describes. The engine refuses to shrink cache capacity
below a registered memory torrent's piece length, as [capacity changes](#capacity-changes)
describes.

### Milestone 4 defaults

The table records the defaults set in milestone 4. Runtime settings can
override the values described in the [lifecycle](../lifecycle.md#settings).

| Parameter | Default | Notes |
|---|---|---|
| Cache capacity | 256 MiB | One global capacity for every torrent in memory storage |
| Readahead budget | Half of cache capacity | Memory readers share the available budget across torrents. Each disk torrent divides a separate budget of the same size among its readers. Memory readers' pins beyond their current pieces stay within the available budget |
| Retained reusable buffers | At most 4 | Added to the pool only when no reservation waits. Counted in cache usage and released before eviction when more room is needed |
| Piece wait bound | 60 seconds | A reader canceled after it; a peer that delivers none of its requested chunks for this long disconnected, which discards its partial pieces |
| Idle timeout | 30 seconds | As the lifecycle defines |
| Idle reader limits | 4 per torrent, 16 in total | As the lifecycle defines |
| Request window | 32 blocks per peer | librqbit's default is 128 blocks; a smaller window shortens seeks |

### Storage modes

- **Memory.** The piece cache backs `memory` storage. Reads of missing pieces
  return an error. After a restart, the cache starts empty and every piece
  counts as missing.
- **Disk.** Persisted torrents can use `disk` storage. Verified pieces stay
  in files outside the piece cache. The shared session disables librqbit's
  fastresume. Disk storage manages its own resume bitfield, as
  [ADR 9](0009-disk-storage.md) describes.

### Upload

Following ADR 3, torrents in `memory` storage mode do not upload, so the
piece cache never serves peers and an eviction never contradicts an
announcement to a peer. Torrents in `disk` storage mode upload normally. A
transition from `disk` to `memory` closes existing peer connections before
the first eviction.

## Consequences

- The completion invalidation patch from ADR 2 is mandatory. Without it,
  evicted pieces are never downloaded again and the prototype fails its
  gate.
- The engine adapter needs a priority hook that both orders piece requests
  and stops requesting pieces the cache cannot reserve, which extends ADR 2's
  priority patch from ordering to capacity.
- Every piece buffer counts at its piece's full length from the moment it is
  reserved, so cache usage overstates the bytes actually written while
  pieces are partial. This keeps the bound strict.
- Small cache capacities trade throughput for memory: with readahead
  windows at their minimum, a reader waits for every piece in turn.
- Paused torrents keep their verified pieces until the cache needs the
  room, so starting a paused torrent again can resume from memory.
- Capacity changes at runtime follow the same eviction order and fallback
  when capacity shrinks below usage. See [capacity changes](#capacity-changes)
  for the charges that can keep usage above the new limit.

## Spike findings

The milestone 2 spike built the piece cache in `crates/torrplay-engine`
and tested it in experiments that now live in `crates/torrplay-engine/tests`;
ADR 2 records each experiment.
These findings bear on this record, and the capability report decides
which become part of the decision.

- **Eviction works without lock-order inversion** (E3), on started,
  paused, and finished torrents. The order is the torrent's state lock,
  then the cache's, as [eviction order](#eviction-order) describes.
- **Capacity is reserved when the engine selects a piece** (E6). librqbit
  asks the storage under the torrent's state lock, where eviction is not
  possible, so a reservation that does not fit waits instead. An evictor
  task holding no lock evicts verified, unpinned pieces and wakes the
  torrents whose reservations now fit, and writes never wait for room.
  Usage stayed within capacity in every test, including six readers whose
  current pieces alone needed more than the whole cache.
- **Discarded partial pieces are cleared.** When librqbit requeues a piece
  whose peer died, whose hash check failed, or whose torrent paused, it
  already marks the piece's blocks missing, and the storage's new release
  hook drops the partial buffer and its reservation. A partial piece whose
  peer stops delivering is discarded the same way once the peer is
  disconnected after the request stall timeout, the piece wait bound,
  which fork patch P6 adds (ADR 2).
- **Readers do not retry; the engine does** (E3). A stream that loses its
  piece between its completion check and its read polls again, so pinning
  is not needed for correctness, only to avoid downloading a piece twice.
- **Pins come in tiers** (E6). A reader always pins its current piece.
  Within the readahead budget, readers also pin their files' first and last
  pieces, and then their next pieces; the rest of a readahead window has
  priority but no pin. This applies the bounded fallback ahead of time: it
  keeps pinned bytes within the budget, apart from current pieces, which
  their readers can always read and leave, so pins cannot deadlock the
  cache. The capability report adopts the tiers, which [pinning](#pinning)
  and [bounded fallback](#bounded-fallback) now describe. Milestone 4
  readmits waiting pieces in piece priority order across torrents.
- **A piece longer than the capacity is never requested** (CAC-06). Its
  reservation is refused outright, so the torrent stays healthy and its
  readers wait. [Pieces longer than the cache](#pieces-longer-than-the-cache)
  now decides how such a torrent is reported.
- **A torrent must be attached to the cache before it starts** (E3), or its
  first writes can fill the cache before any of its pieces are evictable.

## Questions from the original design

These questions guided the milestone 4 defaults and the milestone 5
measurements. [ADR 7](0007-feasibility-decision.md) records the feasibility
decision and the resulting readahead change.

- How large should file-boundary ranges be for common containers, and does
  pinning the first and last piece suffice for Matroska and MP4 indexes?
- What minimum readahead window keeps a single reader at playback rate with
  controlled local peers, and does sharing half of cache capacity among
  readers leave enough room for eviction?
- Does a pool of retained reusable buffers measurably reduce RSS growth or
  allocator time compared with freeing buffers, and how large should it be?
- Does 256 MiB suit the target devices in the acceptance document?
