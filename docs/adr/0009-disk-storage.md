<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

# 9. Disk storage

- Status: accepted on 2026-10-24. The implementation confirmed the engine
  behavior this record assumes, with fork patch P10, and the DSK acceptance
  scenarios pass.
- Date: 2026-10-23

## Context

Every torrent so far is a persisted torrent in `memory` storage mode: its
pieces live in the piece cache, which evicts them, and nothing is written to
disk. The implementation plan's milestone 6 adds the `disk` storage mode for
persisted torrents. Before it ships, it asks for:

- who owns the data on disk and how long it is kept, so that deleting a
  torrent never implies an undocumented disk wipe;
- transitions between storage modes that preserve metadata and integrity,
  with rollback and defined behavior for active readers;
- recovery after a restart, an interrupted write, and an interrupted
  transition.

Earlier records constrain the design:

- [ADR 3](0003-peer-behavior-for-evicted-pieces.md) decides that memory
  torrents never upload and disk torrents upload normally. A transition
  from `disk` to `memory` closes existing peer connections before the first
  eviction, and one from `memory` to `disk` may close them so that peers
  reconnect and receive the bitfield.
- [ADR 5](0005-storage.md) keeps disk storage out of cache usage, since it
  does not evict. It disables librqbit's fastresume, which needs the
  session's own persistence, and relies on memory storage failing every
  read of a piece it lacks.
- [ADR 8](0008-database.md) puts the database on a local filesystem and
  writes through one worker thread.
- The lifecycle stores every torrent's source and configuration, restores
  them in creation order, and records the storage mode, so far always
  `memory`.

librqbit, at the fork's revision, behaves as follows:

- A torrent's storage is fixed when it is added. Changing it means deleting
  the torrent from the session and adding it again, which closes its peer
  connections and its file streams. The adapter already does this to
  restart a failed torrent.
- Before a torrent starts, librqbit can use a bitfield supplied by
  fastresume. It hashes a sample of the recorded pieces before deciding
  whether to use the bitfield. A full check of a disk torrent reads all
  its data. Its files grow sparsely, so a single piece near the end of a
  large file makes the check hash the zeros before it.
- Fastresume is available only with the session's persistence, which also
  persists the torrent list. TorrPlay's database holds that list.
- librqbit's file storage writes to the paths the metadata names, below the
  output folder. Validation rejects `..` components, separators inside a
  component, and duplicate paths. It does not reject names that Windows
  reserves or cannot hold, nor paths that differ only in case or Unicode
  normalization, which case-insensitive filesystems treat as one file.
- The engine calls the storage hook `on_piece_completed` once a piece
  passes its hash check.

Go TorrPlay, the behavioral reference, writes a file-storage torrent's data
below a configured path, at the torrent's name. Deleting such a torrent,
or switching it to memory storage, removes that directory recursively,
except on Windows. Two torrents with the same name share the directory. A
switch drops the torrent, ending its streams.

## Options

### Where the data lives and who owns it

**A. A directory the application owns, one per torrent, named by torrent
ID.** TorrPlay creates the directory and decides what is in it, so it can
remove it without deleting anything a user put there. The names never
collide, and they do not depend on metadata. Users find a file by the
torrent's ID, then by the path the API reports.

**B. A user's download directory, with each torrent at its name, as Go
TorrPlay and most torrent clients do.** Paths are friendlier, but the files
then belong to the user as much as to TorrPlay. Two torrents can share a
name, and the user's own files can sit where a torrent's would go. Deleting
the data safely then needs bookkeeping of exactly which files TorrPlay
created.

### What deleting a disk torrent does with its data

**A. Delete the data with the torrent.** With application-owned
directories, nothing else could reach kept data, because a new torrent gets
a new ID.

**B. Keep the data unless the request asks to delete it.** Kept data would
need a place where users can find it again, outside the application's
directories, and a policy for when it is removed.

### How a transition changes storage

**A. Delete the torrent from the session and add it again with the other
storage.** This uses librqbit as it is. Peer connections close, which is
what ADR 3 asks for in both directions. File streams close, so readers must
reopen them. Without a bitfield, adding it again runs the full check.

**B. Switch the storage in place behind one storage object.** Peers stay
connected, but librqbit's per-torrent upload switch would have to change on
a live torrent, and memory-to-disk would have to announce pieces with
`have` messages. Both need further fork patches, and ADR 3 needs
connections closed for disk-to-memory anyway.

### What happens to active readers

**A. Refuse a transition while a torrent has readers.** It is simple, but a
player that pauses keeps an idle reader, so the client would have to wait.

**B. Cancel the torrent's streams and readers, as Go TorrPlay does.** The
player then sees an aborted response.

**C. Keep readers across the transition.** Reads wait while the torrent is
added again, within the piece wait bound, and continue at the same position
on the new storage.

## Decision

### Download directory and ownership

TorrPlay keeps disk data in a download directory, `downloads` in the data
directory by default. The `--download-dir` startup option and
`TORRPLAY_DOWNLOAD_DIR` can select another directory. The download directory
may be on a network filesystem. Keep the database on a local filesystem.
To keep existing downloads when changing the path, move the torrent
directories and their resume bitfields while TorrPlay is stopped. Use a
directory dedicated to this TorrPlay instance. TorrPlay treats entries named
like torrent IDs as its own and leaves other entries alone.

Each disk torrent has one directory, named by its torrent ID (option A).
TorrPlay maps the API paths to platform-safe filenames below that
directory. The torrent's resume bitfield, which
[recovery](#restarts-and-recovery) uses, lives beside the directory, in a
file named by the torrent ID with the extension `.have`, so no path from
metadata can collide with it. TorrPlay owns both. While the application runs,
others may read the files, for example to copy them. Changing, renaming, or
deleting them is unsupported: TorrPlay notices only when a read fails or a
check runs, as [failures](#failures-and-recovery-at-runtime) describes.

Paths come from metadata, so they are untrusted. TorrPlay's own disk storage
maps each path component to a file name and does not use librqbit's file
storage, which writes the metadata's paths as they are:

- The mapping escapes, by percent-encoding, the bytes and names that some
  supported platform cannot hold: `%` itself, separators, control
  characters, the characters Windows forbids, a leading or trailing space,
  a trailing dot, the names `.` and `..`, and the names Windows reserves,
  such as `CON` and `COM1`. Escaping `%` keeps the mapping injective, so
  two components never map to one name. Components that are not valid
  UTF-8 are escaped byte by byte.
- The same mapping applies on every platform, so a download directory moved
  between platforms keeps working.
- Two files whose mapped paths are equal after Unicode normalization (NFC)
  and lowercasing would be one file on macOS and Windows. A torrent with
  such files cannot use disk storage anywhere, and neither can one with a
  file where another file needs a directory, with an empty component, or
  with a mapped component longer than 255 bytes.

A torrent that cannot use disk storage for these reasons is
`unsupported-torrent` when a request asks for disk storage, and its detail
names the files.

### Retention and deletion

A torrent uses a disk directory while it uses disk storage or is
transitioning to or from it. Failed cleanup can leave files for the
[startup sweep](#restarts-and-recovery).

- **Deleting a disk torrent includes data cleanup** (option A). The
  contract states this in the deletion operation and in the storage mode's
  description. TorrPlay deletes the record first, then attempts to delete
  the directory and resume bitfield. The startup sweep retries cleanup
  of leftover files. To keep the files, copy them out first.
- **A successful move from `disk` to `memory`** attempts to delete the
  directory and resume bitfield before recording the new mode.
- Pausing, failing, starting again, or changing cache capacity preserves
  disk data. The startup sweep preserves data that still belongs to a
  disk torrent or a pending storage transition.

TorrPlay closes the torrent's files before attempting cleanup.

### Requesting disk storage

The configuration's `storage_mode` becomes writable, `memory` or `disk`.
It is the storage mode the client wants; the torrent resource's
`storage_mode` stays the storage mode in effect, which changes when a
transition completes. A creation request may ask for `disk` too, and its
default is `memory`.

A request for `disk` storage is checked before anything changes, as other
configuration changes are:

- The torrent's files must map to the download directory, as above;
  otherwise the request is `unsupported-torrent`.
- The download directory's filesystem must have room for the torrent's
  files: at least their total size. Otherwise the request is
  `insufficient-storage`, a new problem type with status `507`
  ([RFC 4918](https://www.rfc-editor.org/rfc/rfc4918.html)). This check is
  advisory: other writers can fill the filesystem later, which
  [failures](#failures-and-recovery-at-runtime) covers.
- A request for `memory` storage of a disk torrent whose pieces are longer
  than cache capacity is `unsupported-torrent`, since the piece cache could
  never hold one of its pieces.
- A torrent still retrieving metadata can be set to `disk`. TorrPlay
  records the mode immediately and checks disk storage when metadata
  arrives. The torrent keeps its selected mode if those checks fail.

When disk space prevented the engine from opening a stored torrent,
[switching to memory](../lifecycle.md#storage-mode-transitions) opens it
directly in memory and saves both modes before answering. There is no
existing engine session entry to replace.

For an open torrent, TorrPlay saves the configuration and responds
immediately. The transition runs afterward. While it runs, the torrent
resource's `storage_transition` names the target mode. Another storage
mode change returns `lifecycle-conflict`. Other configuration changes
and deletion remain available.

### Transitions

A transition deletes the torrent from the session and adds it again with
the other storage (option A), keeping the torrent's ID, metadata, original
metainfo bytes, configuration, and scheduler.

Fork patch P10 lets the adapter give librqbit an initial bitfield of
verified pieces when it adds the torrent. Storage transitions supply a
bitfield for the pieces they carry over. librqbit runs a full check if the
bitfield has the wrong length or sets bits past the last piece. It also
runs a full check if a sampled piece has a hash mismatch or cannot be read.

**Memory to disk:**

1. Create the torrent's directory and its files, sized as the metadata
   says, without writing data, so the files stay sparse.
2. Copy the torrent's verified pieces into the files while readers keep
   reading from memory. Skip a piece if its verified buffer is unavailable
   when the copy tries to acquire it. A copy that already holds the buffer
   can finish after eviction.
3. Write the resume bitfield of the copied pieces, and flush the files and
   the bitfield to stable storage.
4. Delete the torrent from the session, and add it again with disk storage
   and that bitfield. The torrent now uploads.
5. Record the storage mode in effect as `disk`.

**Disk to memory:**

1. Use the scheduler's piece priorities to select verified pieces up to
   the configured readahead budget before subtracting memory preload pins.
   Stage those bytes while the torrent is still in disk storage. If
   detached buffers being freed would cover the shortfall, wait up to
   five seconds for cache capacity. If the wait expires, the torrent
   stays in disk storage.
2. Delete the torrent from the session, closing its peer connections. Add
   it again with memory storage, seed the cache with the staged pieces
   during initialization, and use their bitfield. The torrent stops
   uploading.
3. Attempt to delete the torrent's disk directory and resume bitfield.
   The engine logs cleanup errors and leaves any remaining files for the
   startup sweep.
4. Record `memory` as the storage mode in effect in the database.

In both directions, pieces completed between the copy and adding the
torrent again are not carried over; they are downloaded again when read.

**Active readers continue** (option C). The torrent keeps its scheduler,
readers, and their positions. The scheduler plans piece priorities and
cache pins for the new storage mode.
While the torrent is added again, reads wait, as for a missing piece, within
the piece wait bound. Then each reader reopens its file stream on the new
torrent at its position and continues, so a stream in progress delivers the
same bytes it would have. Idle readers continue the same way. The torrent's
peers reconnect after the transition, which a reader waiting for a piece
that was not carried over sees as latency.

**Rollback.** A staging error, such as when the disk directory cannot
be prepared or a copy or flush fails, can leave the original torrent in
place. If adding the replacement fails after removing the original,
TorrPlay attempts to add the torrent again in its previous mode:

- From memory toward disk, the torrent stays in memory storage, or is added
  again with it. TorrPlay attempts to remove its disk directory and resume
  bitfield. The startup sweep retries cleanup. Pieces the cache lost
  while the torrent was added again are downloaded again when read.
- From disk toward memory, the torrent keeps its directory. A failure
  before leaving the session keeps the current disk torrent. If the
  adapter already removed it, rollback adds it again with its resume
  bitfield.
- For a reported transition failure, TorrPlay attempts to revert the
  configured `storage_mode`. If that write succeeds, the configuration
  has a new version and ETag. The torrent resource reports
  `storage_failure` with the target and a detail until the next storage
  mode change or restart.
- Readers continue after successful rollback. If adding the original
  torrent again fails, the torrent reports a failure and its readers
  are canceled.

A session-removal error can interrupt the swap before rollback. If the
engine switches successfully but the database write fails, TorrPlay
logs the error and continues using the new mode for the current run.
At startup, the stored mode determines restoration and any transition
retry.

When TorrPlay saves the reverted configuration after a transition fails,
the client must request another attempt. If the rollback write fails,
the configured and stored modes can still differ at startup. TorrPlay
can then retry the transition, as it does after an interruption.

### Disk torrents and the piece cache

Memory readers share the readahead budget left after memory preload pins.
Each disk torrent gets that same amount as a separate budget and divides
it among its readers. Disk readers keep their readahead windows and piece
priorities. Only memory readers pin cache pieces. Cache capacity limits
piece length in memory storage. Active playback includes disk torrents'
readers, so they pause background downloads too.

### Restarts and recovery

The database records each torrent's storage mode in effect beside the
configuration's, and the application records a clean shutdown. Before
`/readyz` reports ready, TorrPlay attempts the startup sweep and restores
torrents in their recorded storage modes:

1. **Orphans.** The sweep attempts to remove entries named like a torrent ID,
   with or without the `.have` extension, when no disk torrent or pending
   storage transition owns them.
2. **After a clean shutdown**, TorrPlay supplies any available resume
   bitfield when adding an existing disk torrent. An accepted bitfield
   avoids a full check after the engine hashes a sample. If the bitfield
   is missing or rejected, the engine checks existing files in full.
3. **After an unclean shutdown**, the resume bitfields are not trusted. A
   process crash leaves the data and the bitfield in the operating system's
   cache, which writes both, but a power loss or an operating system crash
   can keep a bitfield newer than the data it describes. Disk torrents then
   run a full check to rebuild the verified piece set from their files.
   Readiness waits for that check.

After the restore, TorrPlay retries storage transitions in the background
for successfully restored torrents whose configured and stored modes
still differ. A retried move to disk can carry over only pieces fetched
into the new cache. The retried copy replaces the resume bitfield with
the pieces it stages.

The engine calls storage's `on_piece_completed` after writing and verifying
the piece data. The engine marks the piece complete only after storage
successfully updates the resume bitfield.

### Failures and recovery at runtime

- A runtime engine storage read, data write, or resume bitfield write
  failure sets `observed_state` to `failed` and reports an engine failure
  in `failure.detail`. The failure monitor then cancels streams, fails
  preloads, and pauses the torrent in the engine to stop peer activity.
  The configured `desired_state` stays in effect. On Unix, an externally
  deleted file can remain readable through an open handle until TorrPlay
  closes it.
- A read error while staging data for a move to memory fails the storage
  transition and is reported in `storage_failure`.
- The first check can read missing data. TorrPlay starts recording runtime
  storage failures after that check.
- **Pausing and then starting a failed disk torrent** runs a full check
  and marks missing or changed pieces for download.
- A successful move from failed disk storage to memory uses the torrent's
  configured desired state. When it is `started`, playback can open new
  streams once the replacement starts.
- A storage failure leaves the torrent's directory and data in place.
  Deleting the torrent or moving it to memory can remove them.

### Upload

Disk torrents upload as ADR 3 decided, and their torrent statistics count
uploaded bytes. Adding a torrent again for a transition closes its peer
connections in both directions, so peers that reconnect to a disk torrent
receive its bitfield, and no peer keeps an announcement from a disk torrent
that has become a memory torrent.

## Consequences

- The contract gains a writable `storage_mode` in the configuration and in
  creation requests, `storage_transition` and `storage_failure` in the
  torrent resource, and the `insufficient-storage` problem type. The
  deletion operation describes cleanup of disk data.
- The fork gains P10, a per-torrent initial bitfield that skips the full
  check when librqbit accepts the bitfield.
- TorrPlay implements its own disk storage, with the path mapping and the
  resume bitfield, rather than librqbit's file storage.
- Use a dedicated download directory. The startup sweep treats entries
  named like torrent IDs as TorrPlay's data.
- A transition costs one reconnection to the swarm, and pieces completed
  during the copy are downloaded again.
- After an unclean shutdown, startup can take as long as reading every disk
  torrent's data.
- Files are named by percent-encoded components where the platforms
  disagree, so a few names on disk differ from the paths the API reports.
- Copy a disk torrent's files out before deleting it to keep them.

## Open questions

- Should a setting choose the storage mode of new torrents, and should
  disk torrents download completely in the background, which step 6
  decides?
- Do disk torrents need an upload rate limit or a seeding policy, such as
  Go TorrPlay's `Seed` setting, which is off by default?
- Should the API report a disk torrent's bytes on disk, and the download
  directory's free space?
- Is the 255-byte component limit the right bound for every filesystem
  users run, such as eCryptfs, whose limit is lower?
