<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

# 20. Deliver TorrPlay on Android

- Status: accepted
- Accepted: 2026-12-24
- Date: 2026-12-20
- Revised: 2026-12-26

## Context

[ADR 11](0011-web-client.md#flows) plans to reuse the web client on Android.
[ADR 17](0017-player-choice.md) describes handing playback to another app.
That handoff puts TorrPlay in the background just when the player needs
TorrPlay to keep fetching pieces and serving range requests. Tying the
engine to the screen would interrupt playback on a rotation or a switch
to the player.

The [Android profiler builds](0019-heap-profiling.md) exercise the standalone
backend. They leave installation, WebView playback, background transfers,
and upgrades untested. [ADR 13](0013-packaging.md) covers desktop packages.

## Decision

Deliver one standalone ARM64 Android application. Users can add a torrent
and play a file on the same device without running a separate server.
Distribute a signed APK directly with project releases. Keep x86_64 for
emulator tests. Defer 32-bit devices, a separate service client and
Google Play distribution.

Start with phones and tablets.
[ADR 24](0024-android-lan-server-mode.md) extends the same APK to Android
TV with remote navigation and optional LAN access on all three device
types. Share the release application ID, signing identity, upgrade path
and data directory on each installation. Device type changes presentation
only. It grants no network access. The private bridge below applies on
every device, including while serving API clients.

### Application and engine

Package the production client from [ADR 11](0011-web-client.md) in a Tauri 2
Android shell. Link the Rust backend as a native library in the app process.
Keep Android lifecycle, intents, and notifications in the native shell.
Reuse the existing Rust engine, database, cache, and HTTP handlers. Running
a second executable would add a separate process to supervise and update.

Use one private [started and bound service][service] to own the backend.
Start it while the activity is visible. Bind for readiness and UI updates.
Serialize startup and shutdown. Reattach after activity recreation without
reopening the database or starting another engine. Release partial startup
resources before offering a retry.

The last Tauri window can request process exit when Android destroys the
activity outside a configuration change. That would kill the service too.
Keep the service state outside the window. In the Tauri run callback,
synchronously call [`prevent_exit`][exit] on the last window's exit request
while starting, serving, recovering a password, awaiting reattachment,
or shutting down. Never request process exit from activity teardown.
Once no activity or ADR 23 foreground session needs the service
and the reattachment interval has expired, close the bridge and listener, shut down the engine,
stop the started service, and permit normal exit. A system process kill
can still interrupt this sequence.

Preventing exit preserves the event loop. Wry discards the WebView state
when the activity finishes outside a configuration change, and the initial
Rust entry point runs only once per process. Invalidate the bridge when
its window is destroyed. On reopening, check for a surviving window.
If none exists, create a new Tauri window and WebView on the existing
runtime. Install the trusted bridge before loading the bundled client. Bind to
the service and read the current session and available controls, including
**Turn off foreground mode**. Never replay the launch intent to reconstruct
playback. Verify this path with the pinned runtime before shipping the
single-process design.

### Loopback access

Bind the private listener only to an ephemeral loopback port. Other apps
can reach it. The [shared authentication policy](../lifecycle.md#authentication)
ignores credentials when no password is set. Install an Android admission check
outside the entire router before accepting the first connection. Generate
a fresh random secret for each backend start. Fail startup if the check
cannot be installed. Never expose an unguarded second listener.

Only the bundled client may invoke the native bridge. Wry's Android IPC
reports the WebView URL and cannot identify the calling frame. Keep
privileged commands off that interface. In the Tauri shell, register an
[AndroidX WebMessageListener][frames] before loading the client. Allow
only the exact bundled origin. For each message, verify the current WebView
instance, the platform-supplied source origin, and `isMainFrame`. Disable
the bridge if these checks are unavailable. Block remote navigation and
apply `frame-src 'none'` and `object-src 'none'` to every bundled page.

Have the bridge send API requests to the fixed backend address with the
secret in a private header. Reject arbitrary destinations and redirects.
Keep the secret in native memory and out of JavaScript, URLs, and logs.
Check it before forwarding requests, including password setup and removal.
Strip the header and apply the existing host, origin, and authorization
rules. Setting or removing a password cannot disable the Android check.

For media elements and external players that cannot send this header,
accept only an opaque, revocable grant on a dedicated media route. Issue
it through the trusted service after authorization. Bind it to the backend
instance, built-in watch or foreground service, and file. Allow only `GET` and `HEAD`. Resolve
the content target in the service and reject caller overrides. Revoke
grants on session end, loss of authorization, or backend shutdown.
Under [ADR 24](0024-android-lan-server-mode.md#local-playback-after-credential-changes),
apply grant revocation to committed credential changes from either
listener, even if the caller disconnects. Cancel affected streams and
prevent pending grants from restoring access.
Only a valid media grant or the limited preflight below may bypass the
secret check. Direct content URLs on this listener always require the
secret. Keep discovery off this listener and the profiler disabled.
Keep LAN serving off by default. Require ADR 24 validation before release. Its HTTP listener
uses the shared server access rules and never accepts the bridge secret
or Android media grants. It does not relax WebView navigation or cleartext
restrictions.

### Forgotten passwords

Keep password setup optional. The APK has no command line for the
[offline recovery procedure](../lifecycle.md#authentication). Offer a
native recovery action from the sign-in screen even without a valid token.
Before enabling a password in the local UI, check for recovery support and
explain that anyone who can authenticate to Android can remove the local
password. If unavailable, leave setup disabled and explain how to configure
a secure screen lock. Under ADR 24, this local recovery
check does not change who can set a password through the shared API.
Explain the risk of losing access on a device without recovery before
enabling LAN access.

Require explicit confirmation and a fresh [Android system prompt][prompt]
for a strong biometric or device credential. Use an authenticator supported
on that Android version. Bind success to one recovery attempt for the
current library. Never accept authentication results from JavaScript or
expose recovery over HTTP. If authentication fails, is canceled, or becomes
unavailable, leave the library intact and allow normal sign-in.

Serialize recovery with service startup and shutdown. After confirmation
and authentication, end playback, revoke grants, and stop the backend.
Wait for the database lock to be released. Under exclusive store access,
use the same transaction as `torrplay password remove` to clear the
password, revoke all access tokens, and rotate the playback signing key.
Preserve persisted torrents, files, profiles, progress, and settings.
Close the store before restarting with a fresh bridge secret. Discard stale
client credentials and offer password setup again. If the lock or write
fails, report the error and retain the original database. After an
interruption, read the committed state on startup without replaying the
recovery request.

### Posters and avatars

Image elements cannot attach the private header. Load posters and avatars
through the trusted bridge, including before a playback session exists.
Accept only the image kind and the corresponding torrent or profile ID.
Construct the existing image request in native code and apply the same
authorization as other API reads. Return only validated image bytes and
their media type within the existing 1 MiB limit. Never issue a playback
grant for artwork or expose the secret in an image URL.

Create a WebView-local blob URL for each displayed image. Allow `blob:`
for images in the bundled page's content security policy. Share a bounded
cache keyed by backend instance, authorization context, image kind, ID,
and upload time. Refresh on replacement. Drop late responses for obsolete
versions or sessions. On removal or eviction, revoke the URL once the last
consumer releases it. Clear displayed images and revoke their URLs on
sign-out, authorization loss, backend restart, or WebView teardown. Use
the existing placeholder when an image is missing or a read fails.

### WebView media access

Serve media over HTTP at `127.0.0.1` on the backend's ephemeral port.
In the release [Network Security Configuration][network], deny cleartext
by default and allow it only for that exact loopback host. Use the same
policy on all supported versions, including those before Android 17
(API 37), which introduced an implicit localhost exception. Keep the
WebView's general mixed-content protections enabled.

The bundled page and the loopback server have different origins. Allow
cross-origin reads only on the built-in player's media route and only
from the exact bundled origin. Keep the external player's grants separate.
Require a valid grant on every media read, even when the origin matches.
Reject missing, unknown, and `null` origins on the built-in route.
External players may omit the origin when using their own grant.

Set `crossOrigin` to `anonymous` before assigning the media element's
source. Reuse the video grant for range reads within that file, including
embedded subtitles. On the built-in route, return the exact allowed
origin, vary responses by `Origin`, and
expose `Content-Range`, `Accept-Ranges`, and `ETag`, including on `206`
and `416` responses. Answer valid CORS preflights locally for `GET` and
`HEAD` with range and conditional headers only. A preflight must never
open a reader or forward a request to the API. This lets Web Audio and
the subtitle extractor read media without exposing the general API.

For a separate subtitle file, have the service verify that the selection
is a supported subtitle track in the current torrent and authorize that
file independently. Follow [ADR 11](0011-web-client.md#flows). Mark files
over 16 MiB unsupported before issuing a grant or reading content. Issue
a separate built-in grant bound to the selected subtitle file and session.
Enforce the same size limit while streaming to the player. Neither video
grant may read a sibling file. On track change, cancellation, or session
end, revoke the subtitle grant, cancel pending reads, and ignore late cues.

### Files and network use

Keep one confirmed import awaiting sign-in across activity recreation in
the same process. Save only an opaque identifier for the pending item.
Keep its original expiry. If the process loses the item, ask the user to
open it again. Retry a failed profile read on reattachment and while the
visible app has a ready backend. A successful read gates inbox delivery
and foreground resumption. External playback needs authorization and
settled outgoing saves but does not need a profile.

Keep settings, the database, and persisted torrent data in app-private
storage. Reserve the cache directory for disposable data. Keep temporary
torrents in memory and honor the existing cache limit. Explain that
uninstalling removes local data. Exclude torrent data and credentials from
automatic backup.

Accept magnet links and torrent files on cold start and while running.
Read a granted content URI through Android's content resolver within the
upload limit. Preserve the original bytes and show the add dialog before
contacting peers. Handle expired grants and duplicate intent delivery.
Use the system document picker without broad storage permissions.

Bound ordinary Android torrent inspection separately from the encoded
upload limit. Before preview or registration expands the root name into
every file path, apply the restore inspection estimate with a per-source
ceiling of 128 MiB. The estimate charges eight times the encoded size
plus path expansion, per-file overhead, tracker tiers and their entries.
Count collection sizes before allocating lists for uploaded and restored
metainfo. Even a file smaller than 16 MiB can exceed the budget. Report an
unsupported torrent in that case.

Limit Android previews to 2 MiB of serialized JSON before bridge encoding.
Return the longest prefix of up to 1,000 files that fits, preserving the
full file count and indicating truncation. If even the preview with an
empty file list exceeds the limit, report an unsupported torrent.

Limit Android torrent listings, including search results, to 8 MiB of
serialized JSON. Account for the global facets and pagination links.
Resume after the last returned torrent without changing ranking or totals.
Reserve room for at least one torrent, including a JSON-escaped name, by
limiting the two global menus together to 1 MiB. Charge each distinct
normalized name once per menu at its JSON string size plus 64 bytes.
Check additions, edits and restores before changing the library. Both
Android listeners share this limit.

After registration, target 2 MiB of serialized file entries per page.
Continue after the last returned file, even on a short page. Allow a
larger entry to occupy a page by itself. Limit each raw path to 1 MiB,
including the root name and separators, so even six-byte JSON escapes
leave room for links and metadata within the 8 MiB bridge limit.
Apply that bridge limit to Up Next pages too, continuing after the last
returned entry. Each entry can repeat the torrent name alongside the path.
Reserve a separate 1 MiB for that name after replacing invalid UTF-8,
counting six bytes per control character, two per quote or backslash,
and the UTF-8 length otherwise.

Request network access and check for metered connections. Ask before
starting peer traffic on a metered network and pause on a switch to one
without consent. Apply the same check before restore can start metadata
retrieval or disk transfers. Explain that TorrPlay exchanges protocol
messages with peers. Android disables piece uploads for both memory and
disk torrents throughout each registration, including while visible.

Follow [ADR 22](0022-idle-persisted-torrents.md) for persisted memory
torrents. Restore eligible entries without registering them with the
engine. Browsing the library and serving `HEAD` must leave them idle.
An admitted preload or content request that needs data can wake them.
Preserve manual pauses, failures, and the separate temporary torrent
[grace period](0017-player-choice.md#temporary-torrent-grace).

The memory idle timeout does not suspend disk downloads.
When hidden without an active ADR 24 listener, allow only work for the
authorized streams or the opt-in disk downloads defined by
[ADR 23](0023-android-background-engine.md). Enforce this limit at runtime without
changing saved torrent settings or discarding disk resume data. On return,
recheck network consent before resuming eligible work. Verify that this
restriction holds even between range requests and during engine startup.

### Manual backup and restore

Keep the Backup page from [ADR 11](0011-web-client.md#flows). On Android,
let the native service stream archives between the [document picker][picker]
and the existing [backup API](../lifecycle.md#backup-and-restore). The
WebView requests an operation and receives progress and the result. Keep
the archive and granted URI in native code. Use only the URI returned by
the picker for that operation. Recheck the session after the picker closes
and apply the bridge secret and normal API authorization to each transfer.
Playback grants cannot authorize backups. The separate
[LAN backup API](0024-android-lan-server-mode.md#remote-backup-and-restore)
shares the same inspection and storage budgets. Browser uploads and
downloads use the client device’s file controls.

Use one native 14-minute deadline from dispatch through confirmation,
document selection and transfer. Dismiss an expired prompt and ignore
late picker results. Only a deliberate cancellation of the confirmation
or file picker is silent. Treat a successful picker response without a
usable document URI as a provider error. Distinguish leaving the app from
network loss and backend failure. Preserve any incomplete-file warning or
uncertainty about a submitted restore. Report cancellation only after
fencing a restore that could have committed. A failure while preparing
network policy before the upload starts does not require a backend restart.

Start transfers while the app is visible. Use bounded buffers with
backpressure and cancellation in both directions. Avoid whole-archive
blobs, bridge messages containing archive data, and extra staging copies.
Report low storage and provider errors separately from validation failures.

**Export.** Warn that backups can contain private tracker credentials.
Use `ACTION_CREATE_DOCUMENT` to create a ZIP destination. Stream the
`GET /api/v1/backup` response only after checking for success. Verify the
byte count against the response length and close the output successfully
before reporting completion. On cancellation or failure, try to delete
only the newly created document. Warn if a partial file may remain.

**Export preparation.** The test APK checks snapshot usage before reading
the bounded record collections. It writes `backup.json` directly into the
ZIP and loads torrent metadata one file at a time from the snapshot.
Set the export memory budget from peak usage on the lowest-memory
supported devices, including archive generation. Read records from one
consistent SQLite snapshot in bounded batches. Write JSON
incrementally into the ZIP and stream each torrent file and image from
the snapshot. Bound the space for individual records, compression buffers,
and ZIP directory entries before allocating. Account for concurrent work
against the same process budget.

Check available disk space for the snapshot and temporary ZIP together.
Release the snapshot before streaming the completed ZIP to the destination.
Treat the picker destination as local even if a provider might save it
elsewhere. Subtract the completed ZIP length from the initial free space
to project the next restore tier. If it is lower, check the current
library, snapshot, archive and rebuilt database against it as well.
Return 507 if saving the ZIP would leave too little space for that
restore. Once the snapshot is gone, check remaining free space with the
staged ZIP still occupying the data volume. Handle space running out
during either phase and clean up both temporary files on
success, cancellation, or failure.

Verify that the device could restore its own export under these conditions.
Before returning a successful download, apply the same format limits and
restore memory checks to the completed archive that an import would use.
Include the cost of replacing the current library. Run this check without
changing the library or requiring a running engine. If generation exceeds
its budget or the archive cannot pass the device's restore checks, refuse
the export before sending any archive bytes and identify the limiting
resource. Recheck capacity at import because the library and available
storage may have changed.

**Restore.** Use `ACTION_OPEN_DOCUMENT` to select a ZIP. Confirm that
restoring replaces the library, profiles, and settings and may remove
disk data for torrents the backup omits or restores in memory. The ZIP
contains no downloaded media. Stream the selected input to
`PUT /api/v1/backup` as `application/zip`. Enforce the device input limit
while reading even when the provider reports no size. The picker stops
at the absolute ZIP ceiling supplied by Rust. Explain that this is the
app maximum and the device may have a lower limit. The server enforces
the selected tier even for chunked transfers. Stop staging at the selected
limit. Allow draining only up to the absolute ceiling within the transfer
timeout so the picker can read the refusal. Leave validation,
atomic replacement, and preservation of local credentials to the backend.

**Restore memory budget.** The 16 GiB archive limit and the 512 MiB
`backup.json` limit describe the backup format. Android applies stricter
limits to cover retained metadata, record validation and replacement.
Report permanent path and name limits separately from the inspection
memory tier. Identify whether the current or restored library exceeds
database or record limits.
An archive that fits on disk can exhaust the app process before commit.

**Shared backup limits.** After acquiring the single transfer slot, Rust
selects the highest row that fits both available RAM above Android's
low-memory threshold and free data storage. All sizes below are MiB.
The expanded archive, current live database pages and replacement live
pages each have the listed limit.

| RAM | Free storage | Inspection | ZIP | Expanded or database | Torrent file | JSON | Torrents | Related rows |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 64 | 32 | 16 | 12 | 8 | 0.5 | 0.25 | 256 | 4096 |
| 128 | 64 | 32 | 24 | 16 | 1 | 0.5 | 512 | 8192 |
| 256 | 128 | 64 | 48 | 32 | 2 | 1 | 1024 | 16384 |
| 512 | 256 | 128 | 96 | 64 | 4 | 2 | 2048 | 32768 |

Scale the base limits of 512 ZIP entries, 256 KiB of directory data,
128 KiB per JSON record and 16,384 structural tokens by the same factor.
Keep 256-byte entry names, 1 MiB images, profile and path limits fixed.
Refuse missing measurements or low memory. Freeze the row and recheck
RAM before offline inspection. Never promote an ongoing transfer.
Storage covers a database and two ZIPs or two databases and one ZIP.
Before any deletion, recheck the current library inside the replacement
transaction. After installing the records, check the replacement before
commit. Both checks use the admitted tier. A concurrent write during a
slow upload can therefore cause a refusal without losing that write.

Require four times the inspection budget above the system threshold
to leave room for concurrent allocations. The inspection budget is an
estimate of metadata costs, not a process RSS cap. The Linux benchmark
in the [development guide](../development.md#android-test-apk) exercises
all four tiers. Verify the reserve on low-memory devices before release
with the running library, cache, WebView and playback active. Include the
overlap between the old and restored libraries through replacement and
engine recovery, including the memory needed to reopen the new library.

Enforce the budget before allocating. Bound ZIP directory processing,
inflated bytes, JSON strings and record counts, and retained inspection
results. Check actual consumption as entries are read. Parse incrementally
and inspect one torrent at a time without cloning the full metadata set.
Reserve space for any remaining copies before starting the transaction.
If a safe bound cannot be established, reject the restore before replacing
any records. Release temporary resources and explain that the library
exceeds this device's restore capacity. Distinguish this outcome from
invalid input and insufficient disk space. Define any new public HTTP
error in [OpenAPI](../../api/openapi.yaml) before implementation.

Before submitting a restore, have the service track that operation through
the request handler and any independent commit task. Keep this tracking
inside the app across activity recreation. Cancel unfinished transfers
when the app leaves the foreground. A canceled upload or lost reply does
not prove rollback. Never resubmit automatically.

Treat `204` as a committed restore. On commit or an uncertain outcome,
invalidate old playback sessions, grants, and artwork. Keep the library
unavailable until the backend confirms that this operation committed or
can no longer commit. An early `200` from `/readyz` can precede database
replacement. If completion cannot be confirmed within a bounded wait,
require a backend restart that drains outstanding writes and releases
the database lock before reopening it. Keep access blocked if that fails.

Only then check `/readyz` through the bridge for background engine recovery.
Surface any required restart and reload profiles, settings, and library
state before resuming use. Keep the metered network policy in effect
throughout recovery.

### Playback and shutdown

Offer **Settings → Playback and cache → Default player** on Android. Default to
**Built-in player**. Save the choice immediately on this device across
restarts and profiles. Keep it out of server settings and library backups.
Use the built-in player if the stored preference is missing or invalid.

Show Resume only for built-in playback. With **External player**, an
explicit Play requests foreground mode if necessary and preloads once.
Never launch another app on page restoration or return. Offer one-time
built-in playback if the user declines or dispatch fails. Preserve the
saved player choice.

Use the shared player in the WebView while the activity is visible.
Preserve audio track selection, subtitle handling, and seeking. Pause
built-in playback when the app goes into the background. Release the
stream and keep a bounded still of the last available video frame in
memory for the current watch page. On return, show a centered Play button
over the still, falling back to the regular prompt if the frame is
unavailable. Require explicit playback in either case. Let the service
shut down after a bounded reattachment interval unless an ADR 23 foreground
session still needs it.

### File progress

Use [ADR 21 checkpoints](0021-playback-checkpoints.md) for a person
profile in the built-in player only. The Android server’s bundled web
client uses revision-checked checkpoints under [ADR 24](0024-android-lan-server-mode.md#browser-playback-across-a-restore).
A library file has no required catalog title key. The title estimate API
would update a different record.

Read the file progress snapshot before playback, even for an unwatched
file. Keep the profile, file, and revision together across activity
recreation. Serialize saves. Send the sample, a fresh `checkpoint_id`,
and the snapshot's `expected_revision` without HTTP preconditions. Advance
the revision only on a confirmed save. Retry an uncertain save with the
identical checkpoint. On `409 stale-progress-save`, stop saving for that
watch and tell the viewer. Never attach the old sample to a fresh revision.

Assign each built-in request a native attempt before queueing work.
Only the current attempt can install a writer. Detachment, cancellation
and read-only snapshots leave the previous writer available for its
final sample until another writer takes ownership.

The service owns a bounded, app-private journal for built-in playback.
Follow [ADR 21 local recovery](0021-playback-checkpoints.md#local-recovery).
Before dispatch, durably record the server, profile, registration, logical
file, expected revision, checkpoint ID, and exact sample. Exclude credentials
and grants. If journaling fails, report the failure and withhold the write.
Keep one outstanding checkpoint per identity and durably queue final samples
behind it. Resolve them in order using the confirmed revision and viewed flag.
A seek to zero after the 90% threshold is a real position. Ignore a
final reset to zero after the end of the file unless playback restarted.
Report a confirmed save, a journal receipt, a stale writer or an unknown
outcome independently of the active endpoint when delivering the reply.

Retry a lost reply once while authorized. If still uncertain, retain the
entry independently of the built-in watch. On restart or handoff, verify identity
and authorization before replaying it. Preserve ambiguous failures and
retire entries under ADR 21's rules. After a bounded recovery wait, allow
playback from committed progress with saving suspended for that watch and
notify the viewer. Other files and profiles remain writable.

When a save reply is lost, stop periodic writes and keep accepting final
samples in the journal until explicit recovery. An explicit rejection
ends the writer. If progress blocks a player handoff, explain that the
save could not be confirmed.

Saving a temporary torrent to the library succeeds independently of
updating its checkpoint identities. Remember the observed torrent ID
and info hash locally until the service acknowledges the update. Retry
in bounded batches without repeating the library change or delaying
playback. Until acknowledged, open a watch with the same hash read-only
so a late update cannot claim a newer registration's progress.

Keep pending saves and preload releases in the app across page changes.
If creation may have succeeded without returning a preload ID, block
external playback for one preload lifetime after the failure. A definite
refusal requires no release. Send local playback cleanup and sign-out
without reserving a bridge reply slot. Reject media grants during library
restoration so a delayed grant cannot reopen a closed watch.

Before external playback, wait for the outgoing saves and releases. If a
save has only a journal receipt, cancel the launch and request recovery
for that profile and file. A rejected writer cancels the current attempt
once. A missing reply requires checking the native journal. A later
explicit launch for another file or profile can proceed independently.
Journal completion before a replay can replace the final position.
Tie the next-episode countdown to the video that ended.

For built-in playback, if the save queue is full or recovery takes longer
than three seconds, read committed progress separately. A late reply
must never install a writer for that read-only watch.

### External playback

Require the user-controlled [foreground service](0023-android-background-engine.md).
When it is off, offer the same opt-in as Settings before preloading.
A launch never silently changes the preference. Starting another player,
returning to TorrPlay and closing the player leave the switch unchanged.

1. Settle outgoing built-in saves and releases. Follow
   [ADR 17](0017-player-choice.md#external-player-preload) for preloading,
   Back and Play now. Cancel an abandoned preload, including a late reply.
2. Recheck authorization, torrent state, file identity, foreground service,
   network and activity before dispatch. Issue a random loopback URL for
   GET and HEAD on this file only. Keep credentials private. Bind grants
   to the service generation, expire them after 24 hours and bound the
   outstanding set to 14 external grants, leaving two slots for built-in
   media. Refuse a launch at capacity without evicting an existing grant.
   Allocate the key before HEAD so a lost reply can be revoked.
3. Send Android ACTION_VIEW with the URL and video MIME type. On definite
   failure revoke the grant and cancel the preload. On dispatch or an
   uncertain dispatch reply let the preload expire normally. Close the launch UI.

Dispatch ends TorrPlay's involvement with the external player. Do not
create a viewing, monitor player results or reads for signs of playback,
estimate progress, start an external checkpoint writer or reserve a single
player slot. A new launch may coexist with earlier grants. Ordinary
reader lifetimes and cache rules apply to all range requests. Revoking
access cancels open bodies. Stop, loss of authorization, network replacement
and backend shutdown invalidate the corresponding grants.

Any new public authorization or streaming behavior requires an
[OpenAPI contract](../../api/openapi.yaml) change first. Keep the
player grant local to the Android adapter.

### Packaging and updates

Build and test the APK here. Follow [ADR 13](0013-packaging.md) for release
automation in the successor repository. Pin the JDK, Android SDK, NDK,
Gradle, and Rust build inputs. Include licenses and notices for the client
and native libraries. Use a separate application ID and test key for CI
installs so a test build cannot replace a user's release.

Follow the [development policy](../development.md#development-build-compatibility)
and [ADR 8](0008-database.md#migrations). Use the shared SQLite baseline.
Keep incompatible development data intact and use a fresh directory.
Test upgrades between supported releases once the baseline is frozen.

Before the first public build, reserve the final application ID, back up
the signing key under restricted access, and publish the certificate
fingerprint. For public APK distribution, complete
[Android developer verification][verification] for full distribution in
the Android Developer Console. Verify the publisher's identity and register
the package name with proof of ownership using the release signing key.
Check registration before publishing. Certified devices in regions where
verification is enforced apply it to APKs distributed outside Google Play.
Document Android's advanced sideloading flow for unregistered test builds
where available. Do not rely on that flow for ordinary release installs.

Increase `versionCode` for every release. Users install a
newer APK over the existing app through Android's package installer.
Direct distribution avoids a store dependency but leaves users responsible
for installing updates. A Play release would need a separate decision on
app bundles, signing identity, and cross-channel upgrades.

Run CI on the exact tagged commit and provide a manual build-only run.
Keep release keys out of pull requests. Verify the signed APK and publish
its SHA-256 checksum with the release.

## Validation before release

- Establish the minimum Android and WebView versions with a runnable APK.
  Record the tested floor, target SDK, and supported devices in the
  development guide. Exercise the oldest supported and latest stable
  Android versions, an x86_64 emulator, and physical ARM64 hardware.
  Verify [16 KB page support][pages] for every packaged native library.
- Install, replace, and uninstall test APKs using disposable data and
  compatible schemas. Check signature, data retention, rejection of an
  incompatible database, low storage, and recovery after process death.
- Before public distribution, verify the registered release package on
  a certified device subject to enforcement. Test a direct install and
  a signed update through the ordinary package installer.
- Test cold and warm intents, safe areas, rotation, and English and Russian
  layouts. Use a local seeder to check playback, seeks, network changes,
  memory pressure, and cache limits.
- Lose the token and password with a populated library. Test canceled and
  unavailable device authentication, a busy database, and interruption
  before and after commit. Verify that successful recovery preserves
  persisted data, invalidates old tokens even after setting a new password,
  and keeps unauthenticated loopback requests blocked.
- Switch defaults and restart the app. Exercise Play and built-in Resume from the
  home page, title page, and temporary torrents. Verify one preload and
  one launch, including with a system default, multiple handlers, and no
  handler. Check Back, activity recreation, and one-time built-in fallback.
- Load posters and avatars before playback with and without a password.
  Replace and delete images while reads are pending. Verify placeholders,
  bounded cache use, and URL revocation after sign-out and recreation.
  Check that direct image requests without the bridge secret fail.
- Round-trip a synthetic library near the device limits through the picker.
  Reject oversized input even when the provider omits its length.
  Verify bounded transfer memory, matching bytes,
  retained local credentials, and refreshed profiles and artwork. Exercise
  picker cancellation, revoked URI access, low storage, and partial output.
- Measure peak process memory and disk use on the lowest-memory supported
  device from snapshot creation through export and same-device restore.
  Use libraries dominated by torrent metadata and by large JSON records.
  Verify that an export just within both budgets restores successfully.
  Exceed each budget separately, including an archive that fits the export
  budget but exceeds the restore budget. Expect no archive bytes at the
  destination. Exhaust disk space while the snapshot and ZIP coexist and
  check that cancellation and failure release both files.
- On the lowest-memory supported device, measure peak process memory and
  native allocations from upload through engine recovery with a populated
  library. Exercise valid archives with large, highly compressed
  `backup.json` documents and others dominated by torrent metadata.
  Test just below and above the restore budget. Verify that admitted
  restores stay within budget and survive reopening. Rejected restores
  must leave the original library usable, release temporary resources,
  and allow a smaller restore without restarting the app.
- Restore malformed and oversized inputs from a provider with no reported
  length. Verify rejection without library changes. Interrupt a valid
  restore before and after commit. Check that the app never resubmits it,
  handles delayed readiness, and reports a required restart.
- Stall the commit before database replacement, disconnect the upload
  client, and recreate the activity while `/readyz` still returns `200`.
  Verify that the old library stays hidden. Release the commit and check
  that only the restored library appears after recovery. Repeat with a
  failed write and verify that the original library returns.
- In the bundled WebView, seek in a local MKV with embedded subtitles and
  switch to an alternate track that requires decoded audio. Check audible
  output, subtitle timing, and JavaScript access to `Content-Range` on
  `206` and `416`. Reject an unrelated origin and a missing grant. Verify
  that preflights leave reader counts unchanged.
- Select a separate subtitle file at 16 MiB and verify that only its own
  grant can read it. Reject a file one byte larger without a content read.
  Switch tracks during a read and verify cancellation, rejection of the
  old grant, and absence of stale cues.
- Test the release APK on the oldest supported Android version, including
  a pre-37 device if supported. Verify loopback playback and denial of
  cleartext WebView requests to a non-loopback test host. Use a player
  that refuses HTTP and one that sends only `HEAD`. Verify bounded cleanup,
  unchanged progress, and a working built-in playback option.
- Launch twice, seek after a long pause, rotate, lock the screen and return.
  Verify no launch on return, no viewing, no external checkpoint and one
  service notification. Stop the service and verify both grants and
  existing streams cease to work. Test canceled opt-in and missing handlers.
- For the built-in player, kill the process after a committed save before
  confirmation. Verify identical replay, ordered final samples and
  preservation of a concurrent clear. Test journal failure and recovery.
- Restore a populated library on a metered network. Verify no peer traffic
  before consent, lazy registration after consent, and suspension of
  unrelated disk transfers during background playback. Verify that manual
  pauses survive restart.
- From another app on a fresh install, try the private listener for
  password setup, recovery and direct media access. Repeat after password removal
  and with stale credentials after restart. Require denial in each case. Verify
  that untrusted WebViews cannot invoke the bridge, authorized WebView
  playback can seek, and grants fail for sibling files and after Stop.
- In both the initial and recreated trusted WebView, verify that child
  frames are blocked. In a test page that permits frames, try privileged
  calls directly from same-origin and cross-origin frames through the message
  listener and Wry IPC. Only the trusted main frame may perform the action
  through the listener. Verify that missing listener support fails closed.

If the transfer lifetime or access controls fail these tests, revisit
external playback before shipping this application. A client connected to a
separate server would avoid local background transfers but would require
users to operate that server.

[pages]: https://developer.android.com/guide/practices/page-sizes
[service]: https://developer.android.com/develop/background-work/services/bound-services
[exit]: https://docs.rs/tauri/latest/tauri/struct.ExitRequestApi.html#method.prevent_exit
[verification]: https://developer.android.com/developer-verification/guides
[frames]: https://developer.android.com/reference/androidx/webkit/WebViewCompat.WebMessageListener
[prompt]: https://developer.android.com/identity/sign-in/biometric-auth
[picker]: https://developer.android.com/training/data-storage/shared/documents-files
[network]: https://developer.android.com/privacy-and-security/security-config#localhost
