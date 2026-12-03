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
Backward compatibility with earlier TorrPlay Rust builds is out of scope
until the first public release.

| Choice | Behavior |
| --- | --- |
| Built-in player | Plays in TorrPlay with profile progress and next-episode handling. |
| TorrPlayer | Plays in a separate window. Offer it when the desktop shell detects the companion executable and a supported display. |
| Installed player | Opens the application the user selected with the system's application picker. Show its name in Settings and let the user change it there. |

Use **TorrPlayer** in the chooser and as the external window's
title. In Settings, describe it with **Opens in a separate window**.
Use GPUI and mpv as implementation names in technical documentation.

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
application identifier locally. The playback chooser offers the
**Installed player** choice under the saved application's name when the
app can launch with a media URL. Launch that app explicitly so the choice
works independently of the system's default handler for web links.

### Availability

The web version uses only the built-in player. It shows neither the
**Default player** setting nor a player chooser.

The first desktop rollout is the standalone Linux application. It offers
GPUI when the companion is available on X11 or XWayland. The standalone
macOS application offers installed players in the universal macOS 15+
package. The Apple Silicon package for macOS 26 or later also offers
bundled TorrPlayer. The Linux service client, Windows bundles,
and remote Tauri window use the built-in player. Headless server and service packages
have no player dependency. Remote windows follow
[ADR 15](0015-remote-service-client.md#local-integration).

Accept a native launch only for an explicit user playback action
originating in the trusted local window's top-level TorrPlay page.
The media content URL must belong to that window's configured TorrPlay
origin. The desktop shell chooses the saved application identifier
itself. Web content supplies neither a program path nor command
arguments.

### Launch and recovery

Explicit playback actions use the saved default unless there is a
one-time choice for that action. This includes **Play**
and **Resume** on titles and files, episode actions on title pages, Home's
**Up next**, **Play now** after adding a torrent, and the explicit play
action at the end of an episode. Direct links to `/watch`, history navigation,
reloads, and the built-in player's next-episode countdown use the
built-in player and leave the saved default alone. If TorrPlay has a
pending native launch, a GPUI session, or an outstanding installed-player
handoff, passive navigation can open the watch page. Starting playback
there requires choosing a player and pressing **Play** or **Resume**.
This follows the switch rules below.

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
fullscreen or releases the built-in playback and preload. The client
dispatches the reservation after the outgoing progress save and handoff
settle. A reservation the client abandons expires, and identity changes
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

The desktop owns one GPUI session at a time. If GPUI is already playing
the file for the same profile and sign-in, bring its window forward.
A new session or switch away from GPUI closes and reaps the old session
before starting playback. Keep GPUI open when the user leaves the watch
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

A direct external launch uses the selected file's content URL without
starting a built-in media element or preload. When authentication is
required, issue a torrent-scoped playback token for that launch with
a lifetime of at most 24 hours. The web client requests a library-wide
grant with the same 24-hour lifetime. Keep the API access token in
TorrPlay. Keep the playback URL and its token out of
TorrPlay's logs and persisted settings. When the user retries after
expiry, issue a fresh token.

GPUI resumes at the profile's saved position, or at the current
position when switching from the watch page. Bind the playback session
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
sample. Keep the terminal sample in the desktop's recovery record until
the server confirms the save or newer progress supersedes it. If recovery
shows it did not commit, or fences an earlier attempt without confirming
the result, retry the retained sample under the recovered write authority
when it is still the latest progress for that file. Recovery must avoid
applying the same completion twice if the first attempt committed. The
retry must work after a restart or a switch away from the finished file,
with no further samples from the player. If the viewer starts a replay,
resume periodic saves with the confirmed viewed flag. Stop, cancellation,
and playback failure can save the last valid sample under the usual rules.

On a switch, stop the outgoing player's periodic saves, capture its
last known playback position, and wait for its pending saves and final
save to settle before enabling writes from the incoming player. Bound
that wait. Before sending a progress save from a session eligible for
a handoff, durably record it. After a definitive result, clear the record
unless the completion rules above require keeping the sample for retry.
On desktop restart, treat any unresolved record as an unknown outcome.
If a submitted write still has an unknown outcome, report
that progress could not be confirmed and let the viewer continue
playback with saving suspended for that server, profile, and file.
Resume saving only when TorrPlay receives a definitive outcome or the
server guarantees that the earlier request can no longer commit.
A plain position read cannot fence an earlier write. The desktop uses
the API's single-use progress write permit (`issueProgressWritePermit`
in [OpenAPI][progress-permit]). Issuing a replacement permit fences the
old permit and returns the last committed revision and progress.
Recovery compares that revision with the old permit ID and the revision
recorded before the save. The old permit ID confirms that specific
write. The original revision allows a retry with the new permit. The
desktop uses that authority to retry retained completions. A completion
queued behind an earlier save can still need a write when either
revision matches. Any other revision supersedes the retained sample.
Deleting an idle temporary torrent preserves the recovery state for a
re-add. [Expiration of saved temporary progress](../lifecycle.md#retention)
advances the revision and invalidates its permit, superseding the prior
sample. Resolve retained completions before clearing their records. Use
this protocol for every TorrPlayer launch that saves profile progress,
including a one-launch override.

[progress-permit]: ../../api/openapi.yaml

Release the outgoing built-in reader and preload before starting
external playback. A failed launch leaves the watch page available for
recovery. Ignore playback events from superseded sessions or sessions
whose originating authentication is no longer current.
A later profile selection never retargets an existing session's saves.

Direct desktop launches follow the server's standard temporary-torrent
retention rules. An open player window or pending handoff gives no extra
retention while no response is streaming. An unread
[application viewing](../lifecycle.md#viewings) can hold a temporary
torrent for up to an hour after its last stream ends. When GPUI reports
that the torrent expired, or TorrPlay finds it unavailable on retry,
offer to add it again if the original source is still available. Otherwise,
return to Add. A successful re-add makes the chooser and built-in player
available again. The next external launch uses the new content URL and,
when required, a fresh playback grant.

The generic desktop installed player receives the file's content URL
with the scoped playback token when required. On macOS the native picker
selects an application bundle that declares M3U support. Launch Services
opens a private playlist in that application. TorrPlay holds the playlist until the
viewer confirms playback stopped or TorrPlay exits. If Launch Services
does not confirm the open in time, TorrPlay removes the playlist and
still asks the viewer to stop any external playback before switching.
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

When TorrPlayer is available on Windows, offer it as an optional
component in the standalone NSIS installer from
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
  compiled using placeholder companion and runtime files. Quiet-upgrade
  behavior still needs a Windows run. The Windows GPUI cross-check
  stopped at a missing compiler and the macOS check stopped at a missing
  Rust target.

## Verification

Run the following checks against TorrPlay's implementation.

Verify that browser playback uses the built-in player and that the
browser shows neither **Default player** nor a player chooser, including
after a playback error.

Test native availability in trusted local and remote windows, requests
from subframes, defaults and one-launch overrides, passive navigation,
focus, startup failures, and expired grants. Verify that the watch-page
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
Drop the completion save before it commits. Recover while the window
stays open, and repeat after restart and after switching files. Verify
that recovery retries the retained sample, marks the finished file
viewed, and respects newer progress for that file.
Simulate a save that never reaches the server and a committed save whose
response is lost. Restart the desktop with each record unresolved and
verify that saving stays suspended until recovery, then resumes. Deliver
an old request after a newer save and verify that it cannot overwrite
the newer position.
Verify direct external launches avoid built-in readers and preloads. Cover
temporary expiration and re-adding the same torrent. Verify that pending
progress recovery follows the same file across re-add and promotion.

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
and shutdown against a controllable launcher on both platforms.

The standalone watch page already links to Add when the torrent lookup
returns `404`. External playback still needs a specific expiration
outcome and a recovery action that reuses the original source when
available. Verify that this flow also offers Add when the source is
unavailable and obtains a fresh playback grant when re-add requires one.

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

### macOS verification and future Windows port

Test the standalone Apple Silicon build with a local synthetic stream
to verify visible video and overlays, renderer readiness and mpv
IPC, seeking, playback from a supplied start position, and cleanup after
close or startup failure. This check can run separately from Linux hardware
acceptance and desktop integration.
The Apple Silicon macOS package includes TorrPlayer with its light and
dark Dock icon variants and background-only libmpv renderer.

Verify the chooser handoff, authentication, progress recovery, and
shutdown in the integrated macOS build. Repeat installed-player playback
with VLC and IINA when each app is closed and already running.
Verify the companion and its bundled runtime on a clean Mac without
Homebrew. Test a DMG containing the ad hoc-signed app under
[ADR 13's signing policy](0013-packaging.md#signing). TorrPlayer on Intel
and on macOS versions before 26 still needs validation before it can
be included in the [universal package](0013-packaging.md#platforms).

On Windows, run a native build and verify video presentation, mpv IPC,
and shutdown with the packaged runtime. Test fresh installs with and
without the optional player component. Add and remove it through the
interactive installer. Run quiet upgrades with the component installed
and with it omitted, and verify that each upgrade preserves that state.
Verify that the companion and its private runtime follow the component
selection and that the chooser reflects availability after each change.
