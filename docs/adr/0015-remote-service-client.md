<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

# 15. Remote connections in the TorrPlay desktop apps

- Status: accepted on 2026-12-11
- Date: 2026-11-26

## Context

[ADR 12](0012-editions.md#decision) defines TorrPlay Client as a desktop
shell that opens the local service at the listen address and port from startup
settings. It uses `127.0.0.1` for wildcard addresses and checks who owns the
listener before displaying the sign-in page. On macOS, `TorrPlay.app` is the
only edition and normally runs its own engine and server. A user can already
open a remote service in a browser on any platform.

## Options

1. **Use the browser for remote access.** This works today and keeps the
   installed client local. Users manage the remote address in the browser.
2. **Open the remote service's web UI in a dedicated client window.** This
   reuses the UI that ships with the service, including its authentication
   and playback flows. The shell needs rules for what the window can open
   and which native capabilities it can use.
3. **Bundle the UI and point it at a remote API.** The client and service
   would ship their UI and API separately. This would require handling
   version mismatch and cross-origin authentication, media, and API calls.

## Decision

Add a native **Connect to Server…** dialog and `--server <origin>` to the
Linux and Windows service client and to the macOS application. The dialog
includes a saved server list. Both entry points open the specified service's
web UI in a dedicated window and use the same address validation,
reachability check, and window routing. Use HTTPS by default. The CLI
option applies to that launch.
To approve a private LAN address over plain HTTP from the CLI, pass an
explicit `http://` origin and `--allow-lan-http` on the same launch. The
desktop shell remembers approval for that origin. Subsequent CLI launches
to the same HTTP origin can omit the flag. Reject the flag without an HTTP
origin.

```sh
torrplay-client --server https://torrplay.example
/Applications/TorrPlay.app/Contents/MacOS/torrplay-desktop --server https://torrplay.example
torrplay-client --server http://192.168.1.20:8642 --allow-lan-http
```

Use the existing Linux client packages and Windows service MSI, with their
current local service requirements. Ship the macOS mode in the existing
`TorrPlay.app` disk images. The standalone application remains the only
macOS edition. Windows and Linux standalone applications keep their local
launch behavior. Service discovery can be considered after remote mode
works on all three platforms.

Without `--server`, the service client uses its existing local address lookup
and listener ownership checks, and `TorrPlay.app` starts or opens its local
engine and server. A remote-only macOS launch skips local startup settings,
the local database, and the engine and server. If a local launch arrives
later, start the local engine and server in the running app through its
normal startup path. A failed local startup leaves the remote window open
and allows the user to retry the local launch.

### Connect to Server dialog

- Put **Connect to Server…** in the native **File** menu on macOS, the
  title-bar **Menu** on Linux, and the native **Server** menu on Windows. Offer
  the same action from local startup errors so users can connect when the
  local service or engine is unavailable. The shell owns the dialog and
  its entry points.
- Provide a server address field, **Connect**, and **Cancel**. Use an HTTPS
  example in the field's guidance. For a valid private LAN HTTP origin
  without remembered approval, show an unchecked **Allow unencrypted
  connection** option and explain that others on the network can read or
  modify traffic. Require the option on the first submission for that
  origin. Clear an unsubmitted choice when the address changes. Cancel
  before submitting to close the dialog without contacting the server or
  recording approval.
- Show validation errors next to the address field and allow the user to
  edit the address. Report connection failures with a way to retry the same
  origin or edit the address. When the user submits a valid address, route
  the request through the same path as `--server`.

### Saved servers

- In **Connect to Server…**, let users explicitly save an origin with an
  optional display name, edit either field, and remove entries. Show the
  origin for every entry and use it as the label when there is no display
  name. Keep one entry per normalized origin. Validate an origin before
  saving it using the same address rules as **Connect**. Saving or editing
  an entry requires no network request, so users can manage the list while
  the servers are offline.
- Selecting an entry fills the address field. The user chooses **Connect**
  to start the connection. Changing or removing an entry leaves any
  already-open window on its configured origin.
- Keep the list available in remote-only mode and when the local service
  is down. After the remote page loads successfully, show that origin
  first in the list. Keep the usual label for a saved server. For an
  unsaved origin, show **Last connected** and let the user save it
  explicitly. Choosing it fills the address field like a saved server.
  Refresh an open list without clearing the address or display name the
  user is editing. Entries never connect automatically.

### Remembered LAN HTTP approval

- Record explicit approval when a connection to a valid private LAN HTTP
  origin is submitted through the dialog or CLI. Key it by normalized origin,
  including its scheme, IP address, and effective port. Keep approvals across
  restarts and share them between both entry points, independently of whether
  the server is saved in the list. Revalidate the origin on each connection.
  Approval for one origin grants no access over HTTP to a different address
  or port.
- When the dialog shows an origin with remembered approval, display its
  unencrypted status and offer **Forget HTTP approval**. Forgetting approval
  requires explicit opt-in on the next connection to that origin. The
  **Unencrypted connection** label remains visible in an HTTP remote window.

### Per-user storage

Store connection preferences in `remote-servers.json` in the app's
per-user config directory, resolved by Tauri's `app_config_dir()`.

- `format_version` identifies the settings format. This build uses version 1.
- `saved_servers` contains normalized origins and their optional display names.
- `lan_http_approvals` contains the normalized origins approved for LAN HTTP.
- `last_connected` holds the most recent normalized origin whose remote
  page loaded successfully, when one is available.

Replace the file atomically and preserve the other fields on each update.
The desktop shell can read and update the file independently of the engine
and service database. Credentials and sign-in session data stay out of the
file. The shell requires the current format for existing settings and leaves
unsupported files untouched.

### Server address and navigation

- Require an absolute origin with a hostname or IP address and an optional
  port. Accept a trailing slash and require the service to be served at
  the origin root. Reject user information, non-root paths, and queries or
  fragments. Allow HTTPS and the private LAN HTTP case with approval.
- For HTTPS, use the platform's certificate validation and surface
  certificate errors. Keep the configured scheme for the probe, navigation,
  and retries. Never fall back to HTTP after an HTTPS error or follow an
  HTTPS-to-HTTP redirect. A deployment can use a reverse proxy for TLS and
  must allow the hostname it passes to TorrPlay.
  Set a TorrPlay password before exposing a reverse proxy whose
  connection to TorrPlay is classified as local. This includes a
  same-host proxy connecting over loopback and a separate proxy
  connecting from a private network. TorrPlay sees the proxy's peer
  address regardless of where the visitor connects from. Carry this
  requirement into the reverse-proxy example. See
  [Listening](../lifecycle.md#listening).
- For HTTP, accept only an IP literal in an RFC 1918 IPv4 range
  (`10.0.0.0/8`, `172.16.0.0/12`, or `192.168.0.0/16`) or the IPv6
  unique-local range (`fc00::/7`). Use dotted-decimal IPv4 and bracketed
  IPv6 literals. Reject hostnames even if they resolve to a private address,
  along with public, loopback, link-local, shared, and IPv4-mapped IPv6
  addresses. These destination ranges are narrower than TorrPlay's local
  network classification for incoming connections. Show **Unencrypted
  connection** next to the origin in the native window. Anyone who can
  intercept traffic on the network can read sign-in and playback traffic or
  modify the page. On macOS, scope any required App Transport Security
  exceptions to the allowed private ranges.
- Check service reachability using the unauthenticated API entry point at
  `/api/v1`. Require HTTP 200 and bounded JSON that matches the entry-point
  contract, including `links.self` equal to `/api/v1`. Send no credentials
  and follow no redirects. Use a bounded timeout. A successful probe
  verifies the API response. Handle an unavailable UI at `/` and WebView
  load failures separately with a local error and a retry action. Use
  the native navigation success or error result on all three platforms and
  bound the wait for initial navigation. A generic page-load completion
  event alone cannot mark the UI as available.
- Keep top-level navigation on the configured origin. Block requests to
  open new windows, external navigation, and native URL handoffs from
  the remote WebView, including `stremio:` links. Keep the normalized
  origin and an **Open in browser** action visible in the native remote
  window. The action opens that origin in the default browser. When the
  WebView blocks an external link or declines a download, show a local
  message directing users to the browser for that action. Automatic
  blocked subframe navigations do not open native notices. The browser
  may require a separate sign-in. The shell leaves credentials in the
  session in which they were entered.

### Play in TorrPlayer

- Offer **Play in TorrPlayer** in the remote window's native controls when
  the bundled TorrPlayer is available. Enable it on an eligible Watch route.
  Track the top-level URL through the native WebView, including
  same-document history changes and Back and Forward navigation.
  Update the action and invalidate a pending launch if the selected file
  changes. This requires no script bridge in the page.
  Keep the web UI's built-in playback available. This is a one-time launch
  and leaves the local default player preference alone.
- On an explicit user action, read the remote window's current top-level
  URL through the shell. Accept the same-origin Watch route
  `/watch/{torrent_id}/{file_id}` and use its IDs only as a hint. Validate
  them and fetch the file metadata through the configured service's REST
  API. Require a video and show its name and server origin in a native
  dialog before launch. Build media requests from the validated IDs
  and configured origin. The remote page supplies no executable, arguments,
  media URL, or credentials to the shell. Page navigation, scripts, and
  subframes cannot initiate a launch.
- If the service requires authentication, sign in through a native prompt
  against the configured origin using the existing access-token API. Keep
  the bounded-lifetime token in the shell's memory for that remote window.
  Browser and native sign-ins are independent. The shell never reads or
  exports the WebView's token. Use the same HTTPS validation or remembered
  LAN HTTP approval for authentication, metadata, profile and progress
  operations, preload, and media requests. Follow no redirects and keep
  passwords, tokens, and playback URLs out of logs and settings.
- List the remote service's person profiles in the native dialog and let the
  user choose which one to play as. The dialog owns this choice independently
  of the WebView's active profile. Ask users switching from the built-in
  player to pause it and let its progress save before confirming. After
  confirmation, reconcile matching pending saves under the recovery rules
  below, then read the latest committed position, viewed state, and revision
  for the selected profile and video. Use this order both at launch and on
  episode switches. Resume at the position from that snapshot, or at the
  beginning when the server confirms there is no saved progress. If a save
  remains unresolved, play from the latest committed snapshot with saving
  suspended. Resume saving for that playback only if recovery confirms the
  outcome and the committed revision still matches the resume snapshot. If
  recovery changed the revision, keep saving suspended until a new playback
  starts from a fresh snapshot. Report a progress read failure and offer
  to retry the launch.
- Bind the playback session and its periodic, completion, and close saves
  to the remote origin, selected profile, file, and native authentication
  session. Use [progress saves and recovery](#progress-saves-and-recovery)
  for each submission. Changing the profile in the web UI or a later
  native dialog cannot retarget the active session's saves.
- Use [ADR 17's bounded preload and launch lifecycle](0017-player-choice.md#external-player-preload)
  and the file-scoped loopback relay model. For remote playback, the shell
  settles only playback, readers, and preloads that it owns. Starting the
  native preload can proceed with the paused WebView media still loaded
  after the shell reads the latest committed progress. The web UI keeps
  control of its reader and preload. The shell uses the standard
  content endpoint and keeps upstream credentials. TorrPlayer receives
  only a file-scoped relay URL with a session-specific key. Bind the relay
  to loopback, limit it to GET and HEAD for that file, preserve content and
  range behavior, and close it when playback ends. Browser playback remains
  under the web UI's control.
  Recheck the selected video before dispatch. Cancel a pending launch if
  the window closes or its selected video changes.
- Keep TorrPlayer's **Previous episode** and **Next episode** actions for
  remote series. Each explicit action validates the adjacent video on the
  same remote service and torrent. Keep the selected profile and native
  authentication session. Settle outgoing progress under ADR 17's switch
  rules, reconcile pending saves for the incoming file before reading its
  resume snapshot, and issue a fresh file-scoped relay URL. Retire the
  outgoing relay when the switch commits, and keep late playback events
  from updating the incoming file's progress.
- Keep durable remote progress recovery records separate from local
  playback records and partition them by normalized server origin. Within
  each origin, use ADR 17's profile and file identity. Reconcile a record
  within the original native session while it remains authorized for the
  same origin and profile. After reopening the window or restarting the
  app, establish a newly authorized native session for that origin and
  profile before recovery. Sign in again if the service requires
  authentication. Reconcile that profile's pending saves even if the
  session starts on a different title or episode. Confirm the torrent
  identity before recovery. If a temporary torrent was re-added under
  a new ID, look up its current registration by the recorded info hash.
  Persist the save ID, expected revision, and sample without credentials
  or relay URLs.
  Local and remote recovery journals require `format_version` 1. Leave
  unsupported files untouched.
- Closing the remote window ends playback it started and gives the final
  save ADR 17's bounded shutdown interval. Preserve unresolved saves for
  recovery under that protocol. Then make a bounded attempt to revoke an
  issued native token, even if playback exceeded its shutdown deadline,
  and discard it. After the bounded finish, keep the
  remote window open until the user acknowledges any new final warning.
  Keep browser playback available.

### Progress saves and recovery

Use the same progress API for local and remote TorrPlayer sessions. Replace
the write-permit endpoints and custom progress headers with client-generated
save IDs and stored receipts. Define the request, response, and retention
rules in [OpenAPI](../../api/openapi.yaml) before implementing this change.
Native playback requires the service to support these operations.

- Read the current position, viewed state, and opaque revision together
  from the read-only progress snapshot. A file without saved progress
  still has a revision. The ordinary progress resource links to the
  snapshot even when no progress has been saved. The snapshot advertises
  a save URI template. A receipt links to itself and the current snapshot,
  which may have advanced since the save. Every progress change advances
  the revision in the same transaction, including a browser save,
  deletion, or expiration.
  Keep the current progress endpoint's standard HTTP conditional requests
  available for clients that save without receipts.
- Submit a sample with `PUT` to `/api/v1/profiles/{profile_id}/torrents/{torrent_id}/progress/{file_id}/saves/{save_id}`.
  The client generates a unique ID for each logical save and records it
  before sending the request. Send the sample and the revision last read
  at resume or confirmed by this session's own save in the JSON body.
  Retry with the same ID and body. The expected revision refers to the
  file's progress, so it travels in the body of the request to the save
  resource.
- In one transaction, look up the save ID, compare the expected revision
  with current progress if the ID is new, and record the outcome. A
  matching revision commits the sample and its receipt together. Return
  `201 Created` with the receipt location for a first successful save.
  A stale revision records a rejected receipt, returns `409 Conflict`,
  and leaves progress unchanged. A retry with the same ID and body returns
  the recorded outcome with `200 OK` for an applied save or `409 Conflict`
  for a rejected save. It skips the revision check and leaves progress
  unchanged. Return `409 Conflict` for reuse of an ID with a different
  body and preserve the original receipt. Use distinct Problem
  Details types for stale progress and conflicting ID reuse. Include the
  committed revision and saved result in a successful receipt.
- Read a receipt with `GET` at the same URI. It reports whether that save
  committed or was rejected, even if progress has since changed. A
  missing receipt can mean the first request is still in flight. Within
  the recovery window, retry the same `PUT` once the target and profile
  are confirmed. If the service rejects a new ID because its timestamp is
  too far ahead, keep the sample and original revision for recovery with
  a fresh ID. A rejection during a retry can leave an earlier request in
  flight. Keep its ID so a receipt can still confirm the original write
  if it commits before the replacement. Serialize concurrent submissions
  for the same ID so only one attempt can apply the sample. Scope receipts to the authorized
  profile and file identity. A temporary torrent's receipt and revision
  remain addressable after a re-add by info hash or promotion. Give a
  fresh persisted registration its own revision and receipt scope.
  Restoring a backup assigns new progress revisions and invalidates the
  replaced database's receipt scope, so pending saves from before the
  restore cannot modify restored progress.
- Bound the recovery window and receipt storage. Specify the save ID
  format, window, and allowed clock skew in OpenAPI. Include the creation
  time in the ID so the server can reject an expired ID even after its
  receipt has been removed. Retain each receipt for at least as long as
  the server can accept a retry of that ID. After the window closes, an
  unavailable receipt leaves the old outcome unknown. End recovery and
  report that the save could not be confirmed. Require a fresh playback
  snapshot before enabling new saves for that file.
- Compare a recovered successful receipt with the latest committed
  snapshot before continuing to save. If another client advanced the
  revision, or the receipt records a stale revision, discard the stale
  sample, suspend saving for that file for the rest of the playback
  session, and explain the conflict while playback continues. Later
  periodic, completion, and close events cannot adopt the competing
  revision. For uninterrupted playback, use the revision returned by the
  session's own successful save as the baseline for its next sample.
- Migrate the existing server database from schema 20 or 21 to 22 in
  place. Preserve committed progress and its revisions, discard
  outstanding write permits, and initialize receipt storage. Keep a
  usable copy of the starting database for rollback. Include the final
  receipt schema and migration are described in
  [ADR 8](0008-database.md#schema-initialization-and-migration).

### Local integration

- Disable IPC for the remote WebView at the native boundary. Create it
  without an IPC handler or reject all messages from its native WebView
  identity before dispatch to application commands, plugins, and built-in
  channels. Keep it outside local-window capability scopes and omit native
  bridge scripts used by the local window. The service's browser UI owns its
  sign-in, file selection, and built-in playback. The shell owns
  **Play in TorrPlayer**.
- Give the remote WebView its own browser data store, separate from the
  local window's store, on all three platforms. Cookies, web storage, and
  sign-in state stay separate even when an approved private HTTP origin
  exactly matches the configured local listener. Keep that separation when
  either window closes and reopens.
- Keep existing OS file and magnet associations aimed at the local window.
  If a launch supplies both `--server` and file or magnet arguments,
  explain that the user can add them explicitly through the remote UI.
  On macOS, route Finder and Dock opens without `--server`, along with file
  and magnet open events, to the local window even if the app first opened
  in remote mode.
- Route single-instance launches by target. Keep one local window and
  at most one remote window. A local launch focuses the local window or
  opens it through the platform's local startup path, even if the remote
  window opened first. On macOS, a repeated launch brings forward that
  window's active native dialog when one is open. Route each local launch
  once to the local delivery path and preserve the existing
  newest-pending-item behavior while the local page is loading or awaiting
  sign-in. A remote connection request focuses
  an existing window for the same normalized origin or opens one and
  brings it forward if it is closed. If the same window is still closing,
  reopen it after TorrPlayer settles and the old window is gone. Recheck
  LAN HTTP approval before contacting the server. If approval was revoked
  while the request waited, open the remote window with the approval error
  and send no request until the user approves the origin again. If a
  different remote origin is open, report that the user must close it
  before switching. Closing either window leaves the other usable.
  On Linux and Windows, hold incoming launches while the last local
  window's TorrPlayer session settles, then handle them in the same instance.
  On Linux, a launch rejected during final exit retries with the next
  instance.
  If the macOS local engine has started, it continues to run while either
  window is open. Closing the last window or choosing Quit runs the normal
  local shutdown when the engine is running. A remote-only session can quit
  without waiting for local shutdown.
- On macOS, finish any active remote TorrPlayer session before stopping
  the local engine, if it is running. Queue incoming launches throughout
  both phases, including when quitting a remote-only session. Acknowledge
  a forwarded launch after admitting it to the queue. Close admission
  when taking the final queue snapshot so a late launcher can retry
  against the next instance. Preserve each launch's target and options
  across the restart, including the validated remote origin and any
  explicit LAN HTTP opt-in. Preserve file
  and magnet arguments for local launches. Route each queued launch once
  through the same path as a live launch after the previous instance exits.
- Report invalid addresses, certificate errors, timeouts, and unexpected
  server responses with a local error and a way to retry. Keep local startup
  and offline help available regardless of the remote server's state.
  Connection, navigation, and listener ownership failures affect only
  the requested target. Keep any other open window and its session
  usable while the user dismisses the error or retries.
  For URL-related errors, report the failure category and, when
  available, the validated configured origin. Keep raw rejected inputs,
  blocked destinations, URL credentials, paths, queries, and fragments
  out of error messages and logs. Sanitize lower-level error messages before
  including them in diagnostics.
  Follow the repository's language guidelines for new client messages.

## Implementation and verification

1. Add the CLI options and the native dialog with its saved server list.
   Use shared address validation and test address normalization, rejected
   forms, and target selection from both entry points. Accept permitted HTTP
   origins only with explicit or remembered approval.
   Test addresses on both sides of each allowed range boundary and the
   rejected address forms. Verify that the initial HTTP opt-in is unchecked,
   clears when the address changes before submission, and that cancellation
   sends no request and records no approval. After restart, verify that both
   entry points reuse approval granted by either, that another address or port
   still requires approval, and that forgetting approval restores the prompt.
   Test saving, editing, and removing entries with servers offline, rejecting
   duplicate normalized origins, and reopening the list after restart. Verify
   that starting a new entry preserves the selected entry and that removing
   an entry affects the server shown in the editor. Verify
   that changes to each field of `remote-servers.json` preserve the others
   and that a failed write leaves the previous file readable. Connect to a
   second server after a failed attempt and verify that only a successful
   page load replaces the last-connected origin while keeping saved servers
   and HTTP approvals. Verify that
   selecting a saved entry makes no request. Connecting must not add a
   saved server, and launching the app must not reconnect to one automatically.
   Update `--help` for supported builds and
   `torrplay-client(1)`. Confirm the no-argument launch still uses the local
   service and enforces its listener ownership check on Linux and Windows,
   and still starts the local server on macOS.
2. Implement the reachability check and WebView isolation. Use
   local HTTPS and private-address HTTP test servers with synthetic content
   to exercise successful connections, API probe failures, certificate
   errors, and timeouts. Verify HTTPS failures, redirects, and retries
   never send a request to an HTTP origin.
   On packaged WebKitGTK, WebView2, and WKWebView, test a successful probe
   followed by a missing UI and by a WebView certificate or transport
   failure. Verify the local error and retry path. Use synthetic credentials
   in rejected addresses and synthetic tokens in blocked URL paths, queries,
   and fragments. Verify that error messages and logs omit them. Test the
   **Unencrypted connection** label, sign-in, and playback over opted-in
   HTTP on the three packaged WebViews. Verify same-origin
   navigation and confirm that redirects, popups, and external schemes
   launch nothing in the OS. Check that the shell's browser action opens
   only the configured origin. Verify that messages from the remote top-level
   page and subframes reach no native command, plugin, or channel handler, and
   that the shell-owned TorrPlayer action still works.
   Verify that downloads and local file or magnet events remain unavailable
   to the remote WebView. On each packaged WebView, configure the local
   listener and the remote window with the same approved private HTTP origin.
   Verify that each window keeps its own synthetic sign-in and web storage
   in both launch orders and after closing and reopening a window.
3. Smoke-test the Debian and Fedora client packages, the Windows service MSI,
   and the installed `TorrPlay.app` from the macOS disk images on Apple
   Silicon and Intel. Verify sign-in, torrent listing, adding a torrent
   through the page, and playback against a test service. Exercise local
   and remote launches in both orders. Connect from both the native controls
   and local startup errors, and verify keyboard navigation and focus return
   when the dialog is dismissed. On Windows and macOS, open the local
   window's server picker while a remote TorrPlayer sign-in prompt is open
   and verify each dialog remains usable. On Windows, start a remote Play request with
   its sign-in response delayed, then open the server picker from the same
   remote window. Verify closing one form leaves the owner disabled until
   the other closes. Exercise a repeated remote origin, a
   different remote origin, and closing and reopening either window across
   the dialog and CLI entry points.
   Queue a same-origin reconnect during remote playback shutdown. Revoke
   LAN HTTP approval before the replacement opens and verify that it shows
   the approval error without contacting the service. Approve the origin
   through Connect and verify the replacement window loads the page.
   On Linux and Windows,
   request a remote connection during the last local window's progress save
   and verify that the remote window opens after the save settles.
   Exercise multiple files and magnets and concurrent launches during
   local startup and sign-in. Verify one routing operation per launch
   and the existing newest-pending behavior. While remote playback is
   active, try opening an unavailable local service or force local server
   startup to fail on macOS. Exercise the reverse case with a local window
   and a failing remote target. Verify the unaffected window stays usable.
   Check the blocked-action message, browser sign-in, and backup and
   external-link workflows.
   On macOS, in a remote-only session, save a server and remember LAN HTTP
   approval. Verify that `remote-servers.json` records both changes and that
   remote WebView storage can be written. Check that the local listen port
   stays unbound and that local startup settings, the database, and other
   engine-owned files remain untouched. Exercise Finder and Dock opens and
   OS file and magnet events with the remote window open. Verify opening the
   local window starts the engine once, closing it leaves remote playback
   working, and quitting drains the engine if it started. During that drain,
   launch `--server` with a private HTTP origin and `--allow-lan-http`.
   Verify the restarted app routes the request once with its original origin
   and opt-in. Exercise a launch after the final queue snapshot and verify
   it reaches the next instance along with the earlier accepted requests.
   With the local Connect dialog open, repeat the local launch and verify
   the dialog keeps keyboard focus. Check offline Help in both modes with
   the remote service unavailable.
4. On each packaged runtime with TorrPlayer available, verify native launch
   and seeking against HTTPS and approved LAN HTTP services, including a
   password-protected service with a separate browser sign-in. Verify that
   ordinary in-page navigation into Watch enables the native action without
   starting playback in TorrPlayer. Use Back, Forward, and in-page file
   changes during a pending launch to verify the old selection cannot
   dispatch. Test rejection of invalid Watch routes and file IDs. Check that
   the shell sends no requests to redirect destinations.
   Confirm that a relay URL serves only its registered file. Switch episodes
   in both directions and verify per-file resume and progress, relay
   replacement, and rejection of late events for the outgoing file. Test
   cancellation, launch failure, and a Windows service client installed
   without TorrPlayer. Verify a native launch can preload while paused web
   media remains loaded, with its reader and preload still owned by the
   WebView. With two person profiles that have different saved positions,
   verify that the selected profile resumes correctly, including
   when the browser has a different active profile. Test the start position
   without saved progress and the retry after a progress read failure.
   Verify that a resume lookup and a canceled launch create no receipt
   and leave progress unchanged. Cover files with and without existing
   progress. Verify that periodic, completion, and close saves reach the
   original profile even if the browser profile changes during playback.
   Commit a competing save after resume and before the first native save,
   between periodic saves, and after the native save commits but before
   its receipt is read. Verify that a stale save records a rejection and
   leaves newer progress intact. Verify that a successful receipt remains
   readable after a competing save and recovery does not reapply it.
   Exercise a lost request, a lost response, a late original request
   racing its retry, and reuse of a save ID with a different body. Verify
   that matching retries can apply progress only once and return the
   recorded outcome. Retain receipts across server restart and a temporary
   torrent re-add or promotion. Use a controlled clock to verify that an
   expired ID cannot apply a save after receipt cleanup. After an uncertain
   save and a restart, verify that recovery cannot use a local session or a
   different remote origin with matching profile and file IDs. Verify recovery
   with fresh native authorization for the original server and profile.
   On reopen and on an episode switch, reconcile a retained save that changes
   the committed position. Verify that resume and the first new save use
   the position and revision after recovery. Verify that saving remains
   suspended while a matching record is unresolved. If recovery changes the
   revision after playback starts, verify that a new playback from the
   recovered snapshot is required before saving resumes.
   Close the remote window during playback and verify final progress settles
   before native credentials are discarded.
   Verify that browser playback remains available.
5. Update the service client and macOS application references when the mode
   ships. Document the dialog, saved servers, CLI launch commands, HTTPS
   default, how to grant and forget LAN HTTP approval, the risks of plain
   HTTP, **Play in TorrPlayer** and its profile selection, failure messages,
   and reverse-proxy setup.
   Include these instructions in the offline Help from [ADR 14](0014-offline-help.md).

The automated remote smoke coverage currently uses these entry points.

| Platform | Automated coverage | Packaged checks still pending |
| --- | --- | --- |
| Linux | The CI release client on Ubuntu with a fixture companion. The HTTPS fixture uses a temporary CA scoped to the test processes. It covers native playback, a WebKit certificate rejection after a successful probe, and recovery from a failed WebKit page load. | Installed Debian and Fedora clients with the packaged TorrPlayer. |
| Windows | The instrumented x64 development client with the fixture companion and the staged Windows TorrPlayer runtime. | Installed service MSI on x64 and ARM64, including remote mode with the TorrPlayer feature omitted. Trusted HTTPS playback and WebView2 failures after a successful probe. |
| macOS | An Apple Silicon macOS 26 protocol build with the fixture companion and a signed package with its bundled TorrPlayer. | Remote smoke in installed Intel and macOS 15 packages. Trusted HTTPS playback and WKWebView failures after a successful probe. |

## Consequences

Users can open a remote service in a packaged desktop window and continue to
use the same web UI in a standalone browser. The server remains responsible
for authentication, authorization, and media. Remote window isolation must
be verified on each WebView implementation. HTTPS deployments need a
trusted endpoint, such as a service behind a configured reverse proxy. The
explicit HTTP opt-in lets users connect to a service on a private LAN
without TLS.

## References

- [Tauri capabilities and remote API access](https://v2.tauri.app/security/capabilities/#remote-api-access)
- [Apple App Transport Security exceptions](https://developer.apple.com/documentation/bundleresources/information-property-list/nsapptransportsecurity/nsexceptiondomains)
