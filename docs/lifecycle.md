<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

# Torrent lifecycle

This document defines how a torrent and its readers change state in the
prototype, and what the API returns at each point. Terms follow the
[glossary](glossary.md), status codes and problem types follow the
[API conventions](api-conventions.md), and `api/openapi.yaml` is the contract
these rules constrain. A torrent is persisted, in memory or disk storage,
or [temporary](#retention), in memory storage only.

## State dimensions

A torrent's state has independent dimensions, each exposed separately:

| Dimension | Values | Exposed as | Who changes it |
|---|---|---|---|
| Metadata | unavailable, available | `name`, `size_bytes`, and `file_count` are `null` until available | the engine, once, from an upload or from peers |
| Desired state | `started`, `paused` | `desired_state` in the configuration resource | the client |
| Observed state | `retrieving_metadata`, `downloading`, `paused`, `in_grace`, `idle`, `failed` | `observed_state` in the torrent resource | the application and engine |
| Failure | none, or a failure detail | `failure` in the torrent resource | the application and engine |
| Storage mode | `memory`, `disk` | `storage_mode` in the configuration resource; the storage mode in effect in the torrent resource | the client, through a [storage mode transition](#storage-mode-transitions) |
| Retention | `persisted`, `temporary` | `retention` in the configuration and torrent resources | the client, once, from temporary to persisted |

Observed state is derived from the others and may lag a change of desired
state while the engine applies it:

| Desired state | Metadata | Failure | Observed state |
|---|---|---|---|
| any | any | present | `failed` |
| `paused` | any | none | `paused` |
| `started` | unavailable | none | `retrieving_metadata` |
| `started` | available, persisted memory registration deferred | none | `idle` |
| `started` | available, registered and active | none | `downloading` |

`downloading` means the engine is connected to the swarm and fetches the
pieces its readers need; it does not imply that pieces are being transferred
at any moment. Clients must handle observed states added later.

## Idle persisted torrents

[ADR 22](adr/0022-idle-persisted-torrents.md) applies when the configured
and effective storage modes are both memory. A healthy started torrent
with saved metadata restores as `idle`. The retention sweep releases its
peer session and cached pieces after `memory_torrent_idle_timeout_seconds`
(default 1,800 seconds) without active or parked readers or nonterminal
preloads.
A magnet awaiting metadata continues retrieval. Its idle interval begins once
the server saves the metainfo.

The next sweep applies a changed timeout to elapsed inactivity. Zero
disables automatic release. Lazy restore still applies and changing the
timeout does not wake idle torrents.

The library entry, progress, URLs and configuration survive indefinitely.
The largest piece still limits cache shrinking. Cumulative download totals
survive release within the process. The torrent has no peers, current
transfers or resident pieces while idle. Browsing, HEAD, conditional hits,
invalid ranges and internal indexing do not wake it. A content GET that
needs a reader or an admitted preload reconnects on demand. A temporary
activation failure returns `503` before streaming and leaves the title
available for retry. Missing, corrupt, mismatched or unsupported saved
metainfo causes a `409 lifecycle-conflict` and a visible `failed` state.
Playback and preloads cannot retry it implicitly. Once the cause is
resolved, pause and resume the torrent to retry registration. A disk
switch alone cannot clear the metainfo failure. You can request the
switch and resume together after pausing.

Repeating `started` leaves an idle torrent idle. Pausing it keeps it
unregistered. Explicit resume starts peer activity after the configuration
commits. Disk storage and temporary torrent grace follow their own rules.

## Creation

- `POST /api/v1/torrents` registers the torrent and returns `201 Created`
  before any network activity completes, once the torrent is stored, as
  [Persistence](#persistence) describes.
- Metadata from an uploaded torrent file is available immediately, so the
  torrent starts in `downloading`, or in `paused` if the request asked for
  it.
- A torrent created from a magnet URI starts in `retrieving_metadata`, or in
  `paused`.
- A torrent whose v1 info hash matches an existing torrent is a
  `duplicate-torrent` problem that links to the existing one. Retrying a
  creation that timed out is therefore safe.
- A duplicate request does not change the existing torrent, with one
  exception: if the existing torrent has no metadata yet and the request
  uploads a torrent file, the server uses that file's metadata and ends
  metadata retrieval. The response is still `duplicate-torrent`.
- A creation request may set `storage_mode` to `disk`; it defaults to
  `memory`. An uploaded torrent file is then checked as a change to disk
  storage is, before the torrent exists; a magnet URI is checked once its
  metadata arrives, as [Storage mode transitions](#storage-mode-transitions)
  describes.
- Input the engine cannot use is rejected before the torrent exists:
  invalid metainfo or magnet URIs are `validation-failed`; v2-only
  torrents, uploaded torrents in memory storage whose piece length exceeds
  cache capacity, and uploaded torrents in disk storage whose files the
  download directory cannot hold are `unsupported-torrent`; and too little
  free space for a torrent in disk storage is `insufficient-storage`.
- Torrent IDs are random, so they are not reused, including across restarts.
- `POST /api/v1/torrent-previews` reads a torrent file as creation does and
  answers what creating it would give, without creating it: a client can
  show its files, pick one, or learn from `links.torrent` that the library
  already has it. Input creation would reject is rejected the same way.
- On Android, preview and registration share one torrent file upload slot
  across both listeners. The server reserves it before reading the form
  and holds it until the preview or registration finishes. A concurrent
  upload returns `429 torrent-upload-busy`. The server discards the
  incoming frames within the same size and time limits so a client that
  finishes writing before it reads the response can retry the selected
  file. Magnet requests do not use this slot.

## Metadata retrieval

- Retrieval runs while the desired state is `started`. It has no deadline:
  a torrent without reachable peers stays in `retrieving_metadata`, and
  `peer_count` in its statistics shows why.
- Pausing stops retrieval and closes the torrent's peer connections.
  Starting resumes it.
- Metadata a peer sends that does not match the info hash is discarded, and
  retrieval continues with other peers; it does not fail the torrent.
- Retrieved metadata that matches the info hash but lists two files with the
  same path, or two files with the same file ID, fails the torrent with a
  `failure` detail naming the cause. Retrieval is not retried, because peers
  would send the same metadata again. An uploaded torrent file with such
  metadata is `validation-failed` instead.
- In memory storage, retrieved metadata whose piece length exceeds cache
  capacity fails the torrent with a `failure` detail naming the piece
  length and cache capacity. [ADR 5](adr/0005-storage.md) records why.
- Until metadata is available, the files collection, its members, and their
  content return `lifecycle-conflict` (409).
- When the server records retrieved metadata, it stores the torrent file the
  engine builds from the retrieved info dictionary and the magnet URI's
  trackers. A restart before then retrieves the metadata again.

## Desired state changes

A PATCH of the configuration can change the desired state. Before returning,
the server stores the configuration in the database for a persisted torrent
or in memory for a temporary torrent. The observed state follows when the
engine has applied the change.

- Setting the current value again changes nothing, and the configuration's
  ETag stays the same.
- **Pause** closes the torrent's peer connections, stops metadata retrieval,
  cancels the torrent's streams in progress, and releases its readers,
  including idle readers. Its verified pieces stay in the piece cache,
  unpinned, as the first candidates for eviction. Its partial pieces are
  discarded and their reservations released.
- **Start** reconnects to the swarm and resumes metadata retrieval if
  metadata is still unavailable.
- Content requests to a `paused` torrent return `lifecycle-conflict`.
  Metadata, files, and statistics remain readable.

## Failure

A torrent fails when the engine cannot continue it, for example when a
piece cannot be written to storage or when retrieved metadata is invalid, as
[Metadata retrieval](#metadata-retrieval) describes. A lack of reachable
peers never fails a torrent.

- The torrent's `observed_state` becomes `failed` and `failure.detail`
  contains the public error detail. TorrPlay cancels its streams and
  releases its readers. A fatal memory storage failure releases that
  torrent's cached pieces when the engine drops its storage.
- Content requests to a failed torrent return `lifecycle-conflict`.
- To retry a torrent that failed at runtime, set `desired_state` to `paused`
  and then `started`. Starting clears the failure and restarts the torrent
  from its metadata, or retrieves metadata again if it had none. A disk
  torrent can also recover through a successful move to memory.
- If the engine could not open a stored torrent, pausing and starting
  alone return `lifecycle-conflict`. Library edits still work. For a disk
  space refusal, [switch to memory](#storage-mode-transitions) or free
  disk space and restart the application.
- Deleting a failed torrent works as for any other torrent.

## Readers and streams

- Each content GET that returns a body creates a reader, or continues an
  idle reader for the same file. Each reader owns a readahead window and
  piece priorities. Memory readers also pin cache ranges. Of several idle
  readers for the file, the stream continues the one nearest to its first
  byte. HEAD and full GET requests for empty files never create readers
  or wake idle torrents.
- Response headers are sent without waiting for piece data. The stream then
  waits for each missing piece for at most the piece wait bound, 60 seconds
  by default, as [Settings](#settings) describes. A stream whose next piece
  does not arrive in time is canceled.
- When a stream ends or its client disconnects, the reader becomes an idle
  reader for at most the idle timeout, 30 seconds by default, so the player's
  next range request can continue it. An idle reader keeps its readahead
  window and any cache pins.
- At most 4 idle readers exist per torrent and 16 in total, by default. When
  a new idle reader would exceed either limit, the oldest idle reader in that
  scope is released first.
- No reader, active or idle, holds an engine stream or another bounded
  engine resource while it waits for a piece. Waiting readers therefore
  cannot block piece writes or exhaust the engine's capacity for concurrent
  streams; [ADR 2](adr/0002-engine-selection.md) records the engine patch
  this requires.
- When the piece cache needs room and finds no evictable piece, its bounded
  fallback may release the oldest idle readers before their idle timeout, as
  [ADR 5](adr/0005-storage.md) describes. This is a third release condition
  for idle readers, beside the idle timeout and the idle reader limits.
- A reader's pins and piece priorities are released when it is released,
  canceled, replaced, or its idle timeout expires.
- Active playback, the presence of any active or idle reader in any torrent,
  is a global condition. Reader changes update it immediately.
- Streams are canceled individually, as the API conventions describe for
  HTTP/1.1 and HTTP/2: a canceled stream never disturbs other requests on the
  same connection.

## Storage mode transitions

[ADR 9](adr/0009-disk-storage.md) decides how disk storage works. A torrent
in disk storage keeps its verified pieces in files below the download
directory, `downloads` in the data directory unless `--download-dir` or
`TORRPLAY_DOWNLOAD_DIR` names another. TorrPlay maps API paths to
platform-safe filenames below a directory named by the torrent ID.
TorrPlay owns these directories: others may read the files, but changing
them is unsupported.

- A PATCH of the configuration's `storage_mode` is checked first: a torrent
  whose files the download directory cannot hold, for example two files
  that differ only in case, is `unsupported-torrent`; too little free space
  for its files is `insufficient-storage`; and memory storage for pieces
  longer than cache capacity is `unsupported-torrent`. Nothing changes when
  a check fails.
- If disk space prevented the engine from opening a stored disk torrent,
  setting `storage_mode` to `memory` adds it directly from its stored
  torrent file. There is no live torrent to migrate. The request succeeds
  once both the configuration and effective mode are saved. A failed
  memory check or database write leaves the switch retryable. On a failed
  write, TorrPlay removes the new memory torrent. If removal fails, it
  attempts to pause the torrent and retries cleanup during the retention
  sweep or before another switch.
- For a live torrent the change is stored and answered at once. The
  transition runs afterward. The torrent resource's `storage_transition`
  names the target until the transition completes and `storage_mode`
  changes. Another change of `storage_mode` meanwhile is
  `lifecycle-conflict`; other configuration changes and deletion are
  allowed.
- Memory to disk copies the torrent's verified cache pieces into its
  files. Disk to memory seeds the cache with verified pieces in scheduler
  priority order, up to the configured readahead budget before subtracting
  memory preload pins. After the engine starts using memory storage, it
  attempts to delete the disk directory and resume bitfield before the
  application records the new mode. Pieces completed during the copy are
  downloaded again when read.
- Streams and readers, idle ones included, continue across a transition at
  their positions: reads wait, within the piece wait bound, while the
  engine adds the torrent again with the other storage. The torrent's peer
  connections close and peers reconnect.
- A staging error can leave the original torrent in place. If adding the
  replacement fails, TorrPlay tries to restore the previous mode and
  fails the torrent if that rollback also fails. For a reported
  transition failure, `storage_failure` names the target and cause until
  the next change of storage mode or a restart. TorrPlay attempts to
  revert the configured mode, with a new ETag on success. Staging or
  replacement-add failures during a move to disk trigger a cleanup
  attempt. See [ADR 9](adr/0009-disk-storage.md#transitions) for
  interruption and persistence errors.
- A torrent still retrieving metadata can be set to `disk`. TorrPlay
  records the mode immediately and checks disk storage when metadata
  arrives. The selected mode persists if those checks fail.
- Torrents in disk storage upload, as
  [ADR 3](adr/0003-peer-behavior-for-evicted-pieces.md) decides. Their pieces
  stay on disk, and their readers share a readahead budget per torrent.
- A runtime engine read, data write, or resume bitfield write failure
  fails a disk torrent. Pausing and then starting it runs a full check
  and marks missing or changed pieces for download. Its files stay
  through a failure.

## Background downloads

A background download fetches the pieces of a torrent that no reader needs,
so that the whole torrent is there for later playback.

- While background downloads are on, as they are by default
  ([Settings](#settings)), every started torrent in disk storage with
  metadata downloads the pieces it lacks in the background, after the
  pieces its readers need, until it holds the whole torrent; it then keeps
  uploading. Paused and failed torrents, and torrents still retrieving
  metadata, download nothing in the background. Torrents in memory storage
  never do, since the piece cache would evict what they fetch.
- All such torrents download at once, sharing peers and bandwidth, each in
  the order of its files. There is no queue across torrents, so a torrent
  without peers holds no other back.
- Active playback pauses every background download: from the moment any
  reader of any torrent exists, active or idle, in memory or disk storage,
  torrents request only the pieces readers need; requests already sent
  finish. When the last reader is released, background downloads resume at
  once.
- A transition to disk storage starts a torrent's background download, and
  one to memory storage ends it.

## Preloads

A preload fetches part of a file before playback starts, so the first
range requests a player sends find their pieces there. Preloads are
resources in the file's `preloads` collection, which the contract
describes. A preload ID is `prl_` and 128 random bits, issued as torrent
IDs are ([ADR 4](adr/0004-resource-identity.md)), and names its preload
only until the application restarts.

- A `POST` creates a preload of a started torrent's file and returns
  `201 Created` at once. An admitted preload can be returned as `ready`
  immediately if all its pieces are already verified and, in memory storage,
  the preload holds pins on them. A paused or failed torrent is a
  `lifecycle-conflict`, as is a torrent without metadata.
- Each preload representation includes a `torrent_statistics` snapshot
  with the connected peer count and download rate from the torrent's
  statistics. The rate covers transfers for the entire torrent, including
  other files and readers. Clients can use these fields while polling for
  progress. The torrent's `statistics` resource provides the full set of
  measurements. Ended preloads that remain readable include current values.
- Without `offset_bytes`, a preload covers the file's head and tail, where
  players read container headers and indexes: the last 4 MiB of the file,
  or its last piece if that is longer, and as much of its beginning as the
  rest of the preload's size allows. With `offset_bytes`, for playback that
  resumes there, it covers the file's first and last pieces and a window
  that starts an eighth of its length before the offset and fills the rest
  of the size. Its `ranges` list what it covers, in whole pieces, and a
  file no larger than the size is preloaded whole.
- A preload is at most 32 MiB. In memory storage it is also at most half of
  the readahead budget, the share of the budget that preloads may pin
  together.
- A preload is `queued`, `downloading`, `ready`, `expired`, or `failed`. A
  memory torrent's preload is `queued` while the pins of other preloads
  leave no room for its own in the preloads' share of the budget, and a
  preload that pins more than the share alone starts once no other preload
  pins anything. It is then `downloading` until it holds every piece of its
  ranges, and `ready` from then on. A disk torrent's preload never queues.
- The newest queued preload starts first, since a client switching files
  wants the one it asked for last. To fit, it reclaims older memory
  preloads: those whose files have a reader, whose own pins hold what they
  read, then the oldest. A preload is safe for 15 seconds from when it first
  became `ready`, so a client can start its player, unless its file has a
  reader; polling does not extend this. A `downloading` preload that was
  never `ready` has no such protection. If reclaiming all it may would not
  make room, it reclaims nothing and waits. Older queued preloads wait
  behind the newest and take only room that is free. Reclaiming releases a
  preload's pins and piece priorities and fails it with a `failure` that says
  so; its cached pieces stay until ordinary eviction.
- A preload's pieces have the piece priority of preloads: on a torrent
  without readers, above everything; with readers, below each reader's
  current piece and level with its next piece, ahead of the rest of its
  window; and always above background downloads. Several peers may fetch
  them at once, as they do a reader's current and next pieces. Preloads do
  not pause for active playback, and a preload is not a reader, so it neither
  pauses background downloads nor counts in the reader counts. Where a
  reader's range and a preload's overlap, the higher priority applies.
- In memory storage, a `downloading` or `ready` preload pins the pieces of
  its ranges; readers share what preload pins leave of the readahead
  budget. In disk storage, a preload pins nothing; its pieces stay in the
  torrent's files.
- A preload's `completed_bytes` counts the data received, chunk by chunk,
  so it moves within a large piece, and falls again if a piece fails its
  hash check. A preload is `ready` only once all its pieces pass.
- A preload expires at its `expires_at`, `expires_in_seconds` after its
  creation: 120 seconds by default, from 10 to 3600. Expiry is the end of a
  preload that nothing else ends, whether or not its file was read; to keep
  its pieces longer, a client creates another preload.
- A preload fails, with a `failure` that says why, when its torrent is
  paused or fails, when no data of its ranges arrives within the piece
  wait bound while it is downloading, when a newer preload reclaims it, or
  when the piece cache's bounded fallback needs its pins. When no idle
  reader can be released, the fallback ends the newest preload that pins
  cache pieces, one at a time, as [ADR 5](adr/0005-storage.md#bounded-fallback)
  describes.
- `DELETE` cancels a preload: it is removed at once, and later requests for
  it are `not-found`. Expiry, failure, and cancellation release the
  preload's pins and piece priorities at once.
- An expired or failed preload stays in its collection, with `ended_at`
  set, for 5 minutes, so clients can read how it ended, and is then
  removed; a file lists at most 16 preloads, so its oldest ended ones may
  go sooner. At most 4 preloads of one file and 16 in total may be queued,
  downloading, or ready at once; creating another is
  `too-many-preloads`, a `409 Conflict`.
- A storage mode transition keeps a torrent's preloads. A transition to
  memory storage copies the pieces of `ready` and `downloading` preloads
  into the cache with the pieces readers need first, as far as the budget
  allows, and a preload with no room returns to `queued`. Deleting a torrent
  deletes its preloads. Preloads are not stored, so a restart ends them,
  and their links are `not-found` afterward.

## Cache behavior

- Verified pieces count toward cache usage in every torrent state. A
  partial piece can remain resident only while its torrent is started.
  Pausing, failure, and deletion discard partial pieces and end their
  reservations. Buffers kept for reuse or detached for teardown stay
  charged until freed.
- Unpinned pieces of paused and failed torrents are evicted before unpinned
  pieces of started torrents.
- Torrents in memory storage do not upload, as
  [ADR 3](adr/0003-peer-behavior-for-evicted-pieces.md) decides. Their upload
  rate is zero. Bytes uploaded while on disk still count after a switch to
  memory, including across idle release and reactivation. Between streams
  memory torrents may shed peers and reconnect when the next stream starts.

## Deletion

- `DELETE` unregisters the torrent and returns `204 No Content` once the
  deletion is stored. From then on the torrent and all its subresources
  return `not-found`, including a repeated `DELETE` and after a restart,
  until a [backup](#backup-and-restore) that holds it is restored.
- Streams in progress are canceled, readers released, metadata retrieval
  stopped, and peer connections closed.
- Partial and verified pieces are removed from the torrent's cache slots
  without counting as evictions. Pending allocations are released at once.
  `/api/v1/cache/statistics` reflects the remaining charges for buffers kept
  for reuse or awaiting background teardown.
- After storing the deletion of a disk torrent or one transitioning to or
  from disk storage, TorrPlay attempts to remove its directory and resume
  bitfield. The startup sweep retries cleanup. A successful move to
  memory storage also attempts this cleanup.
- Creating a torrent with the same info hash afterward creates a new torrent
  with a new ID.

### Recovering a deleted torrent

A client that keeps torrent and file IDs can recover when one stops
existing, whether someone deleted it or a temporary torrent expired. The
server keeps nothing of a deleted torrent; the client keeps what it needs.

1. While the torrent exists, the client saves its torrent file from
   `GET /api/v1/torrents/{torrent_id}/metainfo`, once metadata is
   available, or else the magnet URI it created the torrent from. The file
   may carry a private tracker's passkey, so the client stores it as a
   secret.
2. When the torrent answers `not-found`, the client creates it again from
   that file or URI, with the retention it had, since creation defaults to
   `persisted`. The answer is `201` with the new torrent, or a
   `duplicate-torrent` problem whose `torrent` member links to one created
   meanwhile; either gives the torrent's new ID.
3. File IDs derive from the metadata, so the file IDs the client kept name
   the same files. The client reads the file and follows its links, rather
   than rebuilding a URL it saved.

A torrent file gives the metadata at once; a magnet URI makes the new
torrent retrieve it from peers first, so its files are `lifecycle-conflict`
until then. A URL saved in an external player, such as a player's history,
cannot recover this way: the application that launched the player does.

## Retention

A temporary torrent streams through the usual content URLs. After it goes
idle, grace can keep those URLs available for another playback request.
Create one with `retention: temporary`. Torrents are persisted by default.

- Temporary torrent data lives in memory. A restart forgets the torrent,
  and its URLs answer `not-found`. To recognize retries after re-addition,
  the database keeps its info hash and a random registration identifier
  even without playback, including when the engine refuses the add.
  The temporary progress retention period for this identifier starts
  when cleanup first observes the torrent absent. Promotion keeps it
  with the persisted torrent.
- It is left out of the torrents listing unless `retention` asks for
  temporary or any torrents, and the facets and listing version count the
  torrents the filter holds. The DLNA media server never shows it. Reading
  it by its ID, its files, and its statistics work as for any torrent.
- Clients can supply library members on creation or through the configuration
  and upload a poster of up to 1 MiB. Both stay in memory and are discarded
  with the torrent. Creating it in disk storage is `422 validation-failed`.
  Switching to disk while it remains temporary is `409 lifecycle-conflict`.
- Its files take progress like any torrent's, kept by the torrent's info
  hash and the file's ID rather than its torrent ID, so the progress
  outlives it: adding the same torrent again, temporary, finds the
  progress again. Each file's progress is deleted
  `temporary_torrent_progress_retention_seconds` after it was last saved, and the
  application looks for such progress every 10 seconds. Expiration also
  invalidates any current checkpoint and advances the progress
  revision. Up next and the DLNA media server leave temporary torrents
  out, and the device profile
  infers nothing for them. Background downloads, which apply to disk
  storage, never fetch its pieces.
- After `temporary_torrent_idle_timeout_seconds` without a stream, a healthy
  torrent with metadata enters grace. Idle time counts from the latest stream
  end, preload creation, or torrent creation. The application pauses the
  registration, releases its readers and preloads, and verifies that the
  cache and engine no longer hold its pieces. If the check fails or grace is
  disabled, the application uses ordinary removal and tracks cleanup through
  settlement.
- In grace, the same ID, file URLs, poster, and metadata remain available.
  The torrent reports `in_grace`. Its statistics show no readers, peers,
  transfer rate, or pieces, and retain the cumulative download count.
  A valid content GET or explicit preload request can resume it in place.
  HEAD, conditional hits, and requests rejected before a resume attempt
  leave it in grace. If the application cannot confirm a safe resume, it uses
  ordinary removal. Pause and Resume update the desired state. Playback
  requires `desired_state: started`.
- The retention sweep runs on a 10-second interval and removes a grace
  record on the first sweep that claims it at or after its deadline. The
  grace duration comes from `temporary_torrent_grace_seconds` when the pause
  starts. It defaults to 1,800 seconds and accepts 0 to 86,400.
  Zero selects ordinary idle removal. Setting changes affect future periods.
- The temporary limit counts active and grace records, pending additions,
  and unconfirmed temporary cleanup. Additions evict the oldest eligible
  grace records first, then the longest idle torrents. An addition that
  cannot reserve enough victims returns `409 too-many-temporary-torrents`.
  Unconfirmed cleanup blocks addition of the same info hash.
- A configuration change to `retention: persisted` keeps the torrent: it is
  stored with its source, ID, configuration, and poster before the response, as
  [Persistence](#persistence) describes, and from then on it is an ordinary
  persisted torrent. Its files' progress becomes ordinary progress in the
  same write. A failed write leaves it temporary. A persisted
  torrent cannot become temporary; `retention: temporary` for one is
  `422 validation-failed`.
- A creation with the info hash of an existing torrent, temporary or
  persisted, is `409 duplicate-torrent`, as for any torrent.

## Engine availability

- At startup the API listener opens before the engine is ready and before
  stored torrents are restored, as [Restarts](#restarts) describes. Until
  both are done, `/readyz` returns `503`, and operations that read or change
  engine state return `engine-unavailable`, with `Retry-After` when a retry
  time is known.
- While stored torrents are restored, the torrents are not all known yet,
  so every operation under `/api/v1/torrents` and `/api/v1/profiles`, whose
  progress and up next refer to torrents, returns `engine-unavailable`, as
  do torrent previews, the application statistics, settings changes, and
  playback tokens for one torrent. The entry point, the API catalog, the
  OpenAPI document and its reference, the cache statistics, the system
  resource, metrics, log records, settings reads, the password, access
  tokens, playback tokens for every torrent, and the backup download are
  served.
- While the engine is unavailable after the torrents are restored,
  operations answered from the application's own records are served:
  torrents, their files, configurations other than lifecycle changes,
  posters, metainfo, viewings other than their creation, profiles with
  their progress and up next, and the backup download.
- If the engine stops unexpectedly, the same rules apply until it is ready
  again, and torrents it cannot resume become `failed`.

## Shutdown

On a termination signal the application shuts down in this order, and
forces exit if it has not finished after 30 seconds:

1. `/readyz` returns `503`. The listener keeps accepting connections, so
   clients see that status rather than a refused connection.
2. Requests that change state or start streams return `engine-unavailable`,
   including reading a viewing, which can release a temporary torrent;
   other reads, torrent statistics among them, are still served.
3. Streams in progress may finish during the drain period, 10 seconds by
   default; streams still running afterward are canceled.
4. The listener closes, idle readers are released, and metadata retrieval
   is canceled.
5. Connections get 2 seconds to finish, and longer while a request handler is
   running, so work under way completes, up to 25 seconds after the signal. Those
   still open afterward are closed and logged with their peers' addresses, since
   a peer that sent part of a request or stopped reading may never let one finish.
6. The engine closes its peer connections and stops.
7. The store records the clean shutdown, and the process exits.

A second termination signal skips the rest of the drain period and leaves
running handlers only those 2 seconds, since one may be waiting for a peer that
has stalled. Connections with no handler running close at once, and the later
steps still run. A termination signal that arrives after startup has already failed, or in the
desktop application after its window has closed, does the same.

## Library

A torrent's configuration also holds its library members: `title`, `kind`,
`year`, `imdb_id`, `description`, `categories`, and `genres`. They are set
at creation or by a merge patch, need no engine, and can change in any
lifecycle state, including during metadata retrieval, a transition, or a
failure. Each change gives the configuration a new ETag, and the torrent
resource shows the new values with a new state ETag.

- Text is normalized when it is written, and what the server stores and
  returns is the normalized text:
  - A title, category, or genre is put in Unicode Normalization Form C, its
    surrounding whitespace is removed, and each run of whitespace inside it,
    tabs and line breaks included, becomes one space. It must then have 1
    to 1024 characters for a title or 1 to 128 for a category or genre, and
    no control character. Characters are Unicode scalar values.
  - A description is put in Normalization Form C, each CR LF or lone CR
    becomes LF, and its surrounding whitespace is removed. It must then have
    1 to 4096 characters, with no control character other than LF and tab.
  - Text that is empty after normalization is `validation-failed`; `null`
    clears a member instead.
- `categories` and `genres` are lists of at most 16 entries, each normalized
  as above. Entries equal after normalization are `validation-failed`,
  naming the later one, rather than merged, so the stored list is the one
  sent. Order is kept. Matching, in filters and in the adapters, compares
  normalized text exactly, case included; a slash is an ordinary character
  and makes no hierarchy.
- Android repeats global counts on every page. Both listeners share a
  1 MiB budget for distinct category and genre names across persisted
  and temporary torrents. Count each name once per field, using its
  UTF-8 JSON string size plus 64 bytes. This leaves room for at least
  one torrent in an 8 MiB listing. A change that exceeds the budget
  returns `422 library-label-limit-exceeded` before evicting a temporary
  torrent or changing playback. An oversized replacement library returns
  `500 backup-capacity-exceeded` before restore commits.
- `year` is an integer from 1800 to 2200, or `null`.
- `imdb_id` is an IMDb title ID, `tt` and 7 to 10 digits, such as
  `tt0133093`, or `null`. It links the torrent to that title where catalogs
  key titles by it, as the [Stremio addon](stremio.md) does with Cinemeta.
  Several torrents may have the same one.
- A configured `kind` is `movie`, `series`, or `other`. While it is `null`
  the torrent resource reports the kind inferred from the metadata's files,
  and `null` until metadata is available:
  - A file is a video file if it is served with a `video/` media type, by
    its name's extension.
  - The torrent is a `series` if the name of a video file, its last path
    component, has an episode pattern; a `movie` if it has another video
    file; and `other` otherwise.
  - Episode patterns ignore case and must not be part of a longer word or
    number: `S` with 1 or 2 digits, `E`, and 1 to 3 digits, as in `S01E02`;
    1 or 2 digits, `x`, and 2 or 3 digits, as in `1x02`; and `episode`, an
    optional space, dot, underscore, or hyphen, and 1 to 4 digits, as in
    `episode 2`.
  - Each file, and each file a preview lists, reports as `episode` the
    season and episode its name's first episode pattern numbers, a pattern
    without a season numbering season 1, or `null` without one. Up next
    orders a series' episodes by them.
- The torrents collection filters by `category`, `uncategorized`, `genre`,
  the reported `kind`, and `info_hash`, as the contract describes. Filter
  values are normalized like the members they match; one that is invalid
  after normalization is `malformed-request`. The response's facets and
  listing version are described under [Search](#search).

A torrent may also have a poster: an image at `/poster`, outside the
configuration.

- `PUT` stores an AVIF, GIF, JPEG, PNG, or WebP image of at most 1 MiB,
  whose bytes must begin with the signature of the type its `Content-Type`
  names. It answers `201` with `Location` when the torrent had no poster and
  `204` when it replaces one, both with the poster's ETag, a digest of its
  bytes. Send `If-None-Match: *` to upload only when the torrent has no
  poster. If another upload already supplied one, the conditional request
  returns `412 precondition-failed`. The server never fetches an image from
  a URL.
- `GET` serves the image as uploaded, with `X-Content-Type-Options: nosniff`
  and `Content-Security-Policy: sandbox`, and `DELETE` removes it; without a
  poster both are `not-found`. The torrent resource's `poster` gives its
  media type, size, and upload time, or `null`.
- A poster needs no engine and no metadata. Changing it changes the torrent's
  state ETag but not the configuration's. Deleting the torrent deletes its
  poster.

## Search

The torrents collection's `search` parameter matches free text against
each torrent's title and name. REST, Stremio catalogs, and DLNA title
searches share one matcher, and `fixtures/search-cases.json` holds
language-neutral cases that every implementation of it, the client's
included, must pass.

- Text is split into words: it is case-folded in full, so `Straße` reads
  `strasse`, decomposed into compatibility forms without diacritics, and
  split at every character that is neither a letter nor a decimal digit,
  except apostrophes, which are dropped, so `Llama's` reads `llamas` and
  `Sintel.2010.1080p` reads `sintel 2010 1080p`.
- Every word of the search must match a word of the torrent's title and
  name together. A word matches as a whole word, as the start of a word, or
  inside the words; with `fuzzy=true`, a word of at least five characters
  without digits may also match a word one edit away, or two for words over
  eight characters, counting insertions, deletions, substitutions, and
  swaps of adjacent characters.
- A search without words, such as `-`, matches torrents whose title or name
  contains each of its whitespace-separated parts as folded text. A search
  of whitespace alone is no search.
- Matches are ranked: fewer typo matches first, then the higher sum of each
  word's quality, where a whole word counts 4, a word start 3, a match
  inside words 2, and a typo match 1. Equal matches keep the collection's
  order, newest first with the ID as the tie-breaker, so pages are
  deterministic. A cursor holds the rank, so it works only with its search;
  a torrent whose title changes between pages may repeat or be skipped.
- `total_count` counts the torrents matching every filter and the search,
  across pages.

Every page of the collection carries facets for global navigation:

- They describe the torrents matching the request's `retention`, `observed_state`,
  `kind`, and `info_hash` filters, ignoring its search and its `category`,
  `uncategorized`, and `genre` filters, so the menus those filters come from
  keep every choice while one is selected.
- `facets.total_count` counts those torrents. `facets.uncategorized_count`
  counts those without categories. Each category and genre has a
  `torrent_count`. A torrent counts once in each of its categories and
  genres. Both lists are ordered by name in Unicode code point order.
- `facets.listing_version` is a digest of those torrents' representations in
  creation order, so it changes when one is added or removed or its
  representation changes, observed state and poster included. A client
  holding the full listing compares it with the version of a filtered or
  searched page to know whether to fetch the listing again.
- The page's ETag digests the version and every query parameter, and a
  matching `If-None-Match` receives `304 Not Modified` without a body.

## Profiles and progress

A profile is a person's viewing identity, like a streaming service's "Who
is watching?". Progress and up next belong to a profile; torrents, files,
and the library are the same for every profile. Authentication decides
who may use the application, not who is watching: every access token may
use every profile.

- At startup the application creates a person profile named `Default` if
  no person profile is stored, so a client that never chooses a profile
  still works.
- It also creates the device profile if none is stored: one profile, of
  kind `device`, for the progress it infers from clients that report none.
  It is named `Devices`, or `Devices 2` and so on if a person profile
  already has that name, and keeps its ID across restarts. Renaming or
  deleting it is `lifecycle-conflict`, and so is a client's `PUT` of its
  progress; clearing its progress and dismissing its up next entries work
  as in any profile. Clients should not offer it as the profile someone
  watches as.
- A name is normalized as a category is, to 1 to 64 characters, and is
  unique among profiles after normalization, case included; another
  profile's name is `duplicate-profile`. The application keeps at most 32
  person profiles, so a 33rd is `too-many-profiles`, and deleting the last
  one is `lifecycle-conflict`. The device profile does not count.
- A profile's ETag digests its representation, avatar included, and a
  `PATCH` must carry it in `If-Match`. Its avatar follows the rules of a
  torrent's poster. Deleting a profile deletes its avatar, progress, and
  dismissals.

A file's progress is a profile's playback position in it, as the player
reports it in seconds, with the file's duration and a viewed mark.

- A `PUT` replaces it. The last write wins when the player supplies no
  precondition. A player can send the ETag from a progress read as
  `If-Match`, or send `If-None-Match: *` to create progress only if none
  exists. The server checks the condition with the write and returns
  `precondition-failed` if it fails. Positions and durations are rounded
  to the millisecond, and a position past the duration is
  `validation-failed`.
- For a person profile, read the file progress URL plus `/snapshot` to
  resume from a position and revision together. A known file with no
  progress has a revision and null progress. Send `expected_revision`,
  a fresh `checkpoint_id` and the `progress` update to the ordinary file
  progress `PUT`. Omit HTTP conditions on checkpoints. Use the returned
  revision for the next distinct save.
- Retry a lost reply with the same checkpoint. While it remains current,
  the server confirms it without refreshing retention. A competing save,
  clear or expiration causes `409 stale-progress-save`. Stop saving for
  that watch. Retry a `409 lifecycle-conflict` after torrent registration
  finishes and metadata is available. Snapshot reads, saves and clears
  cannot race a registration for the same info hash. A separate persisted
  torrent with that hash also returns `409 lifecycle-conflict` if the
  checkpoint or its expected revision is still current on the retained
  temporary registration.
  Keep the checkpoint for temporary re-addition.
  See [ADR 21](adr/0021-playback-checkpoints.md) for
  recovery across restarts, temporary re-addition and promotion.
- When the Android app saves a temporary torrent to the library, the
  WebView keeps up to 64 pending updates to native checkpoint identities.
  It retries at most eight at once, in order for each info hash. Saving
  the torrent succeeds independently. If the queue fills or the WebView
  cannot store it, the native journal blocks conflicting registrations
  from taking over temporary checkpoints. Playback remains available
  without saving. A recovery check can restore trust in an empty queue
  once the journal is empty and no temporary writer remains.
- A file is in progress while its position is at least 1% of its
  duration. Reaching 90% marks it viewed and resets its position to 0, and
  so does marking a file viewed that was not. A viewed file keeps the
  positions saved for it, so it can be watched again; `viewed: false`
  clears the mark. `viewed_at` is when the file last became viewed.
- Progress needs the file's ID, so its operations are `lifecycle-conflict`
  until metadata is available. It needs no engine, so it works while a
  torrent is paused or failed. It changes neither the torrent's
  representation nor the listing version.
- Deleting a persisted torrent, or the profile, deletes its progress; a
  temporary torrent's progress outlives it, as [Retention](#retention)
  describes.

The application infers the progress of files that DLNA media renderers
stream, which report none, and saves it in the device profile:

- A *viewing* of a file is its media server streams with gaps shorter than
  2 minutes. The file's seek index, read once through the engine when the
  file is first streamed, as [ADR 10](adr/0010-media-seek-index.md)
  decides, maps byte offsets to playback times; a file without one, of
  another container or without an index, infers nothing.
- The viewing's latest stream that starts inside the file's media data and
  has delivered at least 2 MiB stands for playback; shorter streams, and
  those of headers and indexes, are the renderer probing the file. The
  position is that stream's start time plus the lesser of the time since it
  started and the media time it delivered, since playback runs no faster
  than real time and no further than what arrived.
- Every 5 seconds, a position that changed is saved, at most every 15
  seconds, under the rules above, so 1% puts the file in progress and 90%
  marks it viewed, after which the viewing saves nothing more. When the
  viewing ends, its last position is saved 10 seconds earlier, unless it
  reached 90%, so resuming never skips what was not seen.
- Clearing the file's progress in the device profile ends its viewing
  without saving, until the renderer streams the file again. `HEAD`, the
  native content operation, and temporary torrents infer nothing for the
  device profile.

Title progress is a profile's progress of a title or episode in an
external catalog, named by its title key, for clients that show progress
on catalog cards, such as a TMDB-keyed media catalog:

- An ordinary `PUT` replaces title progress. The last write wins. The
  same thresholds apply as for file progress. A title is in progress
  from 1%. Reaching 90% or marking a previously unviewed title viewed
  resets its position. The device profile's title progress may only be
  cleared.
- A `PUT` may name the file that played, which must exist at the time
  of the save. The progress keeps that reference when the torrent is
  deleted, and links to the file and its content only while it exists.
  Deleting a torrent changes no title progress.
- Keys of different catalogs are different titles: a client uses one
  catalog's keys. A series' episodes share a prefix, such as
  `tmdb-tv-1399-`, which the listing filters by.
- A profile keeps at most 10,000 titles' progress. Saving a new one past
  that removes the one saved longest ago.

To save a person profile's estimated position without overwriting newer
progress, GET
`/api/v1/profiles/{profile_id}/title-progress/{title_key}/estimates/{info_hash}/{file_id}`
before playback and before reading any separate progress used to choose
the starting position. Its ETag covers title and selected file progress,
including when either is absent. POST the estimate to the same URI with
that ETag in `If-Match`. The server checks the guard with the write,
which changes only title progress. Creation returns `201` with the
title-progress URI in `Location`, and updating returns `200`. Both
return a new estimate ETag for the next save.

Writing either progress record or clearing it through its progress
endpoint invalidates the ETag. Temporary file-progress expiration and
title-progress eviction also invalidate it, as do a restart, a backup
restore, or the server discarding the observation. A stale ETag gets
`412 precondition-failed`. On that failure, discard the estimate and
reread progress before estimating again.

Removing the torrent leaves the ETag valid, including when removal
deletes the persisted torrent's file progress. If the torrent or
selected file is unavailable when the estimate is saved, the title is
saved without a file reference.

Up next lists what a profile can resume or watch next, by video files,
those served with a `video/` media type:

- A series, a torrent whose reported kind is `series`, has at most one
  entry, from its video file with the most recently saved progress. While
  that file is in progress, the entry resumes it. Once it is viewed, the
  entry is the next episode that is not viewed, with the reason
  `next_episode`; episodes are ordered by season and episode number from
  their names' episode patterns, a pattern without a season counting as
  season 1, with metadata order breaking ties and files without a pattern
  following in metadata order. Without a next episode, or while the file is
  neither in progress nor viewed, the series has no entry.
- Any other torrent has one entry for each video file in progress.
- Entries are ordered by the time of the progress that put them there,
  most recent first, with the entry ID as the tie-breaker. An entry's ID
  stays the same for its series, or for its file, so a dismissal can name
  it.
- Dismissing an entry, with `DELETE`, hides it, durably, until progress is
  saved again for one of the files that put it there. Saved progress is
  kept. Viewed files leave up next by the rules above; entries never expire
  otherwise.
- Each entry embeds its torrent's and file's current representations and
  the file's progress, and the page's ETag digests the page.

## Viewings

[Android external playback](adr/0020-android-delivery.md#external-playback)
does not create a viewing or save progress. An application that needs
estimated progress from a player can create a viewing of the file and
give the player the viewing's content link, the content URL with
`viewing_id`. The player needs no knowledge of viewings:

1. `POST .../files/{file_id}/viewings` answers `201` with the viewing, its
   ID in `Location` and `id`, and its `content` link.
2. The application launches the player with that link and keeps the ID, in
   its own storage when the system may stop it while the player runs.
3. When the player exits, the application reads the viewing and saves the
   progress it chooses, such as a person profile's progress of the file,
   then may delete the viewing. A lost ID cannot be found again; viewings
   are not listed.

A viewing estimates as the device profile's viewings do:

- Each `GET` of the content link with its `viewing_id` is one of the
  viewing's streams, if the file is served with an `audio/` or `video/`
  media type. `HEAD` and other content requests are not. A `viewing_id`
  that names no viewing of the file, or an expired one, is `404`. Once
  a request claims a valid viewing, the expiry sweep keeps it while the
  application opens its reader.
- The position is the latest playing stream's start time plus the lesser
  of the time since it started, until it ended, and the media time it
  delivered, through the file's seek index. It is never backed off, and
  saves nothing. It and the duration are `null` until the index is read,
  and stay `null` for a file without one or before anything plays.
- Viewings of temporary torrents estimate too.

Viewings are kept in memory:

- A viewing expires 24 hours after its last stream ended, or 24 hours
  after creation if it has never streamed. At the limit of 256 viewings,
  creation replaces the oldest idle viewing that has no open stream or
  pending stream admission. If all slots are in use, creation returns
  `503 engine-unavailable`.
- When its torrent is removed, a viewing that streamed keeps its final
  estimate and original expiry. Its viewing URL still serves the estimate,
  and the content URL stops serving media. If removal ends an active
  viewing, the expiry counts from removal. A viewing that never streamed
  is removed with its torrent. Restart, backup restore, or explicit
  viewing deletion discards the viewing. Deleting a viewing leaves any
  already-open content streams running.
- Viewings do not delay temporary torrent idle transitions or expiry.
  Creating a viewing needs the engine. Reading and deleting one work when
  the engine is unavailable, except during shutdown.

## Authentication

Authentication is off until a password is set. While it is off, anyone on
a local network may use every operation, credentials are ignored, and
content URLs need no token; other clients are refused, as
[Listening](#listening) describes. There is one password and no user names:
the application serves one household, whose people are profiles.

- `PUT /api/v1/password` sets the password, `201` with `Location`, which
  turns authentication on. While it is off, a client on a local network
  may set it, as it may use every operation. Changing a password that is
  set needs an access token, as every request then does, and
  `current_password`; a wrong one is `invalid-credentials`, and
  `current_password` is `validation-failed` when missing while a password
  is set or present while none is. A change keeps access tokens unless
  `revoke_access_tokens` is true.
- A password has 8 to 256 characters after NFC normalization. It is stored
  only as an Argon2id hash in PHC format, with 19 MiB of memory, 2 passes,
  and 1 lane, and no response or log holds it.
- `DELETE /api/v1/password` turns authentication off and revokes every
  access token and playback token, so none works if a password is set
  again.
- A forgotten password is reset on the command line while the application
  is stopped, since it holds the database's lock: `torrplay password set`
  reads a new password from the first line of standard input, and
  `torrplay password remove` removes it as `DELETE` does.

An access token is a client's credential, created by signing in with the
password: `POST /api/v1/access-tokens` with a name, such as the device's,
a scope, and an optional lifetime.

- The response is `201` with `Location` and the only copy of the secret:
  `tpa_` and 256 random bits in lowercase base32. The database keeps its
  SHA-256 digest, and the token's ID, `atk_`, is not secret.
- The `api` scope allows every operation. The `playback` scope allows only
  the playback operations: `GET` and `HEAD` of a file's content and of a
  torrent's poster, for a television or a player that keeps one URL, and
  the [Stremio addon](stremio.md)'s resources.
- The `metrics` scope allows only reading `/metrics`, the system
  resource, and the application's and the piece cache's statistics, for a
  monitoring scraper. Like an `api` token, it is refused in a URL
  ([observability](observability.md#access)).
- A token lasts from one hour to a year, or until it is revoked. An
  expired token is refused as an unknown one, is neither listed nor read,
  and is deleted at the next startup or token creation. The application
  keeps at most 64 tokens, so a 65th is `too-many-access-tokens`.
- `last_used_at` is updated by each request that carries the token and
  stored at most once an hour, so after a restart it may be up to an hour
  old.
- `DELETE` revokes a token at once, with the playback tokens it issued; a
  client may revoke its own to sign out. While authentication is off,
  signing in is `lifecycle-conflict`, and no tokens exist.

While a password is set, every request needs a credential except the entry
point, the API catalog, the OpenAPI document, the API reference, signing
in, `/livez`, and `/readyz`.

- A request sends an access token as `Authorization: Bearer`
  ([RFC 6750](https://www.rfc-editor.org/rfc/rfc6750.html)). Playback
  operations also take the `token` query parameter, for URLs that cannot
  carry a header, with a playback token or a `playback` access token; an
  `api` token in a URL is refused, so it stays out of history and proxy
  logs. The header is used when both are present, except on the
  [Stremio addon](stremio.md)'s routes, whose path carries the token it
  was installed with, which is used instead.
- A request without a credential, or with an unknown, expired, or revoked
  one, is `401 authentication-required` with
  `WWW-Authenticate: Bearer realm="TorrPlay"`, which adds
  `error="invalid_token"` when a credential was sent.
- A credential whose scope does not allow the operation, or a playback
  token of another torrent, is `403 insufficient-scope`, with
  `error="insufficient_scope"`.

A playback token, from `POST /api/v1/playback-tokens`, lets a media
element or an external player stream without an access token.

- Only an `api` access token may issue one, `200` since nothing is stored.
  It allows the playback operations of one torrent, or of every torrent
  when `torrent_id` is null, for 1 minute to 30 days, 1 day by default.
  An unknown `torrent_id` is `validation-failed`. While authentication is
  off content URLs need no token, so none is issued and this is `204`.
- The token is `tpp_` and, in lowercase base32, a version, the issuing
  access token's ID, the expiry to the second, the torrent's ID if any,
  and a 128-bit HMAC-SHA-256 tag under a key the database keeps. It is
  valid until it expires, until its access token is revoked or expires, or
  until the password is removed, which replaces the key.

Wrong passwords are limited so they cannot be guessed quickly.

- Signing in and changing the password share one limit: after 5
  consecutive wrong passwords, the next is checked only after 1 second,
  and each further failure doubles the wait, up to 60 seconds. An attempt
  during the wait is `429 too-many-attempts` with `Retry-After`, and a
  correct password ends the wait. The limit is in memory, so a restart
  resets it.
- One password is hashed at a time, so concurrent attempts cannot exhaust
  memory.

Every request but `/livez` and `/readyz` names an allowed host in `Host`,
or `:authority` over HTTP/2, so a web page cannot reach the API through
DNS rebinding, a name the page's server controls that it points at the
application. That holds whether or not authentication is on.

- IP literals, `localhost`, and names under `.localhost` or `.local` are
  allowed by default. At startup, repeatable `--allowed-host` options add to
  the comma-separated `TORRPLAY_ALLOWED_HOSTS` list. An entry can be an exact
  name such as `torrplay` or a suffix wildcard such as `*.home.arpa`. A
  wildcard matches names below the suffix. The zone apex needs its own exact
  entry. Only use wildcards for DNS zones you control.
- Matching ignores case, the port, and one trailing dot. An unlisted name
  receives `421 misdirected-request`. A request without `Host` or `:authority`
  is not refused.
- A reverse proxy can provide TLS. Allow the hostname it passes to TorrPlay.
- Logs never record credentials: requests are logged without their
  queries, and `Authorization` is never logged.

### Listening

Android keeps native administration on a private loopback listener.
The [optional LAN listener](adr/0024-android-lan-server-mode.md) serves
the web client, API, backup and restore, and optional DLNA. Opening the
store preserves the DLNA preference. Detaching the activity cancels
local picker transfers and built-in grants while LAN clients and valid
external player grants continue.
Restoring a backup still disables DLNA. Each new foreground session
requires fresh local approval for LAN access, even in the same process.
Permission withdrawal, loss of the approved binding or HTTP listener
failure revokes that approval immediately. A temporary system block alone
allows resumption after revalidation within the same approved session.
A suspended approval belongs to one foreground session. A delayed save
can persist the choice, but only the matching staged listener can open
for requests. Register its address for discovery before accepting the
first HTTP request. Multicast startup can finish independently.

Before reopening transfers, wait for the previous listener's readers,
preloads and discovery tasks to finish. Cancel pending and active seek
index reads when their last requester retires. A local viewing or another
active listener can keep a shared read alive.
The credential and local network rules below apply to the Android LAN
API. The private and LAN listeners have separate write limits. Only
authorized requests to a matching method compete for write capacity.
A pending preload stays tied to its connection. Other admitted writes
can finish after disconnect. Nested request tasks inherit the original
listener owner and request ID. Route registration determines whether a
write survives disconnection.

Both Android listeners share one archive transfer slot. A second transfer
that cannot obtain it within the body timeout receives `503`. Android
selects a ZIP limit of 12, 24, 48 or 96 MiB from memory and free storage.
Both listeners report the ceiling in `TorrPlay-Backup-Limit-Bytes` on
`413`, including for chunked uploads. The private listener also reports
the capacity reason. Size and count errors can include the maximum and
the amount observed so far. A partial count is a lower bound. Inspection,
path, profile and structural complexity errors carry a reason code only.

The selected ZIP ceiling applies even when the current library fails its
capacity check. If no tier fits, refuse uploads up to 96 MiB with the
memory or storage error. Larger requests receive `413` with the absolute
96 MiB ceiling. To let the picker finish sending and read the error,
Android can drain a rejected upload up to that absolute ceiling within
the staging timeout. It stops writing as soon as the selected limit is
exceeded. These rules apply with and without `Content-Length`.

The Android LAN web client keeps unconfirmed playback checkpoints in
memory across page navigation within the app. Reopening the same file
retries the original checkpoint before saving newer samples. A queued
completion precedes a later seek or replay. A seek to zero during replay
replaces the earlier position. A media reset after the end of the file
does not start a replay. If the outcome remains
uncertain, the player warns that saving has stopped. A full reload or
closing the tab ends this recovery window.

Read [DLNA discovery status](adr/0024-android-lan-server-mode.md#cross-platform-dlna-status)
in `GET /api/v1/system` on every platform. On Android, failure to prepare
discovery before commit rejects the entire settings patch with `503`.
Device and service description requests arriving during the initial
SSDP sends wait for activation. A failed activation leaves those
routes unavailable. Once committed, the patch returns `200` and retains its values and ETag
even if the first announcement fails. Discovery then reports `failed`
while eligible. Android closes DLNA routes, cancels subscriptions,
callbacks and streams, and releases DLNA readers before retry. The HTTP
API stays available. Queued DLNA edits wait for the previous worker
without occupying the library write lane. An unrelated edit can proceed
and invalidate a queued edit's ETag. Restore excludes new discovery
attempts until the replacement settings are visible.
Runtime status changes alone leave the settings ETag unchanged.

On desktop and standalone servers, including Docker deployments, the
status remains `running` during a temporary address lookup
failure while the active announcer is retained. If sharing is enabled
but there is neither an active announcer nor an eligible address, the
status is `unavailable` with reason `no_eligible_ipv4`.

The standalone application listens on every interface by default, so phones,
televisions, and other computers on the local network reach it:

- The default is `[::]:8642`, dual-stack, accepting IPv4 clients as
  IPv4-mapped addresses. Where the system has no IPv6, it falls back to
  `0.0.0.0:8642` and logs why. `--listen` names another address, such as
  `127.0.0.1:8642` for this computer only; the `TORRPLAY_LISTEN`
  environment variable does the same where `--listen` is not given. An
  explicit `[::]` address is dual-stack too.
- While authentication is off, the operations that need a credential once
  a password is set answer only clients on a local network, and others
  `403 forbidden`, setting the password included, so no one beyond it can
  take the application over. A local network is loopback, RFC 1918 and
  link-local IPv4, unique-local and link-local IPv6, and the shared address
  space `100.64.0.0/10`, which carrier-grade NAT and overlay networks such
  as Tailscale use. The entry point, the API catalog, the OpenAPI
  document, the API reference, and the health checks answer everyone. Once
  a password is set, every client may connect and every request needs its
  credential.
- `GET /api/v1/system` lists the URLs other devices may reach the application
  at, read from the network interfaces on each request, for a client to offer
  in a link. It cannot know a reverse proxy's name.
- Behind a reverse proxy, the client's address is the proxy's, so a proxy
  on this computer makes every client local: set a password before
  exposing the application.
- At startup it logs whether authentication is off and to which clients
  the API answers.

## Persistence

The application keeps a database in its data directory, which must be on a
local filesystem, as [ADR 8](adr/0008-database.md) requires.

- For each persisted torrent it stores the ID, the v1 info hash, the creation
  time to the nanosecond, the configuration with the version its ETag derives
  from, the storage mode in effect, and the source: an uploaded torrent file's
  original bytes, or a magnet URI and, once metadata is recorded, the torrent
  file built from it. The configuration includes the library members, and a
  poster is stored with its bytes, media type, digest, and upload time.
  Profiles, their avatars, file and title progress, temporary torrents'
  progress, and dismissals are stored too, and are read at startup, except
  avatar images. So are the settings' explicitly set values, the DLNA
  device's UUID, the password's hash, the key that signs playback tokens,
  and the access tokens, by their secrets' digests.
- It records whether the application last shut down cleanly. A disk
  torrent's resume bitfield, the record of its verified pieces, lives in the
  download directory beside its files rather than in the database.
- For persisted torrents, creation, configuration changes, poster changes,
  recorded metadata, and deletion each use one database transaction.
  Promotion stores the temporary torrent and its poster in one transaction
  too. Each transaction commits before the response. Once the server begins
  applying a configuration change or poster write, it can finish even if
  the client disconnects.
- A write that fails is an `internal-error`, and nothing changes: the
  application's own records change only after the database's.
- Observed state, failures, statistics, readers, and the piece cache are not
  stored.

## Restarts

- At startup the application initializes an empty database or validates
  the existing one as described in [ADR 8](adr/0008-database.md#migrations).
  An incompatible schema stops startup. The application restores every
  stored torrent in creation order before `/readyz` reports ready.
- A restored torrent keeps its ID, creation time, configuration, and configuration ETag,
  and its file IDs follow from its metadata, so links and content URLs saved
  before the restart keep working. Listing order and cursors stay valid.
- TorrPlay validates stored metadata during restore. Started memory torrents
  with stored metadata and no pending storage change reconnect on demand.
  Started torrents without metadata begin retrieving it immediately.
  The piece cache starts empty, so memory torrents download content again.
- After a clean shutdown, an available resume bitfield can let a disk
  torrent skip a full check. The engine hashes a sample of the pieces
  claimed by the bitfield. If it finds a hash mismatch or cannot read a
  sampled piece, it runs a full check and marks invalid pieces as missing.
  After an unclean shutdown, existing disk torrents check their data in
  full before `/readyz` reports ready.
- The startup sweep attempts to remove entries named like torrent IDs
  that belong to neither disk torrents nor pending disk transitions.
  After restoration, TorrPlay retries storage transitions in the background
  for successfully restored torrents whose configured and stored modes
  still differ.
- Restarting clears previous failures. A persistent problem may surface
  during restore or, for a deferred torrent, when playback or a preload
  first needs the torrent.
- A stored torrent the engine rejects is restored as `failed`, with a
  `failure` detail naming the cause. For example, a memory torrent may
  have pieces larger than the new cache capacity.
- If the database cannot be opened, for example because it is damaged or
  was written by a newer schema, the application stops with an error naming
  the cause instead of starting without its torrents.

## Backup and restore

A backup is a portable copy of the application's records, for moving them
to another installation or recovering them: `GET /api/v1/backup` downloads
one, and `PUT /api/v1/backup` restores one. It holds no torrent data, which
peers can supply again.

- A backup is a zip archive. Its `backup.json` is the contract's `Backup`:
  the format version, 1, the application's version, the time it was
  written, the settings set explicitly, the persisted torrents in creation
  order, and the profiles with their progress, title progress, temporary
  torrents' progress, and dismissals. Beside it,
  `metainfo/{torrent_id}.torrent` holds each torrent file the database
  keeps, `posters/{torrent_id}` each poster, and `avatars/{profile_id}` each
  avatar, as their bytes.
- The archive is an ordinary zip, so other tools can open it or write one:
  entries are stored or deflated, with ZIP64 where sizes need it, and an
  encrypted entry is invalid. Directory entries for `metainfo/`,
  `posters/`, and `avatars/` may be present. The application deflates
  `backup.json` and stores the other files as they are.
  Android checks the directory before allocating its index. Even a small
  archive with a ZIP64 end locator fails this check. Android also rejects
  multiple end signatures in the search window so the reader cannot fall
  back to an unchecked directory. The central directory
  must start at its recorded offset from the beginning of the file and end
  immediately before the ordinary end record. A prefix added without
  adjusting the offset therefore also causes a directory capacity error.
- It leaves out the password, access tokens, and the key that signs playback
  tokens, so a backup grants no access, and a restore keeps the
  application's own. It leaves out the DLNA media server's device UUID as
  well, which each installation draws once and keeps, so a restore never
  takes another installation's media server identity; televisions see a
  restored installation on another computer as a new media server. It
  leaves out temporary torrents, preloads, viewings, observed state, and the
  log files too. Saved tracker URLs appear in full, and torrent sources
  can also contain tracker credentials. Keep the backup private.
- The download is written from one short read transaction to a temporary
  file in the data directory, so it is consistent even while the records
  change, and the file is then sent with its length and deleted. One
  backup is written at a time, and another download waits for it. On
  Android, both listeners share this slot for imports and exports. The
  wait ends with `503` at the request body timeout. If a client disconnects
  while a snapshot is queued, the store retains the slot and temporary
  file until the snapshot finishes. If the archive would exceed a restore
  limit, Android refuses the download with `500 backup-capacity-exceeded`.
  Other platforms return `500 internal-error` for an over-limit export.
  Only the private Android bridge receives the device capacity reason.
  Picker exports also subtract the ZIP length from initial free space.
  If this would lower the next restore tier, repeat validation against
  that tier. Check remaining storage after releasing the snapshot with
  the staged ZIP still on disk. A missing or insufficient reserve yields
  `507`. LAN exports do not reserve space for a local destination.
  Android stops an unfinished download after five minutes and releases
  the shared slot even if the client stops reading. Discard partial ZIPs.
  A `HEAD` request returns headers without generating the archive or
  reporting its length. Downloads need no engine and are served in every
  state, including shutdown and restore. Too little free space for the file is
  `507 insufficient-storage`.
- A restore writes the body to a temporary file in the data directory as
  it arrives. Too little free space returns `507 insufficient-storage`.
  The server checks each entry's size before inflation. The standard
  limits are 16 GiB each for the ZIP and its expanded contents, 33 MiB
  per torrent file, 1 MiB per image and 512 MiB for `backup.json`.
  [Android's shared limits](adr/0020-android-delivery.md#manual-backup-and-restore)
  scale together. The largest tier permits a 96 MiB ZIP, 64 MiB expanded,
  4 MiB per torrent file and 2 MiB for `backup.json`. The image limit
  remains 1 MiB. Live pages in the current and restored databases must
  each fit the expanded size limit. Missing memory information prevents
  admission. Missing free space information returns `507`.
  An oversized upload returns `413`. Exceeding Android's expanded size,
  metadata or inspection memory limits returns `500 backup-capacity-exceeded`.
  Android limits upload staging to five minutes even if data continues
  arriving. Exceeding that deadline returns `408 request-timeout` before
  validation. The deadline cannot interrupt a commit.
  For both restore and export verification, Android selects an inspection
  budget when it admits the transfer. It checks available memory again
  after staging the ZIP. If the original budget no longer fits, the
  operation fails before inspection. More free memory does not increase
  the budget for a transfer already in progress.
  The replacement transaction rechecks current usage before deletion
  and installed usage before commit. An over-limit write during staging
  therefore survives a refused restore.
- The server validates the archive contents before replacing any records.
  `backup.json` must be a `Backup` of a supported format version.
  Each ID must be one the application could
  have issued, of its kind; its torrents' IDs and info hashes, and its
  profiles' IDs and names, must each be unique; it must hold one device
  profile, at least one person profile, and no more profiles or title
  progress than the limits allow; each torrent needs a torrent file or a
  magnet URI. Both sources, when present, must identify the recorded info
  hash and meet the same limits as on creation. Progress and dismissals
  must name its torrents, and progress must name their files where the
  metadata is known. Each image must have its size and the
  signature of its media type; text and settings must be valid as they are
  for a write; and the archive may hold no other entry. Invalid contents
  return `422 validation-failed` and leave the library unchanged. Its `pointer` names the
  member of `backup.json` at fault, or the torrent or profile whose file is
  missing or invalid; a body that is not a zip archive, or lacks
  `backup.json`, has a `detail` alone.
- After validation, the restore claims the admission gate and waits for
  conflicting work within a bound. A LAN restore checks that its listener
  is still active before waiting for the gate, before canceling seek-index
  reads under the gate and before submitting the replacement. Once
  submitted, the write and recovery remain tracked through completion.
  Lookups use published metadata and state while the gate is held.
  Deleting a viewing returns
  `503 engine-unavailable` during preparation.
- The records are then replaced in one write transaction, matching torrents
  by ID. The records of torrents the backup lacks are removed, even when
  the same info hash appears in the backup under another ID. The backup's
  torrents, profiles, and settings replace the current ones. The restored
  records keep their IDs and creation times, so links, content URLs,
  cursors, and the device profile's resume positions carry over. A failed
  write returns `internal-error` and leaves the records intact.
- In the background, TorrPlay sweeps entries named like torrent IDs,
  including existing orphans. It attempts to remove directories and
  resume bitfields outside the set of torrent IDs the backup records in
  disk storage.
- Configurations and the settings take new ETags, so a conditional request
  from before the restore fails with `412`. The application publishes
  the restored settings before responding. Engine settings and DHT
  changes apply during the background restore. Command-line overrides
  stay in effect.
- After the write, Android cancels existing streams, retires reader and
  preload demand, revokes media grants, and waits for DLNA shutdown and
  checkpoint cleanup before returning `204`. On all platforms, the application
  clears temporary registrations and viewings before responding.
- In the background, the engine removes old handles and restores torrents as
  [Restarts](#restarts) describes. Android can register torrents suspended
  if transfer policy changes during recovery. Until recovery finishes,
  `/readyz` returns `503` and the operations that wait for a restore,
  as [Engine availability](#engine-availability) lists them, return
  `engine-unavailable`. A torrent in disk storage whose data is missing, as
  on another computer, checks its files and downloads again; one the engine
  does not accept is restored as `failed`. If the engine cannot finish
  teardown or registration, the response to the restore remains `204`, and
  `/readyz` reports that the backup committed and a restart is required.
- A restore needs the engine, so it is `engine-unavailable` while the engine
  is unavailable, while torrents are restored, and during shutdown. A crash
  during its write leaves either the records before it or the backup's.
- Temporary files are named `backup-*.tmp` in the data directory, and those
  a crash leaves are deleted at the next startup. Cleanup also removes
  SQLite journal, WAL and shared memory files (`-journal`, `-wal`, `-shm`)
  for UUIDv4 backup snapshots, even when the snapshot itself is gone.
- A restore reads every earlier format version and refuses later ones, so a
  newer release restores an older release's backup.
- A stopped application backs up and restores on the command line, through
  its database alone. `torrplay backup create` writes the archive a
  download would to a file that must not exist yet, and refuses a data
  directory without a database. `torrplay backup restore` checks an
  archive as the API does, then replaces the records in one transaction.
  On the next start, the startup sweep attempts to remove orphaned disk
  data before TorrPlay adds the restored torrents.
  Both fail while the application runs, since it holds the database.

## Settings

`/api/v1/settings` holds the application's settings: the piece wait bound,
the idle reader timeout, the idle timeout for persisted memory torrents
(`memory_torrent_idle_timeout_seconds`), the idle reader limits per torrent and
in total, the shutdown drain period, the peer limit per torrent, the cache
capacity, whether background downloads run, whether the DLNA media server
is enabled, its name, whether torrents use the DHT, the additional tracker URLs,
the log level, and the [temporary torrents'](#retention) idle time, grace
duration, torrent limit, and progress retention. The contract gives each setting's
bounds and default. Settings send `Cache-Control: no-store` on `200`
and `304` responses because saved tracker URLs can contain credentials.
The ETag still supports conditional reads and protects updates.

Startup configuration includes the listen address, allowed hosts, peer port,
data directory, download directory, and log format. The
[CLI manual](man/torrplay.1.md#environment) describes how options interact
with environment variables. The service settings file supports
[`TORRPLAY_ALLOWED_HOSTS`](reference/fragments/settings-allowed-hosts.md),
[`TORRPLAY_LISTEN`](reference/fragments/settings-listen.md),
`TORRPLAY_DOWNLOAD_DIR`, and `TORRPLAY_LOG_FORMAT`. Run `man torrplay.env`
on an installed Linux service for the complete settings reference.

A few command-line options override a stored setting for one run:
`--no-dht` turns the DHT off, and `--log-level` and `--log-filter` set the
log level. A list supplied through `--additional-tracker` replaces the
stored tracker list for the run. Overrides follow one rule:

- A command-line option wins for the run it is given in. It is never
  stored, so the next run without it uses the stored value, and without a
  stored value the default.
- `GET` reports the stored values as usual and lists each overridden
  setting in `overrides`. For additional trackers, it reports whether the
  command line has replaced the list. A `PATCH` still changes
  the stored value, which applies once the application runs without the
  option. The settings' ETag covers the override information in the
  response. Replacing one command-line tracker list with another keeps
  the same override flag.

- A `PATCH` is an RFC 7396 merge patch with `If-Match`. A member set to
  `null` returns to its default; an omitted member keeps its value; explicit
  `0` and `false` are values like any other.
- The whole patch is validated, including that the per-torrent idle reader
  limit does not exceed the total, before anything changes. A change that
  shrinks the cache capacity is then applied before it is stored, since the
  engine refuses a capacity below the largest piece length of any memory
  torrent. This includes pending registrations, idle torrents and layouts
  reserved for rollback during a storage change. The response is
  `422 validation-failed` naming
  `cache_capacity_bytes`. Starting DHT, including an explicit Android
  retry, also runs before persistence. Rollback restores both the requested
  state and whether a socket was bound. Disabling DHT closes the socket
  only after persistence succeeds. Android prepares DLNA discovery
  before committing an enable and announces the server only after commit.
  Changes that cannot be refused are applied after
  [persistence](#persistence). A failed write is an
  `internal-error` that leaves the settings as they were: a change already
  applied is undone, although the pieces it evicted and the idle readers it
  released stay gone.
- The store keeps explicitly set values only. At startup they are merged
  with the running release's defaults, so a setting a later release adds, or
  whose default it changes, takes its default wherever it was never set.
- The piece wait bound applies to waits that begin after the change. The
  idle timeout and idle reader limits apply at once: idle readers past the
  new timeout or over a new limit are released, oldest first. The drain
  period applies to the next shutdown. The peer limit applies to torrents as
  they start: when they are created, started, or restored after a restart.
- The cache capacity applies at once, and the readahead budget becomes half
  of it, which rebalances every reader's readahead. Growing it admits the
  pieces waiting for room. Shrinking it evicts verified, unpinned pieces in
  [ADR 5](adr/0005-storage.md)'s eviction order down to the new capacity,
  releasing the oldest idle readers when nothing else can be evicted, as its
  bounded fallback does. Cache usage can remain above the new capacity while
  buffers await teardown, partial pieces are in progress, or active readers
  pin their current pieces. No new piece is admitted while usage exceeds
  capacity, and streams stay byte-correct. A memory torrent added or
  retrieving metadata while the capacity shrinks is checked against the
  new capacity, as [Creation](#creation) describes.
- The temporary torrents' idle time and progress retention apply at the
  next check for unwatched torrents and expired progress, within 10
  seconds. The grace duration applies to future grace periods. A lower
  temporary torrent limit takes effect on the next temporary creation.
  The application removes the oldest eligible grace records first, then
  the longest idle torrents, until there is room.
- Turning background downloads off applies at once: torrents then request
  only the pieces readers need, and requests already sent finish. Turning
  them on resumes them at once unless playback is active.
- Turning the DLNA media server on or off, and renaming it, apply at once,
  as [the DLNA contract](dlna.md#enabling-it) describes.
- Turning the DHT off applies at once: the DHT stops, and every torrent's
  DHT search ends while its trackers and connected peers remain. Turning
  it on starts the DHT, which serves torrents as they start. A magnet may
  use DHT to find peers before its metadata arrives. DHT discovery ends
  once verified metadata identifies the torrent as private. Private
  playback uses the first supported source tracker, skipping URLs that
  cannot be used for announces. TorrPlay does not switch to a second
  supported tracker when the first is unreachable. While
  `--no-dht` is given, the stored value changes but the DHT stays off.
  TorrPlay starts the DHT before saving the setting because binding its
  socket can fail. A failure returns `internal-error` and leaves the saved
  settings as they were. On Android a failed DHT bind during startup
  leaves the requested setting intact and permits tracker-based discovery.
  Explicitly setting `dht_enabled` to `true` retries the bind unless
  overridden. A retry alone preserves the settings ETag.
- Additional trackers apply when the setting is saved. Running public
  torrents announce to new URLs and stop announcing to removed URLs.
  Trackers from the torrent source and connected peers stay active.
  Between regular announces, an HTTP tracker worker waits for the longest
  of five seconds, the tracker's regular interval, and its optional minimum
  interval. A new worker announces immediately.
  Magnets wait for verified public metadata before using additional
  trackers. Private torrents never announce to them. For a run started
  with `--additional-tracker`, the command-line list takes precedence over
  the stored list. UDP tracker workers share an endpoint when their host
  and port match, including when a source URL matches a configured one.
  Editing only a UDP URL's path or query keeps its worker running.
- On macOS, if the DHT UDP socket returns `EADDRNOTAVAIL` while receiving,
  the DHT rebinds its socket on the same port with a capped retry delay.
  Active torrents keep their DHT searches while the socket recovers. The
  receive error is logged at debug level. Recovery warns once if the retry
  delay reaches two seconds before a successful receive.
- Changes to `log_level` apply immediately to TorrPlay's own logs. Other
  components log warnings and errors by default. `--log-filter` sets levels
  by target and can enable debug or trace output for dependencies. When
  `--log-level` or `--log-filter` is given, saving `log_level` updates the
  stored value for the next run without an override.
- Changing settings returns `engine-unavailable` while the engine is
  unavailable, while stored torrents are being restored, and while the
  application shuts down; reading them is always served.
