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

- Put **Connect to Server…** in the native **File** menu on macOS and
  under the title-bar **Menu** on Linux and Windows. On Windows, keep
  the system minimize, maximize, and close buttons alongside TorrPlay's
  **Menu** and **Help** buttons. Offer
  the same action from local startup errors so users can connect when the
  local service or engine is unavailable. The shell owns the dialog and
  its entry points.
- In the remote window, show **Open in browser** in place of **Connect to
  Server…**. Open the local window to choose another server from the
  dialog, or use `--server`.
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
- When the dialog opens, select the most recent successful server and fill
  its address and saved name, if any. Leave the form empty if no connection
  has succeeded. Preselecting a server never starts a connection.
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
  unencrypted status and offer **Forget HTTP approval**. Explain that this
  stops the open remote session and its TorrPlayer playback for that origin.
  Persist the removal and close request admission for that exact origin
  before reporting success. Cancel in-flight requests and replace the
  affected remote WebView with the shell's approval error. Invalidate
  pending launches and active native playback locally. Close relay response
  bodies, cancel their upstream reads, and stop the player immediately.
  Send no further HTTP requests to the origin while approval is absent,
  including authorization checks, final progress saves, or cleanup requests
  for preloads and credentials. Preserve unsettled saves for recovery.
  An already-sent save may still commit. Keep its ID so a later authorized
  session can read its receipt.
- Require a fresh explicit opt-in before contacting the origin again.
  A late successful response cannot resume the stopped session, even after
  reapproval. The **Unencrypted connection** label appears on the same
  title-bar line as the server address during an approved HTTP connection.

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

- Use ADR 17's in-page player chooser, **Play** and **Resume** controls,
  saved default, and one-time player override for **Built-in player** and
  **TorrPlayer** in remote sessions on Linux, Windows, and macOS. The
  shipped UI follows ADR 17's rules for navigation, reloads, and automatic
  advance. It requests a native launch only from a playback action. The
  desktop provides the choice in the page instead of the remote title bar.
- The desktop stores each remote default in `player.json`, keyed by
  normalized server origin. The remote **Default player** setting reads
  and updates only that origin's preference through IPC. An origin with
  no explicit preference inherits the local default when it is available
  remotely. If the preference is **Installed player**, or TorrPlayer or
  the bridge is unavailable, use **Built-in player** without changing the
  saved preference. A one-time override leaves both defaults untouched.
- On a TorrPlayer action, the web UI requests a short-lived, single-use
  grant for the selected video and active profile, then sends it through
  IPC. On a password-protected service, issue it under the existing web
  session. On a service without a password, issue it under the service's
  normal unauthenticated access policy. Apply the same target, profile,
  scope, expiry, and single-use checks in both modes. The handoff uses the
  active profile without asking for another sign-in or confirmation.
- Bring an already-playing TorrPlayer window forward when the current
  episode, profile, and issuing web sign-in match. A fresh grant is still
  required for this action. Finish and reap the previous player before
  dispatching a different selection.
- Before disturbing browser playback, validate the sender, exchange the
  grant, validate that the selected file is a video, and reserve the
  native launch. Bind the reservation to the WebView, navigation, issuing
  session, profile, and selected file. Grant rejection or unavailability
  leaves existing playback intact. Only after reservation does the web UI
  settle outgoing progress, reader, and preload under ADR 17. It then asks
  the desktop over IPC to prepare the reservation. The desktop rechecks the target and
  authorization, reads the resume snapshot, and owns the native preload
  and its cancellation. Preparation starts no process. The desktop
  dispatches TorrPlayer to the OS only when preload is ready, the user
  chooses **Play now**, or ADR 17's preload failure fallback applies. The
  web UI reads the preparation status over IPC to
  show ADR 17's preload view. **Back** cancels the reservation and
  **Play now** requests dispatch without waiting for preload readiness.
  Revalidate the reservation and authorization before dispatch. Expire
  abandoned reservations and roll back failed or canceled handoffs under
  ADR 17.
- Keep the exchanged credential in shell memory. Scope it to
  playback, episode switching within the authorized torrent, and the
  selected profile's progress for those files. Defer recovery for other
  torrents until a later authorized launch for the same origin, profile,
  and recorded torrent identity.
  Define grant issuance, exchange, scope, expiry, replay rejection,
  and revocation in OpenAPI before implementation. Use the existing
  progress endpoints and save receipt protocol.
- Apply HTTPS validation or remembered LAN HTTP approval to the grant
  exchange, authorization checks, metadata, profile and progress
  operations, preload, and media requests. Follow no redirects. Keep
  passwords, session secrets, grants, playback credentials, and media URLs
  out of logs and settings.
  If the web session expires, use its normal sign-in flow.
- Limit native credentials to their issuing authorization and to a bounded
  lifetime specified in OpenAPI. Issuer revocation, expiry, and password
  changes that invalidate authorization also invalidate its grants and
  credentials. Enabling password protection invalidates grants issued under
  the unauthenticated access policy. A native credential cannot extend its
  own expiry.
- While a reservation, startup, or playback is active, the desktop checks
  authorization with the service at least every five seconds, independently
  of media and progress traffic. The exchange counts as the first check.
  Allow no more than 15 seconds from the start of the most recent successful
  check, measured on the desktop's monotonic clock. Earlier known expiry or
  explicit invalidation takes effect immediately. At invalidation or loss of
  that check deadline, cancel pending work, close existing downstream relay
  bodies, cancel their upstream reads, and stop the player. This applies
  after HTTP headers have been sent and during a single continuous GET.
  Late responses cannot restart playback after the desktop stops it.
- A remote web UI with the bridge enabled asks the desktop over IPC to
  invalidate the issuing session before clearing its web sign-in. The
  desktop stops work and active playback for that session, discards its
  credentials, and acknowledges the invalidation independently of the
  server. The web UI makes its bounded server revocation attempt and
  clears its stored sign-in even if that attempt fails. Report unconfirmed
  server revocation. Any surviving server authorization remains bounded
  by its existing expiry. Subsequent native playback needs a new grant.
  When the bridge is disabled or the UI runs in a standalone browser, use
  normal web sign-out. If a previously available bridge fails to acknowledge
  invalidation, still clear the stored web sign-in while the document is
  open. Report that native shutdown could not be confirmed and direct the
  user to the desktop window's close control to stop its native playback.
- Once the desktop stops on invalidation, preserve unsettled progress for
  recovery with fresh authorization. Skip the final save with an invalid
  credential. A save sent earlier can have an uncertain outcome and keeps
  its receipt ID for recovery.
- After authorization, reconcile matching pending saves under the recovery
  rules below, then read the latest committed position, viewed state, and
  revision for the selected profile and video. Use this order at launch and on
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
  for each submission. On a profile change, the web UI asks the desktop to
  invalidate the old selection and waits for acknowledgment before using
  the new profile for launches. Cancel pending grant exchanges,
  reservations, and native startups for the old profile, including changes
  within one document. A player that has already reported ready keeps its
  original profile. A change of sign-in also invalidates the old session
  under the sign-out rules above.
- Use [ADR 17's bounded preload and launch lifecycle](0017-player-choice.md#external-player-preload)
  and the file-scoped loopback relay model. The web UI settles the reader
  and preload it owns before native preload begins. The shell settles
  playback and resources it owns, uses the standard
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
  profile before recovery using a fresh grant from the web session.
  Reconcile that profile's pending saves within the newly authorized
  torrent, including saves for other episodes. Keep records for other
  torrents until playback authorizes them. Confirm the torrent
  identity before recovery. If a temporary torrent was re-added under
  a new ID, look up its current registration by the recorded info hash.
  Persist the save ID, expected revision, and sample without credentials
  or relay URLs.
  Local and remote recovery journals require `format_version` 1. Leave
  unsupported files untouched.
- Closing the remote window ends playback it started. If the connection
  remains approved and the credential valid, give the final save ADR 17's
  bounded shutdown interval and make a bounded token revocation attempt,
  even if playback exceeded its shutdown deadline. Preserve unresolved
  saves and discard local credentials. If LAN HTTP approval was lost, stop
  locally under the remembered approval rules and let server-side
  credentials expire. After the bounded finish, keep the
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
  usable copy of the starting database for rollback. The receipt schema and
  migration are described in
  [ADR 8](0008-database.md#schema-initialization-and-migration).

### Local integration

- Enable a dedicated TorrPlayer IPC bridge for the remote WebView. Limit
  it to availability, the current origin's player preference, reserving,
  preparing, reading preparation status, skipping the preload wait or
  canceling a bounded playback request, and invalidating that window's
  profile selection or issuing session. Verify the reservation binding for
  every operation on a reservation. Availability, preference, and identity
  operations require the appropriate view, origin, and identity checks
  without requiring a reservation. Preparation status carries only the
  progress and outcome needed by the chooser. A
  reservation requires a service-issued grant. At the native boundary require
  the registered remote WebView, its top-level frame, and the exact
  configured origin. Reject messages from subframes and stale navigation
  contexts, unknown operations, and malformed or oversized requests
  before dispatch. Keep the remote view outside local-window capability
  scopes. The bridge exposes no filesystem, shell, opener, plugin, or
  general application commands.
- Verify the sender with native frame and origin information. On macOS,
  check the WKWebView message's frame information, including main-frame
  status. On Windows, use WebView2's top-level web-message event and
  validate its native source. On Linux, require a WebKitGTK transport
  that can establish top-level delivery independently of the page.
  The generic Wry IPC request's URL cannot establish frame identity.
  Leave the bridge disabled on any runtime until its transport can verify
  the frame and origin. Keep built-in playback available there.
- Connecting authorizes the configured origin to use this limited bridge.
  An authorized top-level page can request playback without proving a
  user gesture. Its scripts can therefore launch TorrPlayer without a
  click if they obtain a valid grant. The shipped UI sends launch requests
  only on playback actions. Explain this scope in **Connect to Server…**
  and the CLI help. The LAN HTTP opt-in also explains that a party able to
  modify the connection can act as the configured origin. The shell
  selects the bundled executable,
  constructs media URLs, and controls all arguments. The request carries
  no program path, command arguments, arbitrary media URL, password,
  browser cookie, or browser session token. Bound pending work and cancel
  invalidated requests on navigation or window close. Loss of LAN HTTP
  approval stops the connection and active playback under the
  [remembered approval rules](#remembered-lan-http-approval).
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
   only the configured origin. Verify that the approved top-level WebView
   can query TorrPlayer availability, change only its own player default,
   and submit a valid playback reservation. Reject messages from both
   same-origin and cross-origin subframes, stale or wrong-origin views,
   and malformed, oversized, or unknown requests. Verify that missing
   native frame or origin evidence leaves the bridge disabled and the
   built-in player usable. Verify that remote frames cannot invoke other
   native commands, plugins, or channels.
   Check that Connect and CLI help disclose the origin's authority to
   launch TorrPlayer, including the effect of LAN HTTP interception.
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
   when the dialog is dismissed. Exercise the server picker during a pending
   remote playback request. Verify that canceling or changing servers
   invalidates a request whose grant exchange is delayed. Exercise repeated
   and different remote origins and closing and reopening either window across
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
4. On each packaged runtime with TorrPlayer available, compare local and
   remote **Play**, **Resume**, the player chooser, the saved default, and
   the one-time override. Verify the remote default survives restart and
   stays isolated from other origins and the local default. Check inheritance
   and fallback when the local default is **Installed player** or the bridge
   or TorrPlayer is unavailable. Verify native launch and seeking over HTTPS
   and approved LAN HTTP. On a password-protected service, sign in through
   the web UI once and verify successive native launches use the active
   profile without another password prompt or profile picker. Repeat on a
   service without a password and verify that its grants remain scoped.
   Verify that ordinary Watch navigation, reload, and automatic advance in
   the shipped UI send no native launch request. With a test page on the
   approved origin, verify the bridge can launch from a valid grant without
   claiming a user gesture. Exercise Back, Forward, and file changes during
   a pending launch. Reject invalid targets, expired and replayed grants,
   and grants for another origin, profile, or file. Check that requests
   never follow redirects.
   Confirm that a relay URL serves only its registered file. Switch episodes
   in both directions and verify per-file resume and progress, relay
   replacement, and rejection of late events for the outgoing file. Test
   cancellation, launch failure, and a Windows service client installed
   without TorrPlayer. Verify a rejected grant or failed reservation leaves
   built-in playback intact. Verify a successful reservation lets the web
   UI settle its progress, reader, and preload before the desktop prepares
   native preload. Verify preparation starts no process and the desktop
   dispatches only after readiness, **Play now**, or the fallback. Cancel at
   reservation and during preload and verify the outgoing playback recovers.
   Check the preload view reports the desktop reservation's state. Verify
   **Play now** skips the wait only for that active reservation, and a
   stale request cannot dispatch playback.
   With two person profiles that have different saved positions,
   change the active web profile between launches and verify each launch
   uses the appropriate saved position. Test the start position
   without saved progress and the retry after a progress read failure.
   Change the profile without navigating between reservation and
   preparation, and again between preparation and player readiness.
   Verify the old pending launch is canceled in both cases and a ready
   player keeps writing progress to its original profile.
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
   with fresh native authorization for the original server, profile, and
   torrent. Start playback for a different torrent and verify it leaves
   the pending record untouched. Return to the recorded torrent and
   verify recovery runs before reading the resume snapshot.
   On reopen and on an episode switch, reconcile a retained save that changes
   the committed position. Verify that resume and the first new save use
   the position and revision after recovery. Verify that saving remains
   suspended while a matching record is unresolved. If recovery changes the
   revision after playback starts, verify that a new playback from the
   recovered snapshot is required before saving resumes.
   On an approved LAN HTTP connection, hold a relay GET open while the
   service would still authorize playback. Choose **Forget HTTP approval**
   and verify the relay body closes, its upstream read is canceled, and
   TorrPlayer stops without waiting for the next authorization check. Check
   that the remote window shows the approval error and that neither the
   WebView nor the shell sends another HTTP request to that origin,
   including authorization checks, progress saves, and cleanup requests.
   A late success must leave playback stopped, and recovery of an unsettled
   save must wait for fresh approval and authorization. Verify that the
   local window remains usable and that approvals for other origins remain
   intact. Exercise a new connection to another approved origin and a
   connection over HTTPS.
   Close the remote window during playback and verify final progress settles
   before valid native credentials are discarded. Simulate sign-out,
   expiry, and revocation during reservation, active playback, and an
   episode switch. On a service without a password, enable password
   protection during playback. Hold one media GET open without further
   media or progress requests. Verify invalidation or loss of authorization
   checks closes the downstream body within the check deadline and cancels
   the upstream read. Delay a successful check beyond that deadline and
   verify it cannot restart the player. Reject or time out server revocation
   on sign-out and verify the player still stops locally when IPC can
   acknowledge invalidation. With the bridge disabled, verify normal
   sign-out. Simulate a missing acknowledgment from a previously available
   bridge and verify the web session is cleared before the window closes,
   the user sees why native shutdown is unconfirmed, and reopening does
   not restore the old sign-in. Verify pending launches and episode switches stop
   on invalidation and that no new progress save
   uses the invalid credential. Reconcile a save whose outcome was
   uncertain at the time of revocation after fresh authorization.
   Verify that browser playback remains available.
5. Update the service client and macOS application references when the mode
   ships. Document the dialog, saved servers, CLI launch commands, HTTPS
   default, how to grant and forget LAN HTTP approval, the risks of plain
   HTTP, the shared player chooser and active-profile behavior, failure
   messages, and reverse-proxy setup.
   Include these instructions in the offline Help from [ADR 14](0014-offline-help.md).

Extend the existing remote smoke suites below to cover the IPC bridge and
shared playback controls before shipping.

| Platform | Automated coverage | Packaged checks still pending |
| --- | --- | --- |
| Linux | The CI release client on Ubuntu with a fixture companion. The HTTPS fixture uses a temporary CA scoped to the test processes. It covers native playback, a WebKit certificate rejection after a successful probe, and recovery from a failed WebKit page load. | Installed Debian and Fedora clients with the packaged TorrPlayer. |
| Windows | The instrumented x64 development client with the fixture companion and the staged Windows TorrPlayer runtime. | Installed service MSI on x64 and ARM64, including remote mode with the TorrPlayer feature omitted. Trusted HTTPS playback and WebView2 failures after a successful probe. |
| macOS | An Apple Silicon macOS 26 protocol build with the fixture companion and a signed package with its bundled TorrPlayer. | Remote smoke in installed Intel and macOS 15 packages. Trusted HTTPS playback and WKWebView failures after a successful probe. |

## Consequences

Users can open a remote service in a packaged desktop window and continue to
use the same web UI in a standalone browser. The server remains responsible
for authentication, authorization, and media. Connecting grants the
configured origin a limited native playback capability. Verify command and
storage isolation on each WebView implementation. HTTPS deployments need a
trusted endpoint, such as a service behind a configured reverse proxy. The
explicit HTTP opt-in lets users connect to a service on a private LAN
without TLS.

## References

- [Tauri capabilities and remote API access](https://v2.tauri.app/security/capabilities/#remote-api-access)
- [Apple App Transport Security exceptions](https://developer.apple.com/documentation/bundleresources/information-property-list/nsapptransportsecurity/nsexceptiondomains)
