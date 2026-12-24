<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

# 21. Save playback progress with revision-guarded checkpoints

- Status: accepted
- Date: 2026-12-22

## Context

Two players resume the same file at 12 minutes. One finishes it and the
server marks it viewed. The other closes at 15 minutes and sends a final
save. Should that save put the file back in **Up next**?

The second player has never seen the completion. Its save should fail.
The same rule should protect a deliberate seek backward or a cleared
position. Neither the largest position nor the last request to arrive
tells us which change the viewer intended.

The original [ADR 17](0017-player-choice.md) gave TorrPlayer a single-use
write permit. Issuing a replacement invalidated the previous permit and
helped recover a save whose reply was lost. But a permit obtained just
before saving could already reflect another player's change since resume.
It also cost a request and a server write before each save.

The [current API](../../api/openapi.yaml) also supports conditional
writes. An ETag identifies a representation. A player that saw no
progress cannot use `If-None-Match: *` to distinguish a file never
watched from one watched and then cleared. Matching positions alone
cannot establish whether a particular save succeeded.

## Decision

Give any authorized API client a way to save against the exact state it
resumed from. Use the same protocol for local TorrPlayer and third-party
clients. It can ship independently of
[remote desktop connections](0015-remote-service-client.md).

### Read once and carry the revision forward

1. Read a snapshot with `GET` at the file progress URL plus `/snapshot`
   (`getFileProgressSnapshot`). Return the committed progress and its
   opaque revision from one consistent read. A known file with no
   progress returns `200`, null progress and a revision. Reading it
   creates no record and invalidates no pending save.
2. Resume from that snapshot. Send a checkpoint to the existing file
   progress `PUT` (`setFileProgress`). Include the snapshot revision as
   `expected_revision`, a fresh random `checkpoint_id` and the ordinary
   `progress` update. Keep the same profile and file throughout the watch.
3. On success, return the progress after applying the usual viewing rules
   and its new revision. Use that revision for the next distinct save.
   Serialize saves for this watch so each one follows a confirmed result.
4. For a different save against a stale revision, return `409 Conflict`
   with the `stale-progress-save` problem type. Leave progress unchanged.
   Stop saving for this watch and tell the viewer. Fetching a newer
   revision and attaching an old sample to it would defeat the check.
   The next watch starts from committed progress.

In the opening example both players read revision A. Completion changes
it to B. The late save still expects A, so the server rejects it even
if the second player has only just requested the save.

Keep ordinary progress reads, updates and HTTP preconditions available.
An unconditional ordinary update can still replace progress and advances
the revision. Checkpoint requests use only `expected_revision` for
concurrency control. Reject a checkpoint combined with `If-Match` or
`If-None-Match` as an invalid request (`400`) before any write. Otherwise
a successful creation with `If-None-Match: *` could lose its response and
receive `412` on an identical retry. A failed HTTP precondition alone
cannot tell the client whether its write committed.

Check access on every request, including retries. Neither a checkpoint ID
nor a revision grants access. Device profile progress remains
application-managed. Title progress is unchanged.

### Resolve a lost reply

A timeout leaves the outcome unknown. Retry the same logical checkpoint.
After authorization and validation, check for a matching current
checkpoint before comparing the expected revision.

| State when the retry arrives | Result |
| --- | --- |
| The identical checkpoint is current | Confirm it without writing. |
| The expected revision is still current | Apply the checkpoint once. |
| Another change intervened | Return `409` with `stale-progress-save`. |

Keep one receipt for the latest checkpoint per progress record. Match
the logical progress identity, expected revision, checkpoint ID and
validated sample (position and duration in milliseconds, plus the viewed
flag) before applying the completion rules. Equal normalized positions
do not prove that two requests were the same. Changing the sample while
reusing the ID and old revision cannot confirm an earlier save.

Ignore JSON formatting, credentials and the request URL when comparing
samples. A retained temporary torrent can return under a new torrent ID.
On a match, return the committed progress and revision with current links.
Do not change timestamps, extend retention or update **Up next** again.

### Local recovery

Keep only the latest unsent periodic sample in memory. For each server,
person profile and logical file, allow one outstanding checkpoint. Before
dispatch, durably record its identity, ID, expected revision and exact
sample in a bounded journal. Never store credentials there. If writing
the journal fails, do not dispatch the request. Preserve existing records
and report the unconfirmed save.

Retry a lost reply once while authorized. If the outcome remains unknown,
keep the entry and suspend new writes for that file. On restart or
handoff, verify the server, profile, file and current authorization before
retrying the recorded checkpoint. A snapshot cannot cancel an in-flight
request. Allow a bounded wait for recovery before resuming the same file.
If unresolved, resume from committed progress with saving suspended for
that watch and tell the viewer. Other files and profiles can still save.

Use the Problem Details type to decide whether to discard pending work.
A `stale-progress-save` supersedes the checkpoint and any final sample
queued behind it. A `409` with `lifecycle-conflict` can mean metadata is
still loading after re-addition. It also covers a retry against an
independent persisted torrent while the checkpoint or its base revision
remains current for the retained temporary torrent of the same hash.
Retain the entry and retry once the original registration
is available. Neither a timeout nor loss of authorization proves that the
write was superseded.

A `404` alone cannot distinguish permanent removal from a temporary
torrent awaiting re-addition. Keep the entry while the outcome is
ambiguous. Retire it when the server confirms that the profile or
registration is permanently gone. Use a confirmed `not-found` from
`getProfile` or, for a persisted registration identified by the snapshot
or a successful local promotion, `getTorrent`. Promotion preserves the
revision. On an observed promotion, rebind pending temporary entries for
the same info hash across profiles to the promoted ID. A fresh persisted
registration alone does not prove that a promotion occurred.
Never evict a recoverable entry to make room for another save.

A final position or completion must survive a crash even if a periodic
save is outstanding. Queue one final sample in the same journal entry.
Never replace a captured completion with a reset position from a later
close. Keep one additional final position when playback resumes after
a queued completion or a backward seek follows the only queued sample
that marks the file viewed. Resolve these samples in order.

On ordinary desktop window close, ask the live webview to flush its
built-in player and wait up to five seconds for acknowledgment before
teardown. A forced exit or an unresponsive renderer can lose a sample
that has not reached the journal.

- On confirmation, carry forward both the returned revision and the
  committed viewed flag. A backward seek after crossing 90% must not
  accidentally clear the viewed mark.
- If the earlier save definitively failed without writing and no attempt
  can still commit, keep the original revision and last confirmed viewed
  flag. A rejection of a retry alone cannot establish this.
- When the final sample is ready, atomically replace the journal entry
  with the complete final checkpoint, including its fresh ID, before
  sending it. A crash after commit but before cleanup must replay that
  same ID and sample. Remove confirmed entries with no queued work.

### Storage and lifecycle

Scope revisions to a person profile, logical file and torrent registration.
For untouched files derive a stable initial revision from this identity
and a database generation that changes on restore. Reading empty progress
requires no row. Keep revisions stable across ordinary restarts.

- Serialize the comparison and mutation against all competing writers.
  Commit progress, revision and receipt together. A failed commit leaves
  all three unchanged. A snapshot must never pair a position with a
  revision from another write.
- Create or replace the stored revision on every progress mutation,
  including ordinary writes, completion, clearing and expiration. Replace
  the receipt on a new checkpoint and invalidate it on other mutations.
  Preserve the revision of cleared or expired progress while the
  registration remains live, even when there is no position to return.
  Removing that revision could make the original empty state valid again.
- Keep the registration identity for retained temporary progress across
  re-addition by info hash and promotion to persistent storage. Reclaim
  its remaining revision records only when retiring that identity.
  A fresh registration after retirement must get a new identity. A
  backup restore must invalidate all earlier revisions and receipts,
  including those present in the backup.

## Adoption

This decision replaces the permit protocol in ADR 17.

1. Change the OpenAPI contract first. Ship the server, database, generated
   clients and local TorrPlayer recovery together. Remove
   `issueProgressWritePermit` and `Progress-Write-Permit` in that change.
   The pre-checkpoint desktop depended on both. Maintaining two protocols
   would require each to invalidate outstanding writes from the other.
2. Adopt checkpoints in desktop built-in playback and player handoff.
   Resolve the outgoing save before allowing the incoming player to
   continue its revision sequence. Keep ordinary API clients usable.
3. Leave remote credentials and connection management to ADR 15. Defer
   browser shutdown recovery and the optional `after` field for a final
   save racing an unconfirmed predecessor until a consumer requires them.

Follow the [development policy](../development.md#development-build-compatibility).
The [database baseline](0008-database.md#migrations) includes checkpoint
storage. Version the desktop journal and reject incompatible files with
recovery guidance. Do not replay permit records as checkpoints.

Future checkpoint migrations must preserve saved progress and invalidate
outstanding permits. Validate the complete resulting schema before commit
and roll back on failure. To undo such an upgrade, stop TorrPlay and move the
current database and any accompanying `-wal`, `-shm`, and `-journal` files
aside together. Move the matching [rollback copy](0008-database.md)
(`torrplay.db.v{version}.bak`) to a secure location outside the data
directory and copy it back as `torrplay.db`. This restores the state at
upgrade time and leaves the reserved backup path free for the next
upgrade. The API backup archive omits credentials and cannot replace the
rollback copy.

## Consequences and verification

A normal watch needs one initial read and one request per confirmed
save. Clients must carry the revision and distinguish a rejected write
from a lost reply. The server takes on revision storage and cleanup.
A player can keep playing while saving is suspended, so the UI must make
that state visible.

Before replacing permits, demonstrate the following with contract,
storage and desktop tests.

- Race two distinct checkpoints from one revision. Exactly one wins.
  Interleave an ordinary write or clear and verify stale saves fail.
  Reject either HTTP condition on checkpoints before mutation. Lose a
  successful creation reply and retry with only the revision guard.
  Verify ordinary conditional updates still enforce preconditions.
- Lose replies before and after commit. Retry a normalized completion
  and change the payload under the same ID. Only the exact logical retry
  succeeds without repeating side effects.
- Crash the desktop while the service is processing a periodic save.
  Reopen before it commits and verify that no new save can race it.
  Exercise profile changes, a full journal and loss of authorization.
- Lose the reply as playback crosses 90%, then seek backward and close.
  Restart with the final sample queued and again after its commit before
  journal cleanup. Preserve the viewed mark and apply the final save once.
- Re-add a temporary torrent with a different public ID. Retry while
  metadata is unavailable, then when ready. Confirm a retained checkpoint
  with current links, or reject it if another write superseded it.
- Read empty progress, save, clear, run cleanup and retry the original
  empty revision. It must fail. Repeat with expiration. Exercise promotion,
  fresh registration and backup restore. Race a snapshot with a save and
  verify a failed migration leaves the database usable.
- Fill the journal with pending saves. Verify temporary absence preserves
  a recoverable entry and confirmed permanent profile or registration
  removal releases its slot without disturbing other saves.
