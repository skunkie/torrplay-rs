<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

# 23. Let Android users keep the engine running for background transfers

- Status: accepted
- Accepted: 2026-12-24
- Date: 2026-12-24
- Revised: 2026-12-26

## Context

[ADR 20](0020-android-delivery.md) suspends ordinary transfers when TorrPlay
leaves the screen. Disk downloads and streaming to another app both need
a user-controlled way to keep the engine available.

Two controls govern different things. The shared
[background downloads](../lifecycle.md#background-downloads) setting lets
the engine fetch missing pieces while no reader needs the bandwidth.
Android separately decides whether the app can keep running when hidden.
Changing the shared setting alone cannot keep the service alive.

## Decision

On Android, offer **Keep foreground service on**
under Settings → Playback and cache. Default it to off. This amends
ADR 20's rules for activity detachment and leaving foreground mode after
playback. Apply the network isolation rules below throughout the Android
engine's lifetime, including while the app is visible.

### Relationship to LAN access

[ADR 24](0024-android-lan-server-mode.md) adds an
**Allow access from other devices** switch in the same APK for phones,
tablets and Android TV. The private listener stays available. Foreground
promotion, disk downloads and external player grants never authorize
LAN access on their own. Each new session needs fresh local approval.

Enabling LAN access requires a running foreground
session. Obtain the owner's consent to both if the service is off.
Turning off LAN access closes the LAN listener and its connections,
then reapplies the ordinary transfer policy. Keep the foreground session
and valid local player grants. An explicit foreground Stop clears both
preferences and closes LAN access before demotion. Network replacement
cannot transfer LAN approval to the new network.

Apply the same requirement for interface isolation before listening to
both incoming peer sockets and the
[LAN listener](0024-android-lan-server-mode.md#network-boundary).
If isolation cannot be enforced, leave the affected listener closed.
The private loopback listener remains independent.

While serving, use the normal library policy even when hidden. Allow the
first remote request after idle to activate a torrent. Apply the hidden
transfer restrictions below whenever the LAN listener is inactive.
Keep the network restrictions, upload policy, download setting, reader
priorities, single notification and Android service limits in both modes.

### User controls

Save the switch immediately in private device preferences. Keep it out
of server settings, library backups and the progress journal. Explain
the ongoing notification, battery use, network traffic and Android time
limit before enabling it. Save the initial opt-in only after promotion
succeeds. Canceling the prompt leaves the setting off.

Start only from a visible, authorized activity on an approved network.
On subsequent visible launches, check the saved preference and authorize
again before promoting. Never start at boot or replay a previous session.
Distinguish a saved preference from an active foreground session. Show
when the preference is on but the service has been interrupted.

Keep the engine available through screen lock, app switches, rotation
and removal of the activity from Recents while Android permits it.
An empty library, completion of the last download or disabling **Download
to disk when idle** does not turn off the foreground service. When hidden
without LAN serving or eligible work, suspend peer traffic and discovery.
Preserve the Android upload policy and private loopback access.

Turning the switch off or using the matching notification or native
action clears the preference and ends the foreground session. Revoke
external grants and cancel their streams. Stop the engine when hidden.
While visible, normal in-app transfers can continue.
Keep saved torrent states, partial files and resume data intact.

### Which torrents may transfer while hidden

Use the application's saved download setting and the user's requested
torrent state. Count incomplete, persisted torrents whose saved state
is `started`, including those awaiting metadata. Immediately exclude
completed, removed, failed, and manually paused torrents.
Playback temporarily disables background fetching and can pause engine
registrations. Neither action changes the user's intent or removes a
torrent from the session. Honor a manual pause or a settings change even
while playback masks its effect.

For background disk downloads, require both configured and effective storage to be
`disk` with no pending [storage transition](0009-disk-storage.md#transitions).
Reconcile eligibility separately from the lifetime of the service.
Compare the exact set of admitted torrents with the last successfully
applied set for the same session and policy revision. A status poll with
no change must leave in-flight tracker requests running. Equal counts
alone do not establish that the same torrents remain eligible.

- **Disk to memory.** Suspend background work for that torrent. If it
  already belonged to the session, keep its place until the change settles,
  even if it was the last download. Remove it on success. On rollback to
  disk, recheck all eligibility rules before resuming.
- **Memory to disk.** Exclude the torrent during the change.
  Admit the torrent to a still-active session only after success, if it
  still needs data. A rollback to memory leaves it excluded.

Apply the same rules to staging failures. A failed rollback that leaves
the torrent failed removes it. If the transition ends with inconsistent
modes, exclude the torrent and surface the storage error. Manual pause,
removal, completion, and Stop take precedence over pending changes.
Discard late results for a replaced torrent or session. Finishing a
transition cannot restart an ended session.

### One engine and one notification

Keep the private started and bound `BackendService`, Rust runtime, store,
and loopback access rules from ADR 20. Move foreground promotion, notification
updates, and demotion under the service's control. Give each foreground
session a fresh ID. Keep it across backend replacement during an approved
network change so the notification still controls the same session.
Bind grants and endpoint operations to the backend generation that created
them. Serialize transitions,
including those triggered by engine events. Ignore stale completions and
notification actions.

Combine application settings and torrent records with engine observations
of completion, failure, and storage changes. Reconcile at session start,
on changes, and after reattachment. Subscribe before taking the initial
snapshot and reconcile again on missed events. Keep this working without a
WebView. Use a private native interface for status and control. Do not add
a public listener for service control, expose credentials or depend on UI polling.

When hidden without the foreground service, suspend transfers and shut
down after the reattachment interval. With the service active and LAN serving
off, allow eligible disk transfers and on-demand reads through valid
ADR 20 grants.
Allow memory and disk torrents for these reads even with downloads off.
A grant alone never keeps a torrent running. While a content GET is open,
admit its torrent under the same network fence. Validate the request
before registering demand. Block new opens during policy changes. Recheck
the revision and the exact reader set when admitting either streams or
disk downloads. Reconcile on reader arrival and departure. Preserve
manual pause, temporary expiry and ADR 22. Pause background downloads
while any reader is active or idle.
Do not wake unrelated memory torrents. Revoke built-in grants on detach.

Use one ongoing notification with aggregate transfer rates, the number of
distinct torrents being streamed and a **Turn off foreground mode** action.
Count active and idle playback readers once per torrent, excluding preloads
and background downloads. Use the selected app language for the title,
action and rates.
Refresh the text on language changes even when transfer counts and rates
are unchanged. Android controls the icon tint and background.
Omit private identifiers. Tapping it opens
TorrPlay. Request notification permission when appropriate. If
[notifications are denied][permission], let users turn off foreground mode
in Settings. When Settings is unavailable, provide a native **Turn off
foreground mode** button. Reattach silently. A stale action cannot stop
a newer session.

Remember metered consent for the current Android network across activity,
service and process restarts. Store only the approved network handle and
boot count in private device storage. Discard approval on network loss,
replacement or reboot. If the boot count is unavailable, keep consent
only in memory. Approval alone never starts a foreground session.

A new activity first binds to any live service for native status and the
**Turn off foreground mode** action. This path must work before network
prompts, WebView startup, or sign-in. Expose only active sessions and
their controls. This path cannot start the engine, authorize traffic, or
reveal library data.
Reuse valid consent. Declining a fresh prompt must leave the action
accessible for any session still active. Remove controls for ended sessions.
Reattaching for control alone must never resume suspended transfers.

Foreground Stop immediately revokes external player grants and closes
any active LAN listener. It leaves built-in
checkpoints intact. A failed player launch does not end foreground mode.

### Transfer policy ownership

Fence traffic synchronously on the service thread. Keep only the latest
pending policy on a dedicated worker. Prepare one archive at a time on a
separate worker. Allow one queued preparation while a timed-out request
drains. Refuse new archive requests while that queue is full.

The backend owns an admitted pause or resume through completion. A lost
control connection cancels the wait. The next transition and shutdown
join any unfinished mutation before touching the same state. A failed
mutation prevents reopening traffic on that backend. Keep the user
preference and service permission for background pieces independent.
The scheduler requires both permissions and no readers.

### When transfer restrictions fail

Before changing which transfers may run, block new work outside the target
set, including pending activations and reconnects. Acknowledge the change
only after all affected registrations and network workers have applied it.
Keep the previous restrictions during a transition to a less restrictive
policy until the new policy is ready. Never clear all restrictions as a
recovery step.

A failed pause, timeout, or lost reply leaves the result unknown. Close
admission to all engine traffic immediately, cancel outstanding network
work, and show that stopping is in progress. Do not dispatch a player or
report a successful Stop. Allow one bounded attempt to reconcile the
actual state with the latest permitted set, only if traffic is contained
and the backend, session, and network generation still match. Give
each change a revision so a late request cannot undo a newer policy.
Ignore stale replies. Reopen only the confirmed set. A newer Stop or
network loss supersedes recovery.

If containment or reconciliation cannot be confirmed, shut down the
backend immediately. Revoke grants,
cancel streams, end the session, and remove the foreground notification.
Preserve resume data and pending checkpoints. Never infer a final viewing
position from forced shutdown. Tell the user which operations were
interrupted and why, on return if hidden. Require an explicit restart
after teardown. Android's service timeout takes precedence over retries.
Only the service that bound the process may release the binding. Wait
for its runtime to drain and release that binding before a replacement
service binds the process, even if Android already destroyed the old
service.

### Network changes and temporary blocking

Track the default network through Android's [network callbacks][network].
Serialize events with session transitions. Track the callback registration,
network identity, and a generation for each new default. Ignore callbacks
and queued work from superseded registrations or networks. On a switch,
suspend transfers until the new default's capabilities and blocked status
are known. Never treat an unknown network as permission to transfer.

Callbacks alone cannot prevent a connection from following a new default
before the service receives the event. Bind every outbound engine socket
before use and resolve names on the approved network using Android's
[network-specific socket and DNS APIs][network-io]. Cover TCP and UDP
peers, tracker requests, DHT, and metadata retrieval from engine startup,
including retries and connection pools. Keep loopback traffic independent.
Disable any transport that cannot enforce the binding. Never fall back to
the system default on a bind or lookup failure. Use Android's
[DNS resolver](https://developer.android.com/reference/android/net/DnsResolver)
with a cancellation signal. Cancel outstanding queries on suspension or
shutdown and discard late answers from a previous session.

On Android, override [ADR 2](0002-engine-selection.md)'s default of
listening for peers on every interface. A second network can receive
incoming connections even while the approved network remains the default.
Keep incoming TCP disabled unless the listener can be confined to the
approved network before it begins listening. Checking a peer after
`accept()` is too late. Apply the same rule to IPv4 and IPv6.

Restrict UDP reception and replies to the approved network, including
DHT queries arriving on sockets also used for outgoing requests. Drop
datagrams from other networks before processing or replying. If the
receiving network cannot be verified, disable the affected responder.
If it cannot be separated from outbound use, disable that transport.
Keep independently isolated outbound peer connections available.

On replacement or loss, close old listeners, accepted connections, and
datagram sockets as well as outbound connections. Cancel pending lookups
and discard stale results and queued replies before admitting work on a
replacement. Recreate listeners only after verifying the new binding.
Apply this to engine-wide discovery even when every torrent is paused.
Binding protects against a change of network identity. If the same network
becomes metered, stop unapproved traffic as soon as Android reports the
change. Bytes sent before that notification may still be charged.

- When a new default replaces the old one without a loss event for the
  current default, keep the foreground session suspended during verification.
  If the replacement is approved and unblocked, resume eligible downloads
  after reader release. Revoke external grants on network replacement.
- Loss with no replacement or unapproved metered access ends the session.
  Fence traffic and revoke grants. Preserve pending built-in checkpoints.
  Require explicit activation or a later authorized return to the app.
- If Android blocks access while the same default remains, suspend network
  work and retain the foreground session. [Doze][doze] can interrupt traffic.
  A stalled socket, zero throughput, or a temporary block alone does not
  establish network loss. On unblock, recheck the current network, consent,
  session, playback restrictions, and eligible torrents before resuming. Stop,
  actual network loss, and Android's service timeout still apply.

### Other interruptions and recovery

- End foreground mode before a local picker backup or restore. Do not
  start it during a picker operation or backend replacement. Under
  [ADR 24](0024-android-lan-server-mode.md#remote-backup-and-restore),
  remote archives use the existing approved session. They cannot start
  or extend foreground mode. Detaching cancels picker transfers and
  built-in grants while remote clients and external grants remain active.
- Use Android's [dataSync service type][types] for the transfers. On
  Android 15 and later, for apps targeting API 35 or higher, Android allows
  [six hours of background dataSync work in 24 hours][timeouts] across
  the app. Bringing the app to the foreground resets the timer. Playback
  and foreground mode share this allowance, including idle time. Do not
  promise overnight operation or display a countdown based only on the
  current session.
- On `Service.onTimeout`, reject new work, revoke playback access, cancel
  the session, and call `stopSelf()` within Android's deadline. Do not
  wait for network calls, checkpoint writes, or engine teardown before
  stopping the service. Drain outstanding work before reopening the store.
  Explain the interruption on return. A timeout is not a viewer's Stop.
- Keep `START_NOT_STICKY`. Android can [stop the whole app][task-manager]
  without a cleanup callback. After process death or reboot, recover
  persisted data and pending checkpoints on the next visible launch.
  After a system interruption, keep the preference but require a visible,
  authorized launch or return to resume. Never replay a grant or schedule
  a worker to bypass the time limit. Android 15 and later prohibit apps
  targeting API 35 or higher from starting a [dataSync service][types]
  directly from `BOOT_COMPLETED`.

## Alternatives and consequences

A second service would still share Android's time allowance and would
complicate ownership of the database and notification. Scheduled jobs
cannot guarantee continuity of the current peer connections. The
`specialUse` type is for work outside the defined service types. Android
already covers uploads and downloads under `dataSync`.

The user can leave a download running without keeping the screen on.
This consumes battery and data, and Android can interrupt the transfer.
The LAN listener shares the same foreground session and time
allowance. Unattended startup and changes to seeding policy remain
separate decisions.

## Validation before release

Use controlled seeders and peers on an isolated test network. On Android 17
and later, [local network protections][lan] can block LAN traffic for apps
targeting API 37 or higher before TorrPlay handles it. Run the isolation
tests with the same APK before and after granting `ACCESS_LOCAL_NETWORK`.
Use routed peers outside the LAN when permission is absent. Verify that
permission alone never starts serving.

Before each isolation test, verify reachability independently of TorrPlay's
transfer restrictions. Use control sockets in the same app with the same
permissions and peer endpoints. On each interface, complete TCP connections
in both directions and exchange UDP requests and replies over IPv4 and IPv6.
Capture both ends. Repeat the controls after restoring the test network
to its initial state. If a control fails, mark the affected case
inconclusive, fix the setup, and rerun it. Silence alone cannot establish
isolation.

Separately test the shipping APK on Android 17 or later without granting
LAN permission. Verify that approved transfers work with a routed seeder.
Record any platform denial of LAN access separately from TorrPlay's
isolation results.

- When establishing ADR 20's minimum supported version, verify that
  [`onBlockedStatusChanged`][network] reports the initial state and later
  changes on the oldest supported device. The callback requires API 29.
  The current test APK requires API 30. Require a verified equivalent
  before supporting an older version without this callback.
- Exercise foreground mode on and off with a controlled seeder on the oldest
  supported Android version and on Android 15 or later. Verify bytes on disk
  with the screen locked, the activity destroyed, and the WebView absent.
  Confirm one engine and one store on return.
- Test no peers, pending metadata, completion, manual pause, removal, and
  disabling downloads. Exercise both storage directions while hidden with
  success, staging failure, rollback, and failed rollback. Check the last
  download separately and deliver a late completion after Stop.
- Check the default is off. Enable foreground mode with no torrents and
  disk downloads disabled. Lock the screen and confirm one ongoing
  notification, no peer traffic and no DHT replies. Complete a download
  and confirm the service stays up. Verify that an authorized relaunch
  honors the saved switch and that disabling it from the notification
  persists across process death. Deliver a stale action to a new session.
- Run one incomplete disk download, an unrelated memory magnet awaiting
  metadata, and external playback of a third torrent. Verify that
  only requested memory torrents wake and disk downloads resume when
  readers expire. Test simultaneous grants with disk downloads disabled.
- Exercise repeated taps, stale actions, launch failure, notification
  denial, player seeks, archive exclusion, and activity recreation during
  promotion and shutdown.
- Approve a metered network, stop the service and reopen on the same
  connection. Verify no repeat prompt, including after process death.
  Reconnect or reboot and verify that metered access requires approval.
- Deny notifications, approve a metered network, then recreate the activity
  during downloads and external playback on that same network. Verify
  no session dialog appears and **Turn off foreground mode** works before
  sign-in. Repeat with sign-out while temporarily blocked.
- Saturate checkpoint saves during launch and cancellation. Detach during
  preload, block and unblock during handoff, and complete the last download
  between policy application and the next status poll. Verify that no stale
  player launches and the empty queue stops peer traffic.
- Reopen immediately after a service timeout while shutdown is still
  draining. Verify the old service cannot clear the new network binding.
- While streaming, switch to an unapproved metered network.
  Verify that the service stops, the player grant stops working, and no
  final position is written. Decline the fresh prompt on return. Verify
  no stale notification actions remain and no peer traffic resumes. Reconnect to
  the original network while hidden and verify the service stays off.
- Fail the second of several pauses and drop the acknowledgment after a
  successful restriction. Exercise Stop and playback handoff, including
  late replies after a new session starts. Verify bounded recovery or
  shutdown, no unintended resumes, and accurate interruption messages.
- Delay network callbacks while switching from Wi-Fi to unapproved mobile
  data. Capture both interfaces during peer reconnects, DNS queries,
  tracker retries, and DHT activity. Require zero engine traffic on the
  unapproved network. Inject binding failures and verify no fallback.
- Keep the approved default active and connect a second, unapproved
  network. From controlled peers on both networks, attempt incoming TCP
  connections and send UDP DHT queries over IPv4 and IPv6. Verify that the
  unapproved interface accepts no peer connections and sends no engine
  replies. Repeat during a delayed switch with an open peer connection
  and a queued reply. Force listener isolation to fail and verify that
  incoming traffic stays disabled while approved outbound transfers work.
- Force Doze and temporary network blocking separately from disconnecting
  the device. Verify the foreground session survives blocking and ends on loss
  or unapproved metered access. Verify that reconnecting after Stop or
  loss cannot restart work.
- While streaming, switch directly between two approved networks.
  Delay verification of the replacement, then deliver stale loss and
  unblock events from the old network. Verify that the old grant is
  revoked, no final position is saved, and only the existing foreground
  session resumes after verification, cleanup, and reader release.
- Block and unblock the same network. Verify the service survives,
  valid grants can seek again and no external progress was recorded.
- Shorten the Android timeout using the [documented test controls][timeouts].
  Exercise quota exhaustion, system Stop, process death, and reboot. Verify
  prompt service exit, intact partial files, checkpoint recovery, and no
  automatic background restart. Measure battery and data use on ARM64 hardware.

[types]: https://developer.android.com/develop/background-work/services/fgs/service-types
[timeouts]: https://developer.android.com/develop/background-work/services/fgs/timeout
[permission]: https://developer.android.com/develop/ui/views/notifications/notification-permission
[task-manager]: https://developer.android.com/develop/background-work/services/fgs/handle-user-stopping
[network]: https://developer.android.com/reference/android/net/ConnectivityManager.NetworkCallback
[network-io]: https://developer.android.com/ndk/reference/group/networking
[doze]: https://developer.android.com/training/monitoring-device-state/doze-standby
[lan]: https://developer.android.com/privacy-and-security/local-network-permission
