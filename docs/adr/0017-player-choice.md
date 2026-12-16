<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

# 17. Choose a default player for this device

- Status: accepted
- Date: 2026-11-28

## Context

The built-in player in [ADR 11](0011-web-client.md) resumes from profile
progress, preloads the file, and offers the next episode. The Linux GPUI
player runs in a separate window and uses mpv to play the same HTTP
content. It supports seeking and embedded audio and subtitle selection.
The spike added **Open in GPUI** to the watch page after the built-in
playback flow has started. People who know they want GPUI should be able
to choose it before that flow starts. People who discover a playback
issue after pressing Play need a way to switch.

## Decision

Add **Default player** under playback settings in the trusted local
desktop window. Store the choice and any selected application in that
desktop installation. The initial default is **Built-in player**.
Remote sessions offer **Default player** for the supported choices and
store a separate preference for each server origin. Use ADR 15's
[inheritance and fallback rules](0015-remote-service-client.md#play-in-torrplayer).
Backward compatibility with earlier TorrPlay Rust builds is out of scope
until the first public release.

| Choice | Behavior |
| --- | --- |
| Built-in player | Plays in TorrPlay with profile progress and next-episode handling. |
| TorrPlayer | Plays in a separate window. Offer it when the desktop shell detects the companion executable and a supported display. |
| Installed player | Opens the application the user selected with the system's application picker. Show its name in Settings and let the user change or clear the selection there. |

Use **TorrPlayer** in the chooser and as the external window's
title. In Settings, describe it with **Opens in a separate window**.
Use GPUI and mpv as implementation names in technical documentation.

In a local window that offers TorrPlayer, **Playback and cache** includes a
collapsed **Advanced** disclosure below the player controls. The
**TorrPlayer buffer** setting offers **Standard** (5 s / 64 MiB),
**Larger** (10 s / 96 MiB), and **Largest** (15 s / 128 MiB).
Standard is the default. Save the choice per device and apply it to the
next local TorrPlayer launch. Remote launches use Standard by default.

Match the built-in player's experience in TorrPlayer as closely as
the platform allows. Keep control icons, placement, overlay visibility,
and playback interactions consistent so viewers can switch players
without relearning the controls.

Use the client design system from [ADR 11](0011-web-client.md) for every
player choice and recovery control:

- Match the adjacent playback action on title heroes. Keep the chooser's
  popup above neighboring cards and dialogs.
  Align it to the button's left edge when it fits, and keep it inside the
  window near the right edge. Use the same surface, spacing, and
  44-pixel minimum option height as the built-in player's track menus.
- Align the default-player field and its help text with the playback
  settings rows. Use a secondary button for the application picker and
  keep the selected application's name next to it. The picker and native
  installer follow the platform's appearance.
- Use the watch page's status and alert styles for launch and progress
  messages. After the viewer chooses a player, use the same glass
  **Play** or **Resume** button for switching and recovery. Keep the
  watch header's chooser and focus behavior when playback fails.
  Use the same native confirmation as other navigation guards when a viewer
  must stop an installed player before starting built-in playback.
- Keep the player's dark surfaces, scrims, and accent colors. In both
  players, put Back 10 Seconds and Forward 10 Seconds immediately beside
  a larger, rounded accent Play/Pause button in the center. For ordered
  episodes, put Previous Episode and Next Episode at the ends of the
  same row. Adjust button sizes, icon sizes, and gaps to the usable width
  and height of the player. Use the compact proportions when either
  dimension is tight. Scale the side buttons from 44 to 56 logical
  pixels and Play/Pause from 56 to 72 logical pixels. Keep Play/Pause
  centered and larger at every size. The local X11 child-window fallback
  puts the same actions in a centered footer row with 44-pixel buttons.
- In both players, give the seek bar its own row. Put elapsed time at
  its left end and total duration at its right end. Keep volume, audio
  and subtitle track selection, and fullscreen on a separate row below
  the seek bar at every window width. Match the built-in title hierarchy,
  seek track and thumb, and track menu rows. Show track labels on a wide
  window and use icons when space is limited.
- Match the main Linux title bar's height, colors, and window controls
  in TorrPlayer. Use the main app's theme at launch. The window manager
  supplies the title bar on X11 when client-side decorations are
  unavailable.

In Settings, offer the application picker whenever the desktop supports
picking and launching an app. Users can open it before selecting their
first app or after the saved app becomes unavailable. Save the selected
application identifier locally. **Remove from settings** clears that
selection and switches the default to the built-in player if the
installed player was the default. The playback chooser offers the
**Installed player** choice under the saved application's name when the
app can launch with a media URL. Launch that app explicitly so the choice
works independently of the system's default handler for web links.

### Availability

The web version uses only the built-in player. It shows neither the
**Default player** setting nor a player chooser.

The first desktop rollout is the standalone Linux application. It offers
GPUI when the companion is available on X11 or XWayland. The standalone
macOS application offers bundled TorrPlayer and installed-player
selection in the universal macOS 15+ package. The separate Apple Silicon
and Intel packages for macOS 26 or later also bundle TorrPlayer. The Windows
x64 and ARM64 standalone installers offer TorrPlayer as an optional
component. The Windows Service
MSIs offer the same companion to clients connected to the local service
over loopback. Both editions can also launch a user-selected
Windows executable that opens M3U playlists, regardless of whether the
TorrPlayer component is installed. The shell opens a temporary playlist
with the selected executable. When connected to the service over loopback,
Debian and Fedora desktop service clients offer TorrPlayer on X11 and
XWayland and the Linux installed-player picker. Native playback in a
local service client uses a private loopback relay that checks each
upstream TCP connection before sending credentials. Linux accepts the
service account and the client's own user under its local-service
ownership rule. The Linux relay also
checks that each incoming connection belongs to the client's user. Each
player receives a relay URL scoped to the file. Remote windows use the same
in-page controls for the built-in player and TorrPlayer. The desktop
accepts remote playback through [ADR 15's scoped IPC bridge](0015-remote-service-client.md#local-integration).
The service authorizes the handoff for the web session's active profile,
and the desktop supplies a file-scoped relay.
Service-only installs have no player dependency.

The local flow accepts an explicit playback action from the trusted local
window's top-level page. Its media URL must belong to that window's
configured TorrPlay origin. The desktop chooses the saved application
identifier. Remote launch uses only the bundled TorrPlayer and a grant
from the connected service. The remote bridge trusts the approved top-level
origin to request playback as [ADR 15](0015-remote-service-client.md#local-integration)
describes. The desktop constructs its media URL and controls the executable
and command arguments in both flows.

### Launch and recovery

Explicit playback actions use the saved default unless there is a
one-time choice for that action. This includes **Play**
and **Resume** on titles and files, episode actions on title pages, Home's
**Up next**, **Play now** after adding a torrent, and the explicit play
action at the end of an episode. Direct links to `/watch`, history navigation,
reloads, and the built-in player's next-episode countdown use the
built-in player and leave the saved default alone. For temporary
torrents, the [passive watch-navigation rule](#temporary-torrent-grace)
also applies. If TorrPlay has a pending native launch, a GPUI session, or
an outstanding installed-player handoff, passive navigation can open
the watch page. Starting playback there requires choosing a player and
pressing **Play** or **Resume**. This follows the switch rules below.

Previous and next episode buttons inside a player stay in that player.
They preserve fullscreen and leave the saved default alone. Switching
from the built-in player to an external player exits built-in fullscreen
before opening the other player. Double-clicking the video background in
TorrPlayer enters or exits fullscreen when the renderer draws into the
player's surface.

When multiple players are available, show the saved player's name in a
dropdown beside the title's primary **Play** or **Resume** action,
including the featured title on Home. Choosing a different player shows
that player's name and waits for **Play** or **Resume**. The next
activation uses the choice once and returns the dropdown to the saved
player. Canceling confirmation to stop an installed player preserves the
choice. Leaving the page discards an unused choice. Individual episode
and file rows use the saved default.
On the watch page, the dropdown shows the current or selected player.
It shows **Choose player** when the active player is unknown, including
when an installed player still requires stop confirmation. While the
built-in player is open, its name appears as an option only after another
player is selected, so the selection can be canceled.
Selecting an external player reveals a separate playback action. After a
successful launch from this action, return to the title page. During
recovery, keep the chooser available even when only the built-in player
is available. The action follows the same desktop launch and progress
handoff rules. Escape, Back on a remote, or a selection closes the chooser
and restores focus to its trigger. The chooser uses the client's English
and Russian labels and follows its keyboard and remote navigation conventions.

The desktop shell reserves an external launch before the client exits
fullscreen or releases the built-in playback and preload. For a new
launch, settle the outgoing built-in handoff and complete the
[preload step](#external-player-preload) before dispatching the player to
the OS. For ADR 15 remote launches, the web UI settles the outgoing player
and asks the desktop to prepare its reservation. The desktop owns preload
and its cancellation during preparation. Only final dispatch starts the
player process. A reservation the client abandons expires. Identity changes
and shutdown invalidate any uncommitted reservation. Show that a launch is
in progress and require a new action for a different playback request after
the launch resolves. While the reservation or GPUI startup is pending,
opening or reloading the watch page can show it without starting the
built-in player or its preload. Once a GPUI session exists, repeated
requests for the same launch share its startup result. A request can also
join a pending installed-player launch when the application, file,
profile, and sign-in match. Only the original request performs the
handoff. Joined requests share its result or cancellation. The shell
clears the pending state when the GPUI session reports ready or the
installed-player handoff is recorded. On failure or cancellation, clear
it once the shell knows the launch cannot still start, then let the
viewer choose a player for the next attempt.

Bind the pending launch to its originating authentication session and
profile. The client includes the native generation in each launch request
so a queued command cannot adopt a later identity. Invalidate pending work
when signing out, establishing or replacing a sign-in in Security Settings,
detecting that the current sign-in is invalid, switching profiles, or
shutting down. Cancel work that has yet to dispatch. For an in-flight GPUI
launch, cancel and reap the process, ignoring late readiness.

Both desktop paths serialize the final identity check and OS submission
with ordinary invalidation. On Linux, GIO application lookup runs outside
the dispatch lock. The synchronous GIO call spawns the process or queues
the D-Bus request before returning, and the app can act on that request
later. On macOS, bound the wait for Launch Services and withdraw the
playlist when acceptance is unknown. Keep an outstanding handoff when
GIO reports successful submission or when macOS accepts the launch or
cannot rule out acceptance.

On shutdown, settle pending launches before stopping the local server.
A stalled Linux GIO call can delay ordinary shutdown. A second termination
signal lets shutdown proceed and rejects launches that have yet to pass
the final identity check. A call that already passed the check can still
submit if it resumes before the process exits.

For GPUI, startup succeeds when the player confirms that it loaded
the media and resolved the requested starting position. On an explicit
failure, early exit, or startup timeout, cancel and reap the GPUI
process before allowing another playback attempt. Ignore readiness
from a canceled launch. For an installed player, the shell reports the
result of the platform launch call. A later decoder error may only be
visible in that app, so keep the player chooser available in TorrPlay
after an external handoff. Unavailability or a launch failure
leaves the saved default in place.

Each desktop window owns at most one GPUI session. The local and remote
windows can play independently, even when connected to the same origin.
If that window's GPUI session is already playing the file for the same
profile and sign-in, bring the player forward. A new session or switch
away from GPUI closes and reaps that window's old session before starting
playback. Keep GPUI open when the user leaves the watch
page. When its originating authentication session ends or is replaced,
stop starting progress saves and close and reap GPUI. Any already
submitted saves remain subject to the recovery rules below. On desktop
shutdown, request a final position, give the save a bounded chance to
finish, and reap GPUI before stopping the local server.

Keep outstanding handoffs in the desktop shell for the current run so
they survive page navigation and reloads. Before starting another
playback action, ask the viewer to confirm that they have stopped the
external playback. Confirmation clears the handoff and proceeds with
the requested action. Canceling leaves the handoff outstanding and
starts no playback. Start a new desktop run with no outstanding
handoff. The local server stops on desktop shutdown.

### Playback handoff

A direct external launch prepares the selected file through the shared
[preload step](#external-player-preload) and hands its content URL to
the player. When authentication is required, issue a torrent-scoped
playback token for that launch with a lifetime of at most 24 hours. The
web client requests a library-wide grant with the same 24-hour lifetime.
Keep the API access token in TorrPlay. Keep the playback URL and its
token out of TorrPlay's logs and persisted settings. When the user
retries after expiry, issue a fresh token.

GPUI resumes at the profile's saved position. A local switch from the
watch page can pass the current position directly. Remote playback uses
the position confirmed by the service. Bind the playback session
to the server origin, profile, file, and authentication session at
launch. TorrPlay retains ownership of progress while GPUI is open,
including after the watch page closes. It serializes periodic, completion,
and close saves through the existing file progress API. Use the
same identity the server uses for progress. For a temporary torrent
that includes the info hash and file ID. Re-adding it under another
torrent ID or promoting it must preserve any unresolved write status.

Initialize the GPUI writer's `viewed` flag from saved profile progress.
Use `false` only after confirming that the file has no saved progress or
that the saved progress is unviewed. Like the built-in player, send the
current flag with each save and use the flag returned by the server for
subsequent saves. The server applies its existing completion rule when
a save reports a position at or past 90% of the duration. After a handoff
or recovery, seed the next writer from the latest confirmed server
progress before it saves. Replaying a viewed file preserves its viewed
status.

In TorrPlayer, **Previous episode** and **Next episode** follow the
built-in player's order of numbered videos. Metadata order breaks ties
between episodes with the same number. A switch stays in the same
window. The desktop saves the outgoing file's position, obtains a fresh
playback URL, and recovers the incoming file's saved position. Progress
reports identify which episode load produced them, so a report from the
outgoing file cannot affect the incoming file.

When the current playback reports a successful end of file, save its
final valid position and duration through the same progress writer,
even if the GPUI window stays open. Capture the sample before the player
clears its position or duration. Treat each completion as one logical save
and prevent a later close from overwriting it with an earlier or reset
sample. Keep a journaled terminal sample until the server confirms the
save or newer progress supersedes it. If a response is lost, compare the
recorded revision with the current snapshot under
[ADR 15's recovery rules](0015-remote-service-client.md#progress-saves-and-recovery).
Retry a journaled completion after a restart or a switch away from the
finished file, without further samples from the player. If an older save
still occupies the journal and the viewer switches away before the desktop
can record the new completion, keep an unconfirmed-progress warning for
that completion. If the viewer starts a replay, resume periodic saves
with the confirmed viewed flag. Stop, cancellation, and playback failure
can save the last valid sample under the usual rules.

On a switch, stop the outgoing player's periodic saves, capture its
last known playback position, and wait for its pending saves and final
save to settle before enabling writes from the incoming player. Bound
that wait. Use [ADR 15's progress snapshots and revision checks](0015-remote-service-client.md#progress-saves-and-recovery)
for TorrPlayer launches that save profile progress, including a one-launch
override. Only a pending final native position or completion is durable.
On restart, retry it if the server still has its expected revision.
Otherwise use the latest committed state. If a live watch cannot confirm
its own write and the revision has advanced, suspend saving for that watch.
Deleting an idle temporary torrent preserves the recovery state for a
re-add. [Expiration of saved temporary progress](../lifecycle.md#retention)
advances the revision, so an older sample cannot restore expired progress.
Resolve retained completions before clearing their records.

For a handoff initiated on a local or remote Watch page, settle outgoing
progress and release the built-in reader and preload before native
preparation. Remote TorrPlayer resumes from the selected profile's latest
committed progress after recovery. A failed launch leaves the Watch page
available for recovery. Ignore playback events from superseded sessions or
sessions whose originating authentication is no longer current.
A later profile selection never retargets an existing session's saves.

Direct desktop launches follow the server's standard temporary-torrent
retention rules. An open player window or pending handoff gives no extra
retention while no response is streaming. An
[application viewing](../lifecycle.md#viewings) keeps its final estimate
readable until its own expiry after torrent removal.

Installed players receive a content URL. A standalone launch includes the
scoped playback token when the server requires one. Local Linux and Windows
service client launches use the file-scoped loopback relay URL. On macOS
the native picker selects an application bundle that declares M3U support,
and Launch Services opens a private playlist in that application. Windows
opens a private playlist with the executable chosen in the file picker.
TorrPlay removes the playlist when the viewer confirms playback stopped
or TorrPlay exits. On Windows, invalidating the playback identity also
removes the playlist. The Linux and Windows service clients release the
relay URL on those same events. If Launch Services does not confirm the
open in time, TorrPlay removes the playlist and still asks the viewer to
stop any external playback before switching.
A moved or removed application must be selected again. TorrPlay sends
no resume position and preserves its previously saved progress. The
installed app controls where playback starts.
Applications may reuse a running process, so TorrPlay can
reliably observe neither playback position nor the end of that playback
session. Desktop generic launches therefore leave application viewings
and estimated progress to integrations with a reliable return signal.
The planned Android handoff in [ADR 11](0011-web-client.md#flows) uses the
existing [application-viewing API](../lifecycle.md#viewings). Settings
explains the desktop behavior, and the primary action says **Play** when
this choice is the default.

#### External-player preload

Use one preparation policy for TorrPlayer and installed-player launches
where [availability](#availability) permits them. The client that owns
the launch uses the existing [file preload API](../lifecycle.md#preloads)
with its own API credentials. The external player receives the usual
content URL. The launch uses no built-in media element or reader.

The owner of a new explicit launch creates one preload after reserving
the launch and settling any outgoing built-in playback, including its
progress save, reader, and preload. The TorrPlay desktop uses its shell
reservation. Keep the existing timeout for acknowledging the reservation
and settling the built-in handoff. Start the bounded preload phase after
that handoff completes. The shell stops an existing TorrPlayer session
that is being replaced during dispatch, before starting the new player.
Other clients can use their own pending-launch state. Choosing a player
sets up the next explicit playback action. Passive Watch navigation
follows the [launch and recovery rules](#launch-and-recovery). Bringing
forward an existing TorrPlayer session reuses its current playback.

Use the file's head and tail for installed players, which choose their
own starting position. For TorrPlayer, use `offset_bytes` when the
requested starting position has a usable byte offset. Otherwise use the
head and tail. Use the existing preload expiry. A valid preload can
resume a torrent in grace through normal playback admission.

Follow the [built-in player's preload behavior](0011-web-client.md#flows)
for an external launch. Wait for the preload to reach `ready` before
dispatching the launch. Show the same full-screen preload view as the
built-in player while the current page stays in place. **Back** or
Escape cancels the pending external launch. **Play now** skips the wait.
Bound the wait for preload creation and use the preload's `expires_at`
as the deadline for readiness. If creation fails, the creation wait
expires, a preload status request fails, or the preload fails or expires
before it is ready, stop waiting and check whether playback can proceed.
The status API can report the same `404` when a preload is gone and when
its torrent or file was removed.

Before submitting the launch, including after **Play now**, read the
torrent, its configuration, and the selected file on the originating
server. Require current authorization, readable file metadata, a
configured `desired_state` of `started`, and an `observed_state` that
permits playback. A torrent in grace can pass this check. A failed
torrent blocks launch even when its file metadata remains available.
If the checks fail or cannot finish within the dispatch window, use the
existing recovery flow. Keep creation, polling, and metadata checks
outside the lock that orders the final identity check and OS submission.

Stop polling when the wait ends. **Play now** lets preload creation or
download continue during handoff. The player's first content request
follows normal playback admission if a preload is still resuming the
torrent from grace. It can briefly wait for that transition. Use one
POST and one launch attempt, including when the creation reply arrives
late. Keep the same reservation valid through the bounded preload phase
and a dispatch window of the usual reservation lifetime starting when
preparation ends. This gives the owner time to dispatch even when
preparation ends at its deadline. Joined requests share the owner's
deadlines and launch result, including when the wait exceeds the ordinary
reservation lifetime. Polling and joining do not extend either deadline.
Abandoned reservations expire, and identity changes or shutdown
invalidate them before dispatch.

If the launch is canceled, superseded before submission, or definitively
fails, attempt to cancel its preload on the originating server while its
credentials are still valid. A late creation reply provides the ID for
that cleanup. Let the preload expire if the response is lost, credentials
are no longer valid, or cancellation fails. After submission succeeds
or may have succeeded, let the preload expire as usual. OS acceptance
alone does not confirm the player has started reading the file.

### Temporary-torrent grace

Keep the playback URL usable during the configured
[grace period](../glossary.md#lifecycle-and-storage) after a temporary torrent
goes idle. Expose `temporary_grace_seconds` in server Settings and the
Settings API. Accept whole seconds from 0 to 86,400 (24 hours) and default
to 1,800 seconds (30 minutes).

Read the effective grace duration when claiming the idle transition.
With a duration of zero, use ordinary idle removal. Otherwise, set the
deadline from the start of the pause transition. Changes to the setting
apply to future idle transitions. Torrents already entering or in grace
keep their deadlines, including when the setting is changed to zero.

At the existing idle timeout, use validated metainfo already retained by
the server or available from the engine. This check does not start or
wait for peer retrieval. Grace applies to a healthy registration with
complete metainfo. Use ordinary idle removal for a torrent that has
already failed or is still waiting for metadata. Keep the existing idle
clock regardless of whether a client has read its viewing.

At idle timeout, pause the registered torrent, release its readers and
preloads, and wait for old writes and piece-completion callbacks to
settle or prevent them from modifying the cache and completion map.
Release pending allocations and partial pieces, including pieces still
being hashed.
Order pause with piece completion. The cache must record verification
before the engine marks a piece complete. If pause wins, prevent the old
callback from publishing completion. If completion wins, let it finish
before pause transfers storage ownership. Invalidate completion as
pieces are evicted so the engine can download them again.
Confirm that the engine is paused, its completed pieces are all marked
missing, and the torrent has no pending allocations or resident pieces
before publishing grace or allowing in-place resume.
Reusable buffers in the shared pool remain charged under the usual cache
rules. If the server cannot confirm these conditions within the bound,
use ordinary removal with tracked cleanup.

Keep the engine registration so playback can resume it in place. Keep the
torrent and file IDs, source, library fields, and poster. Keep source
data out of logs and backups.

Report `in_grace` as the `observed_state` in torrent responses and use
the same value in observed-state filters, totals, and metrics.
Lookups, file links, the poster, and duplicate checks
continue to use the retained record. Statistics after pause and eviction
show zero connected peers, transfer rates, and completion, all-zero
piece bitfields of the known size, and no readers. Keep the download total
across pause, resume, and promotion, counting each period of activity
once. Reloading a persisted record on restart or backup restore starts
its torrent counter at zero.

The client sets `desired_state` in the torrent configuration.
`started` allows playback to resume the engine on an eligible request.
`paused` blocks playback until the client sets `started` again. Both
values can coexist with `observed_state: in_grace` while the server keeps
the engine idle. In grace, **Pause** and **Resume** update the desired
state and its configuration ETag without starting the engine or resetting
the grace clock. A playback request with `desired_state: paused` receives
`409 lifecycle-conflict`. If the engine registration fails while in
grace or during resume, use ordinary removal with tracked cleanup.

#### Playback admission

An authorized content `GET` that would open a reader or a valid explicit
preload request can reopen the same file. Do the usual authorization,
file, playback-state, conditional, range, and applicable viewing checks
before trying to resume. Lookups, duplicate checks, `HEAD`, `304`, and
requests rejected before a resume attempt leave the record in grace. `HEAD`
uses retained metadata and does not wait for pause or eviction. Listing
preloads for a grace record returns an empty collection. An old preload
ID returns `404`.

Direct watch links, history navigation, and reloads wait for **Play** or
**Resume** for temporary torrents, even when the lookup sees a live
attachment. Apply this in the browser, desktop, and standalone demo.
Opening the chooser leaves playback idle. A built-in next-episode
countdown can carry playback intent into its next navigation while the
session is active. A reload or later visit needs a new playback action.

The first eligible request resumes the registered torrent in place.
Competing requests wait within a bound, then recheck eligibility.
Order **Pause** and **Resume** configuration writes with engine resume
and playback admission. Recheck `desired_state` before resuming the
engine and again in the same step that publishes the first stream's
reader and activity guard or the new preload. If **Pause** wins before
publication, reject the request with `409 lifecycle-conflict` and settle
any provisional resume before acknowledging **Pause**. If admission
wins, leave grace and apply ordinary **Pause** behavior to that playback.
If the request fails or is canceled before admission, return a healthy
registration to grace only after confirming the same pause and eviction
conditions. Keep the original grace start. After successful admission,
use the ordinary idle clock, including the latest stream end or preload
creation.

Keep the existing playback grants and application viewings subject to
their own expiries. Creating a viewing can use retained file metadata
while the torrent is paused. Reuse a completed seek index when it is
still cached. An interrupted index read can retry after resume. Bind
engine callbacks, indexes, and progress to the playback activity or
viewing that produced them so late results cannot affect later playback
or a restored record with the same public ID.

#### Expiry, cleanup, and capacity

Remove an eligible grace record on the first retention sweep that
claims it at or after its recorded deadline. The sweep runs every 10 seconds,
so an otherwise idle record can remain available until the next sweep.
Explicit deletion, capacity eviction, and restart can end grace sooner.
After removal, the old URL returns `404` after the usual authorization
checks. Remove the record from listing results, counts, and duplicate
matches and update affected validators. The watch page or TorrPlayer
session offers **Add** after a lookup confirms removal. **Add** opens the
standard form and asks for the source again. An authorized desktop retry
can request a fresh playback grant if the torrent still exists.

Order admission, desired-state changes, expiry, capacity eviction,
deletion, and promotion under per-torrent coordination. Recheck the
record's identity, retention, and activity when claiming a candidate.
Perform engine work outside broad application locks. If pause or
eviction cannot finish within the bound, retain ownership of the
registered torrent and its resources through removal and cleanup. An
otherwise valid request blocked beyond the wait bound receives retryable
`503 engine-unavailable`. Include `Retry-After` when the server knows
the retry time.

Final removal unregisters the torrent. Retain the cleanup handle until
teardown is confirmed even if the public record is gone or the HTTP
client disconnects. Block admission for the same info hash in either
retention mode while teardown remains unconfirmed. Charge the temporary
slot and any buffers still held through teardown.

Before making room for an add, validate the incoming source and check
the info hash for an existing record, an add in progress, or unconfirmed
cleanup. A duplicate or an add still blocked after the bounded wait
leaves all eviction candidates in place. Check and claim an available
hash in the same per-hash order as competing adds and removal, for both
temporary and persisted torrents. Claim it before reserving eviction
victims and hold the claim through registration or rollback. Unconfirmed
teardown retains its cleanup reservation.

Use the existing shared temporary-torrent limit for active torrents,
grace records, and pending temporary entries, including slots charged to
cleanup. When a temporary add needs room, prefer the oldest eligible
grace records, then use the existing idle eviction order. Reserve enough
eligible victims before removing any. Never evict a streaming or
promoted torrent on the basis of an earlier scan.

Keep the paused torrent's cache layout registered. Its known piece
length continues to constrain cache shrink through the existing
memory-storage check. Order that check with metainfo publication and
provisional memory admission. Reject an incompatible shrink with saved
and effective capacities unchanged. Preserve the
[disk storage exemption](0009-disk-storage.md#disk-torrents-and-the-piece-cache).

#### Promotion and backup restore

For promotion, validate the configuration ETag and use the existing
engine registration to run disk preflight if requested. Recheck
eligibility and the ETag, then claim promotion immediately before the
existing transaction that stores the same ID, configuration, poster,
and progress. If expiry wins first, return `404` without queuing the
write. Once promotion claims the write, the server owns it through
settlement and expiry waits for the outcome. A failed write leaves the
torrent paused with its original grace start. If expiry became due
during the write, remove the record after failure.

Commit promotion with memory storage still in effect. If the request
also selects disk storage, store `disk` as the configured target in the
same transaction as promotion. The response acknowledges that committed
configuration. Apply the persisted desired state before starting the
pending disk transition. For a torrent configured to stay paused,
confirm the paused engine state. After restart, the existing transition
recovery uses the difference between the configured target and the
storage mode in effect to recover a committed disk request.

If applying the desired state fails after commit, keep the library entry
persisted in memory and report `failed` on the torrent resource so the
viewer can use **Retry**. If a disk transition was pending, roll the
configured target back to memory under the existing storage failure
rules and report the disk target and cause in `storage_failure`. A
completed rollback lets the viewer request disk storage again after
recovery. Until rollback is durable, keep the target pending and block
the transition while the engine is failed.

Keep [backup restore](../lifecycle.md#backup-and-restore) commit-first.
One restore owns the admission gate after validation. Before the write,
block new work that could change the engine, disk data, or records being
replaced. Drain conflicting work outside the write lane within a bound.
Ordinary lookups remain available during preparation using metadata and
status already published before the lookup. They do not record new
metainfo or engine observations while the gate is held. Before publishing
a delayed observation in memory or in the store, recheck the restore
gate and the identity of the record and engine registration that
produced it. Discard the result if restore replaced either one, including
when the restored record uses the same torrent ID. During preparation,
deleting a viewing returns `503 engine-unavailable`. The server owns
preparation and the write through settlement, including if the requester
disconnects. If preparation aborts or the write fails, release the gate
and leave temporary records in place.

After a successful write, mark the server unready, invalidate old
playback and callbacks, and remove temporary records, including grace
records. Cancel old playback and confirm teardown of old attachments,
including private cleanup, before admitting restored records. Preserve
the existing disk-directory rules. The write still returns `204`. If
teardown cannot be confirmed within the bound, leave the server unready
and report through `/readyz` that the backup committed and a restart is
required. Reject stale admissions against replaced records even when IDs
match. Backups exclude temporary records. A restart clears grace.
Include `temporary_grace_seconds` in `Backup.settings`. An explicit zero
round-trips, and an omitted value uses the default.

Before implementation, update [OpenAPI](../../api/openapi.yaml) and the
[lifecycle documentation](../lifecycle.md) for grace visibility, content
and preload admission, grace statistics, the grace duration setting,
cleanup errors, cache validation, promotion, and restore readiness.
Include the setting in the web app's server Settings and mirror it in
the standalone demo. Update the
[web client ADR](0011-web-client.md), the
[temporary-torrent acceptance cases](../acceptance.md#temporary-torrents),
and viewing case VWG-07. Broader transaction changes for persisted adds,
duplicate metadata supply, and Pause are separate decisions. Existing
paths still honor cleanup reservations and restore ownership.

### Linux packages

Extend [ADR 13](0013-packaging.md) for the standalone Linux application.
The Debian package installs the GPUI companion and its video surface
helper next to TorrPlay and depends on the distribution's mpv and libmpv2.
The AppImage carries both runtimes, the helper, and the applicable
notices. Publish the matching mpv source archive alongside the AppImage.
The desktop shell checks for the companion when reporting player
availability and before launching it. The companion uses the helper
beside it to render the video and overlays in one window.
Local development builds without a helper can still use the X11 child
window renderer and the adjacent or system mpv executable.
The surface helper preserves the video's display aspect ratio and
rotation before compositing subtitles. Software frames have a maximum
long edge of 1280 pixels and a maximum short edge of 720 pixels.
These additions apply to the standalone application's Debian package
and AppImage.

### Windows installer

The standalone x64 and ARM64 NSIS installers offer TorrPlayer as an
optional component. The installers follow
[ADR 13](0013-packaging.md#the-application). Leave it unselected on fresh
installs. Interactive upgrades preselect the installed state and let
users add or remove the component. Quiet upgrades preserve whether the
component is installed. Install, update, or remove the companion and
its private playback runtime together. The player chooser offers
**TorrPlayer** only when the component is installed and available.

## Alternatives

- Keep player choice on the watch page alone. That provides a recovery
  action, but always starts the built-in flow first.
- Prompt on every Play. A default plus a separate explicit chooser lets
  repeat playback stay a single action.
- Switch automatically when a browser codec fails. An explicit recovery
  action keeps errors visible and lets the user decide when to open a
  separate window.

## Spike findings

The probes used synthetic media and disposable state in the player
spike worktree.

- **Progress recovery.** A loopback HTTP and SQLite prototype resumed
  saving in a fresh client process after an unsent request or a commit
  whose response was lost. It also rejected an old request delivered
  after a newer save. Recovering the position and advancing a write
  generation in one transaction made later writes from the old
  generation stale. The prototype used its own protocol and a synthetic
  progress key.
- **GPUI handoff.** On GNOME XWayland with software Vulkan, the real
  GPUI/mpv player resumed a synthetic HTTP stream, emitted periodic
  position samples, and reported a final position on window close. The
  probe verified that GPUI reaped mpv and that a WebKit media fixture
  resumed at the reported position. The harness supplied the playback
  coordinator and progress server.
- **GPUI episode navigation.** With three ordered fixtures, the GPUI
  probe switched to previous and next episodes in the same window,
  saved and restored positions per episode, and reaped the outgoing mpv
  process. The harness supplied the order, URLs, and resume positions.
- **GPUI surface and overlays.** On GNOME XWayland with software
  Vulkan, an opt-in libmpv helper copied 640 × 360 software-rendered
  frames to GPUI. GPUI drew the video, series and episode header,
  centered transport buttons, and bottom bar on the same surface. The
  probe verified that mouse movement reveals all three overlays and
  that they hide together after two seconds of inactivity during
  playback. They stayed visible while paused or dragging the seek
  slider. The probe exercised pause, resume, seek, and episode
  switching in the same window, and verified that the header kept the
  series title and updated the episode label. A run with synthetic
  tracks showed the audio and subtitle icons in the **TorrPlayer**
  window. The harness supplied the title, episode metadata, and stream
  URLs. The surface helper was opt-in in the spike. The Linux packages
  install the helper so TorrPlayer can use the same layout with
  TorrPlay's episode metadata and progress recovery.
- **Linux installed-player picker.** On GNOME, the GTK/GIO probe saved
  the selected app's ID, relaunched it with the full stream URI despite
  a different system HTTP handler, and detected when the saved app
  disappeared. The same probe ran from a minimal AppImage using the
  host GTK/GIO libraries and a synthetic app.
- **Original Windows and macOS spikes.** Both NSIS fixture versions
  compiled using placeholder companion and runtime files. The Windows GPUI
  cross-check stopped at a missing compiler and the macOS check stopped at
  a missing Rust target. See [current Windows verification](#macos-and-windows-verification)
  for native builds and installer upgrades.

## Verification

Run the following checks against TorrPlay's implementation.

Verify that browser playback uses the built-in player and that the
browser shows neither **Default player** nor a player chooser, including
after a playback error.

Test native availability in trusted local windows. Verify that the approved
top-level remote page can launch TorrPlayer through the playback bridge
with a valid service-issued grant, as specified in
[ADR 15](0015-remote-service-client.md#implementation-and-verification).
Verify rejection of requests from subframes. Exercise defaults, one-launch
overrides, passive navigation, focus, startup failures, and expired grants.
Verify that the watch-page
chooser uses the shared handoff during playback and after an error,
and that the old fragment route cannot launch the player. Verify that
opening the watch page while an external player is active waits for
explicit playback. Test repeated Play, competing playback requests, and
watch-page navigation and reload while OS acceptance is delayed. Verify
that acceptance creates one handoff and rejection allows fallback.
Test sign-out before dispatch and while awaiting OS acceptance. Verify
that an accepted installed-player launch remains outstanding and that
an invalidated GPUI launch is reaped even if it reports late readiness.
Exercise the pending-launch cleanup on profile change and shutdown.
Exercise authentication replacement through Security Settings, including
setting the first password and rotating credentials. Verify that pending
launches are invalidated and active GPUI playback stops without starting
any more saves under either the old or replacement sign-in.
Test first-time app selection and replacing an unavailable app in Settings,
and verify that the playback chooser requires a launchable selection.
For an installed-player handoff, test canceling and
confirming the return, reloading the page with a handoff outstanding,
and starting a new desktop run. Exercise GPUI handoff in both directions,
including duplicate launch actions, a late startup acknowledgment,
profile and sign-in changes, navigation away from the watch page, and
desktop shutdown. Verify GPUI resume, periodic and final saves, and the
built-in player resuming at the saved position through the TorrPlay
progress API. Replay a viewed file in GPUI below the completion threshold
and verify that its viewed mark and **Up next** are preserved. Reach the
threshold and switch players in each direction. Verify that the incoming
player's first save preserves the viewed mark returned by the server.
Finish a file between periodic saves and leave the GPUI window open.
Verify that its viewed mark updates through the completion
save and survives closing the window without replaying. Verify that a
stopped or failed playback below the completion threshold stays unviewed.
With no older pending final save, drop the completion save before it
commits. Recover while the window stays open, and repeat after restart and
after switching files. Verify that recovery retries the journaled sample,
marks the finished file viewed, and respects newer progress for that file.
Simulate a save that never reaches the server and a committed save whose
response is lost. Restart the desktop with each record unresolved. If
recovery finishes before playback starts, verify that the player starts
from the committed position and can save. If playback starts from an older
position and recovery then advances the revision, verify that saving stays
suspended for that watch and a new visit can save from the recovered position.
Deliver an old request after a newer save and verify that it cannot
overwrite the newer position.
Verify that an explicit external launch creates one preload without a
built-in reader or media element. Cover a warm file, a cold file, and a
torrent in grace. Check head and tail preparation for installed players
and preparation at a known resume offset for TorrPlayer. Exercise
immediate readiness, a preload that takes longer than the usual launch
reservation to become ready, and **Play now** during creation and polling.
Check creation timeout, a failed or missing preload status lookup,
preload failure, and expiry while waiting. Verify that the owner can
dispatch when the preload expires and that a joined request shares the
result after the ordinary reservation lifetime has passed. Verify that
dispatch after the dispatch window expires is rejected. Verify that
**Play now** during grace admission leads to one launch, with its content
request using the ordinary admission path.
Verify that a missing preload for a playable file permits dispatch,
while an identical preload `404` after file or torrent removal blocks
it. Check that an explicit torrent pause or loss of authorization during
preparation also prevents dispatch, including when the viewer selects
**Play now** before the next status poll. Check a failed torrent with
`desired_state: started` and readable file metadata. Exercise a metadata
check that cannot finish before the dispatch window ends.
Check that repeated Play on the same page creates one preload and one
launch. Verify that matching installed-player requests that reach the
shell join the original preparation. Check that cancellation releases a
known preload even when its ID arrives late, and that a lost response or
revoked credentials leave it to expire. Verify that an accepted handoff
lets the preload expire. Compare time from pressing Play to the first
frame with and without preload, including the wait in the measurement.

### Temporary-torrent grace acceptance

- At idle timeout, cover an uploaded torrent, a magnet whose metainfo
  arrived without a client lookup, a magnet still waiting for metainfo,
  and a metadata-ready torrent with a fatal engine failure. Check that
  only healthy, metadata-ready torrents enter grace. Check ID, file
  links, poster, duplicate matching, statistics after eviction, and
  release of readers, preloads, and cached pieces. Verify that responses,
  filters, totals, and metrics use `in_grace`.
- Pause while a piece is being hashed and verify its old callback cannot
  publish completion. In a separate case, start pause while the storage
  completion callback is running. Verify that pause waits for publication
  and the completed piece is then evicted. Inject a storage completion
  failure and verify that the piece stays missing and can be downloaded
  again.
- Include pending or partial pieces and a preload in the pause and
  eviction test. Verify the engine and cache agree that all pieces are
  missing before grace becomes visible, pins are released, and late
  writes cannot refill the cache. Force pause confirmation and eviction
  confirmation to fail separately. In each case, verify ordinary removal
  with tracked cleanup.
- Reopen from the original URL with a Range request and a still-valid
  playback grant. Check `HEAD`, `304`, invalid ranges and grants, preload
  lookups, and passive watch navigation leave the engine paused.
  Check that a playback action or active episode countdown can reopen
  it. Verify the engine downloads evicted pieces again and returns
  identical bytes and validators from the original URL. Verify an
  explicit **Pause** prevents automatic resume. Verify that **Pause**
  and **Resume** change `desired_state` and leave `observed_state` at
  `in_grace` until playback starts or the record is removed.
- Race **Pause** against a playback request that already read
  `desired_state: started`. When Pause wins, verify that a delayed
  resume cannot publish a reader or preload and that the engine is
  paused when the configuration change returns. When admission wins,
  verify that the ordinary Pause behavior applies to the admitted
  stream or preload.
- Race two resumes and fail the first before reader admission. Check
  that rollback pauses and evicts again without extending grace. Force
  unconfirmed cleanup on final removal and verify the retryable response,
  slot and cache accounting, and blocked same-hash adds in both retention
  modes. Verify active playback wins against a stale eviction scan.
- Fill the temporary limit with one torrent in grace and one removed
  torrent whose cleanup still holds its slot. Retry adding the removed
  torrent and let the wait expire. Verify the retry returns
  `503 engine-unavailable` and the unrelated grace torrent keeps its
  record and deadline. Confirm cleanup and verify the retry uses the
  freed slot. Also race two adds for the same hash and verify only the
  add that claims the hash can reserve eviction victims.
- With a controlled clock, check that the sweep removes eligible records
  after the recorded deadline, updates listing validators and duplicate
  matches, and leaves the old URL unavailable. Verify the 30-minute
  default, the 24-hour maximum, and rejection of out-of-range values.
  Change the setting with a torrent already in grace. Verify it keeps
  its deadline and a newly idle torrent uses the new duration. Set
  zero and verify ordinary idle removal for the next torrent. Check
  that an explicit zero survives backup and restore and an omitted
  setting uses the default. Check oldest-first grace eviction, the
  shared limit, and cache-shrink rejection for both an eligible grace
  record and an in-flight memory attachment.
- Leave an ended viewing unread through idle and grace expiry. Verify
  the old viewing URL returns its final estimate until the viewing's own
  expiry, and the content URL returns `404` after torrent removal.
  Reopen another viewing during grace and verify its estimate still
  updates. Deliver an old seek-index result after reopen and verify it
  cannot overwrite the current result.
- Race expiry with promotion before and after its write claim. Check
  same-ID promotion and disk preflight, and force a write failure to
  verify rollback to the original deadline. Stop the process after a
  combined promotion commits but before disk transition handoff. Verify
  restart recovers the disk target and completes the transition for the
  same ID. Force activation to fail after commit with disk storage
  requested. Verify the same entry stays persisted in memory, exposes
  **Retry**, reports the failed disk request, and starts no disk
  transition. Restart after the failure is settled and verify the disk
  target stays cleared. Recover and request disk storage again. Verify a
  promotion configured to stay paused can start its disk transition
  without starting downloads. Verify download accounting across reopen
  and promotion. Verify pending progress recovery follows the same file
  across promotion and a manual re-add after removal.
- Restore a backup that reuses an ID or info hash. A failed write leaves
  temporary playback intact. After commit, check old viewings, readers,
  and late work are invalidated before restored admission. Force
  unconfirmed teardown and verify `204`, failed readiness, and recovery
  after restart. Exercise concurrent restore and a requester disconnect
  while preparation owns the gate.
- Hold a torrent lookup after fetching fresh metainfo, before it can
  publish it. Restore a backup reusing that ID with a record that lacks
  metainfo. Check that lookups during preparation use published metadata
  and status. Release the old lookup and verify it cannot write its
  metainfo or failure to the restored record or the store.

### Episode navigation and desktop playback

Switch episodes in both directions across a season boundary. Check
duplicate episode numbers, disabled buttons at each end, and rapid
clicks. Verify that both episodes resume independently, that a failed
switch leaves usable controls, and that signing out cancels a switch.

Before shipping the Linux packages, verify the overlay layout and
interactions against the built-in player on hardware-accelerated Linux
desktops under X11 and XWayland. Resize through narrow and short windows
independently, then enter and leave fullscreen at
standard and high-DPI scaling. Check that the transport buttons remain
centered, reach their compact and wide sizes, and clear both overlays.
Cover 10-second seeks, the separate progress row, and long or missing
title and episode metadata. Check mouse, keyboard, and remote navigation,
including reveal, focus, auto-hide, and seek drags. Verify that the
overlays stay visible while navigating track menus and that selecting a
track closes the menu, restores focus, and restarts the auto-hide timer.
Verify that playback shortcuts still work when switching to an episode
with a different set of tracks. Exercise volume and mute, and confirm
that switching episodes updates the label using TorrPlay metadata and
uses a fresh playback URL when required.

Test representative resolutions, frame rates, and aspect ratios,
including sustained playback and seeking with audio and subtitles.
Measure CPU and memory usage, dropped frames, and audio/video sync to
assess the software frame-copy path. Verify recovery from a failed
renderer startup or a rendering error, and verify helper cleanup on
episode switches and window close. Verify playback, dependencies, and
applicable notices in the `.deb` and AppImage.

### Installed-player acceptance on Linux

Both standalone ARM64 packages passed the installed-player checks in
Debian 13 VMs. The [Linux package CI job][linux-vm-ci] built these
packages from commit [`8bcd54a`][linux-vm-commit].

| Desktop | `.deb` | AppImage |
| --- | --- | --- |
| GNOME 48 | Passed on Wayland | Passed on Wayland |
| KDE Plasma 6.3 | Passed on Wayland | Passed on XWayland |

Each case rejected an unauthenticated request to the media endpoint with
HTTP 401. Settings let the user replace an unavailable application, and
**Choose player** launched the distribution's mpv. The player decoded
the authorized stream, playback advanced, and TorrPlay preserved the saved
position. The AppImage ran with the TorrPlay `.deb` absent.

Repeat these checks with the release packages. The Linux package smoke
tests separately verify [TorrPlayer discovery and runtime
resolution](../development.md#linux-application-packages) for both packages.

[linux-vm-ci]: https://github.com/skunkie/torrplay-rs/actions/runs/46461965965/job/142000745882
[linux-vm-commit]: https://github.com/skunkie/torrplay-rs/commit/8bcd54a38f34f4db939b46d95f6620b6239c7d56

### Desktop implementation gaps

Verify installed-player reload, identity changes after OS submission,
and shutdown against a controllable launcher on Linux, macOS, and Windows.

The standalone desktop and local service clients use the shared preload
step for TorrPlayer and installed-player launches. Verify launch and
first-frame latency on the supported desktop platforms.

### TorrPlayer keyboard input on Linux

GPUI's X11 backend reports key repeats as fresh presses, so holding a
key can repeatedly trigger a toggle such as fullscreen. Keep **F** as
the fullscreen shortcut and defer assigning **Enter** to fullscreen on
Linux until TorrPlay can use a GPUI release with X11 repeat detection.
Track [the upstream GPUI fix](https://github.com/zed-industries/zed/pull/67118).

Validate that release on native X11 and XWayland before enabling the
shortcut. Check that holding **F** or **Enter** toggles fullscreen once,
a tap immediately after focus arrives works, and **Enter** held in
another window does not activate TorrPlayer when it gains focus. Check
that **Space** still toggles playback, **Enter** activates its focused
button or track without activating one that gained focus mid-press, and
arrow keys still repeat for seeking and volume.

### macOS and Windows verification

Test the standalone Apple Silicon and Intel builds with a local synthetic
stream to verify visible video and overlays, renderer readiness and mpv
IPC, seeking, playback from a supplied start position, and cleanup after
close or startup failure. This check can run separately from Linux hardware
acceptance and desktop integration.
Both macOS 26 packages include TorrPlayer with its light and dark Dock
icon variants and background-only libmpv renderer.

Verify the chooser handoff, authentication, progress recovery, and
shutdown in the integrated macOS build. Repeat installed-player playback
with VLC and IINA when each app is closed and already running.
Verify the companion and its bundled runtime on a clean Mac without
Homebrew. Test a DMG containing the ad hoc-signed app under
[ADR 13's signing policy](0013-packaging.md#signing).
Use the [regular Intel disk image](../development.md#downloading-ci-packages)
to validate the Intel player and private runtime on macOS 26.
Regular CI tests the same [universal DMG](0013-packaging.md#platforms) on
fresh Intel and Apple Silicon macOS 15 runners. It hides Homebrew and the
system linker's `/usr/local/lib` fallback while checking startup, launching
TorrPlayer from the chooser, and playing a local fixture.

On Windows, run a native build and verify video presentation, mpv IPC,
and shutdown with the packaged runtime. Test fresh installs with and
without the optional player component. Add and remove it through the
interactive installer. Run quiet upgrades with the component installed
and with it omitted, and verify that each upgrade preserves that state.
Verify that the companion and its private runtime follow the component
selection and that the chooser reflects availability after each change.
