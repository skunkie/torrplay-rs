<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

# 24. Offer optional LAN access in one Android APK

- Status: accepted
- Accepted: 2026-12-26
- Date: 2026-12-25
- Revised: 2026-12-26

## Context

A household may use an Android TV, a spare phone or a tablet to serve
TorrPlay clients. The first request may arrive after a long idle period
with the screen off. A client must be able to add a magnet and start a
stream without playing anything on the Android device first. A household
member should be able to open the server address in a browser, manage
the library and watch a video without installing a client. A television
with a built-in DLNA player should also be able to discover the library
and play a file.

[ADR 20](0020-android-delivery.md) keeps the Android backend private.
[ADR 23](0023-android-background-engine.md) allows selected transfers
when the activity is hidden. Keeping the service alive alone neither
exposes an API nor admits all the work a remote client can request.

## Decision

Ship one ARM64 release APK for phones, tablets and Android TV. Keep one
application ID, signing identity, upgrade path, data directory and
library per installation. Use ADR 20's minimum OS baseline and x86_64
for emulator tests. Upgrading, restoring a library, changing device type
or connecting a remote control must never enable LAN access.

In the Android app, use **Settings → Network and DLNA** for network
configuration. Show the following groups in order.

1. **External access** contains **Allow access from other devices**,
   **Listen address**, **Port** and **Allowed hosts**. Default access
   to off. Show this group only in the local Android app. Place **Copy**
   beside the active address.
2. **DLNA** reuses **Share with TVs over DLNA** and **Name on the network**.
   Default sharing to off and the name to `TorrPlay`. Explain why sharing
   is unavailable until an eligible LAN listener is active. Allow users
   to clear a saved sharing preference or edit the name while inactive.
3. **Peers** retains the peer limit, DHT and additional trackers.

Leave the **Keep foreground service on** switch under **Settings → Playback and
cache → Background operation**. **Download to disk when idle** and
**Default player** stay on the Playback and cache page.

Expose observed DLNA discovery status on every platform. Preserve
desktop, standalone server and Docker defaults, access rules and
discovery policies. Use the same local network definition and
authentication rules for each supported operation on every platform.

| Keep foreground service on | Allow access from other devices | Share with TVs over DLNA | Behavior while hidden |
| --- | --- | --- | --- |
| Off | Off | Inactive | Suspend transfers and shut down after the reattachment interval. |
| On | Off | Inactive | Keep the private service for eligible downloads and local player grants. |
| On | On | Off | Serve the bundled web interface and API under the ordinary library policy. |
| On | On | On | Also announce the library and serve DLNA players on the approved private IPv4 binding. |

LAN access requires the foreground service. If it is off, offer to
enable it during LAN setup without leaving Network and DLNA. Enabling
the service alone never enables LAN access. **Download to disk when
idle** remains an independent library setting in every mode.

Use one manifest with mobile and [TV launcher entries][tv], a TV banner,
and optional touchscreen and Leanback features. Make setup, status,
recovery and **Turn off foreground mode** usable with a directional pad
and Back. TV playback changes, discovery beyond DLNA, Stremio, MCP,
Internet publishing and unattended boot are outside this decision.

### One service and two HTTP listeners

Keep one started and bound Android service, one Rust runtime, one store
lock, one application and one engine. The service owns both HTTP listeners.
The activity can detach and be recreated without restarting either
listener, canceling clients or creating another engine.

- Keep ADR 20's ephemeral loopback listener and native bridge for local
  administration. Only local controls can enable or disable LAN access,
  select a network, change the HTTP binding or allowed hosts, or
  perform recovery.
- Give the same application a separately supervised HTTP listener for
  the web interface, API clients and optional DLNA. Keep the bridge
  secret, control routes, local media grants, document picker, profiler
  and diagnostic listeners off this router. Never forward LAN requests
  through the bridge. Preserve the actual peer address for host checks,
  throttling and logging.
- Supervise the listeners separately from application startup. Keep the
  private router on loopback behind the bridge. Build the LAN router
  from shared handlers without the private wrapper. Give each listener
  its own cancellation and drain handles. Join both before releasing
  the store.

### Local setup and access

1. From a visible, authorized activity, choose the current approved
   Wi-Fi or Ethernet network. Show the address, default port 8642 and
   any additional allowed hosts. Validate hosts with the shared parser.
   Ask before leaving Network and DLNA with unapplied binding edits.
   Keep the HTTP binding, allowed hosts and foreground preference in
   private device storage, outside API settings and backups. Scope LAN
   approval to the current foreground session and approved network.
2. Show the proposed origin, for example `http://192.168.1.20:8642`, and
   whether a password is set. Explain that enabling external access also
   makes the web interface available at this address. Once serving, let
   the owner copy the browser URL without any credentials. Allow HTTP
   on a trusted LAN with or without sign-in. Explain that HTTP leaves
   passwords, tokens, requests and streams exposed to interception or
   modification. A password controls access but does not encrypt traffic.
   A reverse proxy may provide TLS
   under the same [proxy rules](../lifecycle.md#listening) as elsewhere.
   TorrPlay sees the proxy as the peer. A proxy with a private address
   can therefore expose DLNA to outside clients even with an API password.
   Exclude `/dlna` and its entire subtree from proxy forwarding unless the
   proxy independently restricts access to trusted clients. Apply this
   rule even when DLNA is off because an API client can enable it later.
3. Explain that whenever authentication is off, any local client can
   change data, delete torrents or set the first password. Any such
   client can also download a backup containing profiles and viewing
   history or replace the entire library without approval on the device.
   Restore can remove downloaded data. Backups, original torrent files
   and full tracker URLs in settings can contain private tracker passkeys.
   Warn owners before they confirm access. Recommend setting a password
   first and protecting archive transfers with TLS. Profiles do not
   isolate users. Explain the available recovery options and the risk
   of lockout without a secure screen lock.
4. Explain that anyone who can reach the listener can attempt to sign
   in when a password is set. Selecting Wi-Fi or Ethernet limits the
   receiving interface, not where clients come from. For example, a
   global IPv6 address can be reachable from the Internet if the router
   and firewall allow it, even without port forwarding. Advise the owner
   to check [inbound filtering][filtering] before enabling access and
   after network changes. Show this warning even during password-free
   setup because a client can set a password later.
5. Show whether the saved DLNA preference will take effect. Warn that
   anyone allowed to change API settings can enable DLNA while serving,
   including local clients without a token when no password is set.
   Explain that DLNA lets private-network clients browse and play media
   without signing in, even when the API has a password. They can see
   recently viewed files and resume positions from the shared device
   profile. Their playback can update that history. Keep a short password-free playback warning
   beside the DLNA switch. Show the full warning when the user turns on
   sharing. Cancel leaves the switch off. Confirmation updates the draft
   and Save applies it.
6. Explain background limits, metered traffic and the ongoing notification.
   Obtain explicit confirmation and any required Android permissions.
   Canceling setup leaves the previous service and settings unchanged.

### Shared access and authentication rules

Use the existing [authentication](../lifecycle.md#authentication) and
[listening](../lifecycle.md#listening) policies on every request. Share
the server middleware and credential store. Do not add Android-specific
client allowlists, a second password or a separate sign-in switch.

- With no password, ignore credentials. Operations that would otherwise
  require authentication accept local clients and return `403` to others.
  Use the shared local network classification for both IP families,
  including IPv4-mapped addresses. A local client can set the first
  password through the API.
- With a password, require credentials for protected operations from
  every reachable client. Preserve the standard public endpoints,
  sign-in throttling, token scopes, expiry, revocation, playback URLs,
  host and origin checks, and `401`, `403` and `421` responses.
- Allow normal password changes and removal through the shared API.
  Changing a password requires the current password and an API token.
  Removal revokes tokens and restores the shared password-free rules.
  Neither action changes the LAN switch. Read committed authentication
  state on restart and keep the listener closed if it is unavailable.

### Local playback after credential changes

Both listeners must trigger the same Android grant revocation when a
credential change commits. A LAN request bypasses the private bridge,
and either caller can disconnect before receiving a reply. The Android
backend owns revocation at commit, independently of the request task
and the lifetime of either listener.

On password setup, change or removal, invalidate all pending and issued
Android media grants and cancel their open response bodies. On access
token revocation, invalidate grants and pending requests that depend on
that token and cancel their streams. Preserve unrelated valid grants.
Serialize grant publication and opening against these changes so a late
authorization result cannot restore access. Failed mutations leave
grants intact. These rules apply to Android's private grants only.
Keep ordinary API token and stream semantics unchanged.

### Local password recovery

The Android system credential or biometric prompt protects local
forgotten-password recovery. Never expose recovery to a network client
or require a device prompt for an ordinary API password operation.
Before local recovery removes the password, durably clear the foreground
and LAN preferences and stop HTTP sharing and DLNA. Require fresh
approval even after a crash. This is a local service Stop, separate
from ordinary API password removal.

### Network boundary

Before listening, constrain incoming connections to the approved network
interface and selected addresses. Binding a destination address alone
does not establish which interface received a packet. A connection
arriving through another interface must never complete a TCP handshake,
even before Android delivers a network change callback. Checking the
peer after `accept()` is too late.

Before release, demonstrate this isolation with ordinary app privileges
on supported devices for each enabled address family. Keep any unverified
binding closed, including IPv4 traffic on dual-stack sockets. If no safe
binding is available, report LAN access as unavailable and keep local
operation working. Never fall back to an unrestricted socket.

The shared server policy decides who may use the approved listener.
Do not impose an additional same-subnet or private-IPv4 client test on
the native API. DLNA retains its own private peer rules.
Use the actual connection peer, never a forwarded header, and do not
request router port forwarding.

On [Android 17 with target API 37 or later][lan], request
`ACCESS_LOCAL_NETWORK` during LAN setup, never for private use. Denial or
revocation leaves local controls usable. Follow ADR 23 for metered
consent, DNS, peer socket binding, incoming peer restrictions and upload
policy. Permission to serve the LAN does not authorize metered peer
traffic.

Tie each serving session to a backend generation, network handle,
interface, address, prefix and listener configuration. Recheck them
before publishing readiness. On loss, replacement, permission withdrawal
or a changed binding, fence work and close the old listener and accepted
connections, including keep-alive connections and streams. Clear its
advertised addresses. Revoke LAN approval on network loss or replacement,
a changed binding, LAN permission withdrawal or HTTP listener failure.
Invalidate pending binds and resumes for that approval immediately.
Monitor the replacement binding even while clearing the previous choice.
Restoring permission or recovering the same address cannot reopen access.
Require fresh local confirmation even within the same foreground session.

A temporary system block alone preserves approval. Suspend admission and
network work. Resume only if the original foreground session and approval
are still active and the network, binding and permissions still match.
Ignore delayed callbacks from a revoked approval even after a new one
has been granted. A DLNA discovery failure alone leaves the HTTP listener
and its approval intact.
Whenever serving ends, restore ADR 23's private transfer policy before
admitting more work. A saved LAN preference alone cannot authorize
ordinary library activity while hidden.

### Listener configuration and advertised addresses

Give each LAN listener generation its own immutable configuration for
the approved binding, port, additional allowed hosts and advertised HTTP
origins. Use that same configuration for host validation and
`GET /api/v1/system`. The private application's startup address and host
list cannot describe a replaceable LAN listener. Never change the private
listener's host policy or advertise loopback or unbound interfaces.

Validate edits with the shared host parser and built-in host rules before
applying them. Canceling or rejecting an edit during validation leaves
the current listener and its approval intact.

For a confirmed replacement, revoke the current approval, withdraw the
old addresses, stop admission and close old connections. Durably clear
the previous binding before attempting the new one, including for a
hosts-only edit. If the clear cannot be confirmed, keep serving disabled,
report the storage failure and require a successful reset before retrying.
Preserve the private backend, library and foreground preference.

Save a replacement binding only after it binds and passes revalidation.
Publish its configuration and readiness together after the save succeeds.
Reject stale callbacks. A failed bind or a
crash between clearing approval and committing its replacement leaves
LAN access off across restarts. Never restore the old port or host list
as a fallback. Require fresh local confirmation. This differs from a
temporary interruption of an already committed listener.

### HTTP contract

Compose the LAN router explicitly from shared handlers. Mount the
[native API](../../api/openapi.yaml) operations under `/api/v1`, including
`/api/v1/backup`, plus `/.well-known/api-catalog`, `/metrics`, `/livez`
and `/readyz`. Retain the API entry point, OpenAPI document, reference
and its script. Preserve the shared authentication, host checks, origin
rules and credential redaction. Review additions to the operation set
before exposing them on Android.

Use the shared `GET /api/v1/password` response for discovery. For a local
client without credentials it returns `404` when open and `401` when
protected. Preserve the same password and token routes on every platform.

Expose the [DLNA resources](../dlna.md#resources) on the LAN HTTP port
only while DLNA is active. Preserve SOAP, range and event methods,
including `SUBSCRIBE` and `UNSUBSCRIBE`. Keep `/dlna` off the private router.
Apply the [Android directory response limit](../dlna.md#actions) to both
Browse and Search. Sort and select files before rendering their metadata.
Reject oversized pages with a SOAP fault instead of dropping results.
Do not mount Stremio routes, Stremio CORS middleware, Android controls,
private media routes or diagnostic listeners. Return `404` for unmounted
paths in reserved namespaces with an allowed host, even with an API
token. API settings cannot enable excluded listeners.

Document Android's operation set, omissions, conflicts and addresses in
[OpenAPI](../../api/openapi.yaml) and keep examples,
generated clients and contract tests synchronized. Do not add public
commands to change the Android listener or restart the service.

### Bundled web interface

Serve the same production web client as the standalone server at `/`
on the approved LAN HTTP origin. The LAN switch controls both the web
interface and the API. Use one port and the same listener lifecycle,
including when the activity is hidden. DLNA remains optional. Keep the
local Android WebView on its private origin and bridge.

Package the matching `client/dist` build in the APK. Reuse the shared
web asset handler and serve only the public client files. Keep the
Rust backend's embedded client feature enabled for Android.
Ensure the LAN router can read the packaged assets on the device without
a development server, a build directory or an Internet connection.
Fail release packaging if the web bundle is missing. Keep native shell
initialization, bridge secrets and private application files out of
HTTP responses.

- Allow the HTML shell and its static assets to load before sign-in,
  subject to the shared host checks. Fetch library data through the
  same-origin API under the usual password and token rules. Never embed
  library data or a native session in the shell. Use the shared web
  content security policy, MIME types, ETags and cache lifetimes.
- Support direct navigation and refresh on client pages. Apply the
  standalone server's `index.html` fallback only to eligible `GET` and
  `HEAD` page requests. Preserve missing asset errors and reserve the
  API, catalog, probes, metrics, DLNA, Stremio and diagnostic paths.
  Also reserve `/android-media` and `/android-transfers`, including their
  subpaths. Never replace a protocol response or error with HTML.
- Use ordinary browser sign-in, uploads, library management, playback,
  profiles, progress and shared settings, including DLNA. Browser
  playback follows the web client's codec and security requirements.
  A browser on Android has the same privileges as any other browser.
  It receives no native grants, player handoff, foreground controls,
  network approval, device recovery or document picker bridge.
- Identify the Android server in the packaged client's public build
  configuration. Use that configuration for server features even when
  the browser has no native bridge. Omit Stremio from settings and
  treat direct navigation to `/settings/stremio` as an unavailable page.
  Neither path may launch setup, create a playback token or generate a
  manifest link. Keep Stremio available on servers that support it,
  including when visited from an Android browser.
- Offer the standard Backup page, including direct navigation. Download
  to the browser's device and select a restore ZIP there. Warn that the
  archive contains private data. Before uploading, confirm replacement
  of the server's library, profiles and settings, possible removal of
  disk data and interruption of playback. Explain that the ZIP contains
  no downloaded media and Android disables DLNA on restore.

#### Browser playback across a restore

Use [ADR 21 checkpoints](0021-playback-checkpoints.md) for automatic
file progress saves in the web client served by Android. Before playback,
read `getFileProgressSnapshot` for the selected profile and file, even
when progress is empty. Bind the player to that snapshot's revision.
Serialize periodic, completion and final saves, including page-exit
requests, through `setFileProgress`. Advance only from a confirmed
checkpoint's revision and viewed flag. Retry an uncertain save with the
same checkpoint ID, revision and sample. Never fall back to an
unconditional write if a preceding save is outstanding at page exit.
Final delivery remains best effort when the browser closes.

Restore invalidates earlier revisions even if the restored IDs and
positions match. On `409 stale-progress-save`, retire that writer and
discard its queued samples. Require a fresh playback session and snapshot
before saving again. Never apply an old sample to a new revision. Follow
ADR 21 for temporary registration conflicts and ambiguous failures.
Ordinary third-party API writes retain their existing semantics.

### Remote backup and restore

Use the shared [backup and restore contract](../lifecycle.md#backup-and-restore)
and ZIP format. Require `links.backup` in the API entry point.
Serve `GET`, `HEAD` and `PUT` on `/api/v1/backup` under the same access
rules as desktop and standalone servers. With a password, require an
API token. Without a password, allow local clients and reject others.
Check authorization before staging an upload or generating an archive.
Neither a playback nor a metrics token grants archive access.

Remote transfers use the already running LAN session, including while
hidden. They require no prompt, picker or bridge on the Android server.
This amends [ADR 23](0023-android-background-engine.md#other-interruptions-and-recovery)
for LAN requests only. The foreground restriction and activity-bound
cancellation still apply to [local picker transfers](0020-android-delivery.md#manual-backup-and-restore).
An archive request cannot promote the service or extend its timeout.

- Share Android's archive admission, storage and memory budgets across
  both listeners. Enforce ADR 20's export checks and restore limits on
  the server, including for uploads of unknown length. Bound concurrent
  staging and waits. Stream with backpressure and clean up temporary
  files on every outcome. Keep archive responses out of caches and logs.
  Export a consistent snapshot without stopping playback. `HEAD` must
  not generate a ZIP.
- Both listeners use the [shared backup limits](0020-android-delivery.md)
  for export, upload, offline inspection and replacement. Rust selects
  the tier once from service memory and data storage and rechecks memory
  before inspection. Only picker exports project a subsequent restore
  with a saved ZIP on the Android volume. LAN downloads store their
  destination copy on the client. Android returns the selected ZIP ceiling in
  `TorrPlay-Backup-Limit-Bytes` on a 413 response, including when the
  current library also exceeds its limit. With no eligible tier, return
  the resource refusal up to the absolute 96 MiB ceiling and 413 above
  it. Apply the same precedence for known and unknown upload lengths.
  Discard any `X-TorrPlay-Inspection-MiB` headers at LAN ingress. Keep
  private bridge headers out of public responses and document capacity
  failures in OpenAPI.
- Validate the complete upload before replacing records. Serialize the
  commit with conflicting mutations and Stop. Recheck current usage
  before deleting records and replacement usage before committing in the
  same transaction, using the original limits. Preserve credentials,
  the DLNA UUID, Android preferences and the approved listener binding.
  Apply the DLNA reset in the restore transaction. A validation failure
  leaves the library, settings and active sessions unchanged.
- At commit, close access to the old library from both listeners. Revoke
  private media grants, stop DLNA and retire old streams, readers,
  preloads and viewings. Invalidate native progress writers, journal
  entries and all earlier checkpoint revisions and receipts, including
  those held by browsers. Refresh local profiles, artwork, settings and
  library state before resuming use. Run this cleanup independently of
  the HTTP response and activity lifetime. Track remote replacements
  across service recreation. A surviving WebView must refresh on reattach
  even if an unsaved draft would normally prevent a reload.
- Return `204` after commit and settings publication. Keep the approved
  HTTP listener available for readiness checks during engine recovery.
  Honor the shared `503` and restart-required responses. Recheck network
  approval, metered consent and current transfer policy before admitting
  restored work. Never reopen a listener that the owner stopped.
- On Stop, network loss or timeout, close admission and cancel unfinished
  transfers. Track any restore that can still commit through completion
  before reusing the store. A lost response leaves the caller uncertain.
  The browser also treats unrecognized errors from a proxy as uncertain,
  including 4xx replies. Only a documented TorrPlay problem with matching
  status and type confirms refusal.
  Never retry a restore automatically or treat an early `/readyz` success
  as proof of its outcome.

### Optional DLNA media server

Reuse the [Rust DLNA adapter](../dlna.md), its device UUID, content tree,
streaming path and subscription limits. The active LAN listener owns
discovery and event delivery for its generation. Use the existing HTTP
port, engine, cache and foreground service. DLNA cannot start the service,
approve a network or keep the engine running after LAN access ends.

#### Settings and access

Use the existing `dlna_enabled` and `dlna_name` library settings through
`GET` and `PATCH /api/v1/settings` on both HTTP listeners. Apply normal
settings authorization, validation and ETag preconditions. An authorized
remote client may enable, disable or rename the server without another
device prompt. A playback token alone grants no settings access.

- Enable only while the foreground session is serving on its approved
  Wi-Fi or Ethernet interface with an RFC 1918 IPv4 address. An IPv6
  or public IPv4 binding can still serve the API. Never select a second
  address for discovery. A request to turn DLNA on without an eligible
  listener returns `409 Conflict` with a Problem Details explanation.
  Replace the blanket Android `422` rejection. Keep `422` for invalid
  settings. Accept disable, reset and name edits while inactive.
- Before committing an enable, prepare the discovery socket, multicast
  membership and any required Wi-Fi lock. If preparation fails, return
  `503`, release acquired resources and reject the entire patch. Keep
  the previous settings and ETag. Recheck listener ownership at commit
  so a concurrent Stop wins. Publish no routes or announcements before
  commit.
- A committed patch returns `200` with the committed settings and ETag.
  Start announcements after commit. A TV can request the device or service
  description as soon as it hears the first announcement. Hold those
  requests until the bounded initial sends finish and publish routes
  only on success. If even the first SSDP send fails
  while still eligible, report `failed` through `/api/v1/system`, close
  DLNA routes and release discovery resources. Keep all committed values,
  including unrelated changes in the patch. This applies even if the
  failure precedes delivery of the HTTP response. An active server
  announces a committed rename under the same UUID.
- Interpret an explicit `dlna_enabled: true` as an enable request when
  off and a retry when saved as true but inactive. Apply the same
  eligibility, authorization, precondition and setup checks to both.
  While `starting` or `running`, repeated enable requests reuse the
  current attempt or worker. A retry alone changes no stored value and
  keeps the settings ETag. For such a retry, accepting the prepared
  attempt is the commit point. The same `503` before acceptance and
  `200` after acceptance apply. A failed retry leaves sharing enabled.
- A patch that omits `dlna_enabled` never starts discovery or requires
  an eligible binding. Allow a rename or unrelated edit even when the
  saved value is true and the listener is IPv6-only. Use the latest
  name on the next start. Explicit `false` or `null` cancels pending
  activation and prevents automatic resumption.
- Check the allowed host and apply the [DLNA private peer check](../dlna.md#access)
  to the actual connection. Nonprivate peers receive `403` on active
  routes even with a valid API token. Ordinary API password changes do
  not switch DLNA on or off.
- Expose playable files, posters and media metadata without credentials.
  Apply the catalog's playable-file rule to direct `GET` and `HEAD`
  requests under `/dlna/media` as well. Only persisted torrents' audio,
  video and image files qualify, using the native response media type.
  Return `404` for other files even when the ID and filename match.
  Reject them before opening a reader or recording progress.
- Preserve the shared adapter's [device progress behavior](../dlna.md#progress).
  Browsing exposes the device profile's `recently-viewed` list and resume
  positions. TorrPlay infers progress from streamed DLNA media ranges
  and saves it to that profile. Browsing and `HEAD` never update progress.
  Keep other profiles' history private. DLNA provides no profile management,
  explicit progress writes, library edits, settings or tokens.
- Report the saved preference separately from availability in the app.
  Stopping LAN access leaves the library preference dormant. Show it
  during the next local LAN confirmation and allow it to be cleared
  before serving. Never infer approval from a stored setting. Preserve
  the Android restore safeguard. Explain that restore resets an imported
  `dlna_enabled: true` to `false` in the restore transaction. Preserve
  the name and unrelated settings. Do not reset a locally saved choice
  on ordinary startup or change the backup format.

#### Cross-platform DLNA status

Add a required, read-only `dlna` object to `GET /api/v1/system` on
Android, desktop, standalone and Docker installations. Both Android
listeners report the same service state. Keep the existing access rules
for this resource, including metrics-token reads, and its cache policy.
Keep `dlna_enabled` and `dlna_name` in `/api/v1/settings`. Discovery
state changes alone never change the settings ETag or enter a backup.

For example, after discovery fails with sharing still enabled, the
system response includes this member.

```json
{
  "dlna": {
    "status": "failed",
    "reason": "multicast_unavailable"
  }
}
```

Always return both fields. Use the following meanings for `status` and
the corresponding stable `reason` codes.

| Status | Meaning | Reason |
| --- | --- | --- |
| `disabled` | The saved preference is off. | `null` |
| `unavailable` | Sharing is enabled, no announcer is running and a prerequisite is missing. | `lan_inactive`, `permission_required` or `no_eligible_ipv4` |
| `starting` | An eligible, enabled server is starting or restarting discovery. | `null` |
| `running` | The current discovery worker is active and has sent its initial announcements. | `null` |
| `failed` | Discovery could not start or its worker exited unexpectedly while eligible. | `multicast_unavailable` or `discovery_failed` |

Derive the snapshot from the committed preference, current binding and
discovery supervisor. Ignore events from retired workers. A failed first
enable that rolls back to off leaves status `disabled`. Report that
failure through the settings response. Never report `running` solely
because the switch is on. Exclude credentials, network identifiers and
raw platform errors from the status object.

Status describes discovery. It cannot confirm that a particular TV
received an announcement. Apply each platform's existing address rules.
On desktop and standalone servers, including Docker deployments, a
temporary address lookup failure leaves an active announcer in place.
While enabled, report `running` for that worker even if the latest lookup
failed. With no active announcer and no eligible address, report
`unavailable` with `no_eligible_ipv4`. A successful lookup of the same
address leaves the worker intact. A different eligible address starts
replacement discovery. Preserve automatic retries and direct DLNA URL
access outside Android. Android closes inactive DLNA routes and never
retains an announcer after losing its approved binding.

Native and browser clients read system status when opening Network and
DLNA, after a settings change or retry, and periodically while the page
is visible. Discard stale responses. Show an unknown state when the
read fails. Keep the toggle bound to the saved setting. Explain missing
prerequisites using localized reason text. On an Android server, offer
**Retry** to settings writers only for `failed`. Send an explicit
`dlna_enabled: true` patch with the current settings ETag. Refresh both
resources on a precondition failure without overwriting a newer choice.
On servers with automatic retries, explain that discovery will retry.

Define the object, enums, nullability and examples in OpenAPI before
implementation. Update generated types, API clients, demo fixtures and
contract tests together. No new endpoint or writable status is needed.

#### Discovery, event delivery and shutdown

Use [SSDP](../dlna.md#discovery) on UDP `239.255.255.250:1900`. Constrain
multicast membership, ingress, announcements, search replies and outbound
[GENA notifications](../dlna.md#eventing) to the approved interface.
Use the active listener's bound HTTP origin for `LOCATION`, descriptions,
media resources and poster URLs (`upnp:albumArtURI`). On Android, an
allowed `Host` alias passes validation without replacing that origin.
Never fall back to the default route or another interface. Accept callback
URLs only on the subscriber's own address. Reject work from retired
generations, including delayed search replies and subscription renewals.

Declare [`CHANGE_WIFI_MULTICAST_STATE`][multicast-permission]. On Wi-Fi
hold a [`WifiManager.MulticastLock`][multicast-lock] while preparing and
running discovery. Release it on every failure and stop path. Ethernet requires
no Wi-Fi lock. Measure the extra battery use on phones.

Start announcements only after the listener and engine are ready.
On Android, close DLNA admission immediately on disable, Stop, listener
replacement, timeout, network loss, temporary block, permission withdrawal
or discovery failure, including an unexpected worker exit. Cancel DLNA
streams, subscriptions, callbacks and pending replies. Release active
and idle DLNA readers and their cache pins and piece priorities. Send
`ssdp:byebye` on orderly shutdown only while the original network is
still authorized. Close discovery sockets, join workers and finish
cleanup before starting another attempt, even on the same HTTP listener.
Ignore late completions from retired attempts so they cannot restore
readers or subscriptions. Inactive DLNA routes return `404` on the
running API listener. DLNA disable or failure alone leaves API clients,
their preloads and private playback undisturbed.

When an eligible Android LAN listener starts or resumes, recheck the
saved preference and all LAN prerequisites. If enabled, attempt discovery
once for that activation. Never revive old subscriptions. If isolation,
multicast reception or discovery fails, keep DLNA closed, preserve the
saved preference and keep the API usable. Report the outcome through
[DLNA status](#cross-platform-dlna-status). Do not loop on failure.
Do not start an additional foreground service or extend ADR 23's limits.

Document these settings outcomes, including the Android conflict and
restore behavior, in OpenAPI. Keep the [DLNA contract](../dlna.md)
synchronized with Android binding rules, device profile progress,
direct media checks and Android URL behavior.

### Engine behavior while serving

While serving, keep the ordinary library policy active. When the activity
detaches, release UI resources and revoke built-in playback grants.
Keep LAN clients, remote backup and restore requests and valid external
player grants active. Local picker transfers require foreground mode to
be off and are canceled on detachment.

Allow remote requests outside ADR 23's hidden transfer set without
requiring an external player grant. The first
remote request must be able to resolve metadata, open an idle memory
torrent or start a preload. Use the same admission rules whether the
screen shows TorrPlay, another app or the launcher.

Preserve manual pauses, temporary expiry, [idle unloading](0022-idle-persisted-torrents.md),
global cache bounds, disk settings and the pause on background downloads
while active or idle readers exist. An idle server keeps its listener
available without pinning the library in memory. A title listing or
content HEAD must not start a reader. Multiple remote readers share the
same scheduler and cache. Activity visibility and ordinary API traffic
do not establish playback. Honor explicit API viewings and progress
writes. Apply device progress inference to DLNA media streams as above.

### Releasing remote readers and preloads

Track the listener generation that owns each remote reader and API
preload. Distinguish native API, DLNA and private playback even when
they use the same torrent, file and byte range. Reuse idle readers only
within the same owner and generation. An ordinary client disconnect
keeps the usual idle timeout and preload lifetime while serving.

When a LAN listener closes, including during replacement or a temporary
system block, stop admitting work for that generation. Before resuming
private transfers or admitting a replacement listener, do the following.

- Cancel its streams and release its active and idle readers immediately.
  A late stream completion cannot return a retired reader to the idle
  pool. Apply the same rule to DLNA readers when discovery fails or
  DLNA is disabled while the listener stays open.
- Cancel its queued, downloading and ready preloads using the existing
  preload deletion semantics. Remove them from listings and return
  `404` for their IDs on subsequent authorized reads. Leave already
  expired or failed records subject to normal retention. Serialize
  creation and queued activation with shutdown so a late completion
  cannot recreate demand. Reopening LAN access never replays a preload.
- Release the retired work's cache pins, reservations and piece priorities.
  Recompute overlapping demand from surviving owners. Keep verified
  data under normal eviction rules. A valid local stream or eligible disk
  download on the same torrent cannot authorize extra remote ranges.
  Preserve local reads allowed by ADR 23 and reevaluate the global
  background download pause after reader release.

Document Android's cancellation and readback rules in the preload
operations in OpenAPI.

### Startup, interruption and Stop

Start every new foreground session with LAN access off, even within the
same service process. An explicit LAN setup that also promotes the
service may grant approval to the resulting session in one confirmation.
Expire approval as soon as that session ends, including on timeout,
demotion, Stop or service destruction. Never transfer approval to a
replacement session. Turning off LAN access also revokes approval
immediately, even if the foreground session continues.

If a write and its cleanup both fail, an obsolete binding on disk can
look identical to a valid one. Treat saved values only as a draft for
local review, even on the same network. Show the address, port and full
allowed host list in Network and DLNA. Before binding a new session,
require fresh confirmation from a visible, authorized activity and a
successful durable reset of any previous LAN binding. Preserve the
separate foreground preference.
If storage remains unavailable, keep the listener closed. Never prompt
automatically on launch.

Apply this rule after process death, reboot or an unsuccessful Stop.
Restoring the private foreground preference cannot grant LAN access.
Recreating the activity within the same live session needs no new prompt.
A temporary network block may resume the same approved session only
after the checks in [Network boundary](#network-boundary). Admit the
prepared library revision before accepting requests or starting discovery
on a resumed hidden listener.

Keep saved preferences distinct from current availability. Reuse ADR 23's
single notification and native **Turn off foreground mode** action. Keep
this action available before sign-in and when notification permission
is denied. Show active HTTP addresses in local settings only while serving.
Explain interruptions and how to retry. Never display credentials in the
notification.

| Event | Required behavior |
| --- | --- |
| Enable LAN access | Check consent, permissions and authorization. Reuse or promote the service, prepare the engine and bind. Save the new preferences only after success. On failure undo only changes made for this start. |
| Home, Back, activity recreation or last client disconnect | Keep serving under the same session while Android permits it. |
| Turn off LAN access | Clear the LAN preference, close admission and connections, and cancel remote streams. Keep the foreground preference and valid local grants. Reapply ADR 23's private transfer policy. |
| Turn off the foreground service in Settings or select **Turn off foreground mode** | Clear the foreground and LAN preferences, stop HTTP sharing and DLNA, and revoke local external player grants. Preserve library data and normal API credentials. |
| Confirmed listener replacement fails | Leave LAN access off with no fallback to the previous approval. Keep the foreground session and require fresh local confirmation. |
| Running HTTP listener fails or LAN permission is lost | Revoke LAN approval, close access and restore the private policy. Report the interruption. Keep the binding only as a draft and require fresh local confirmation. Preserve the foreground session if otherwise valid. |
| Timeout or system stop | End the session and revoke LAN approval. Retain saved preferences for review. Require fresh local approval before serving again, even in the same process. Report the interruption on return. |
| Reboot or process death | Keep LAN access off until the owner confirms the binding again. Recheck permissions, authorization and network identity. Never replay a client request. |

Serialize transitions. Ignore callbacks and requests to turn off foreground
mode from previous sessions. Close admission synchronously before
asynchronous cleanup. Bound connections, queued requests, stalled readers
and shutdown. Do not impose a whole-request timeout on healthy streams.
Finish or recover admitted mutations under the existing lifecycle rules.
Keep local setup available after a listener failure. Stop the engine
only when neither the activity nor the foreground session needs it.

### Android availability limits

Use ADR 23's [dataSync foreground service][types] for actual transfers.
On Android 15 and later for apps targeting API 35 or later, the
[background allowance][timeouts] is six hours per 24 hours across the
app's dataSync services. Bringing the app to the foreground resets the
timer. An incoming API request does not bring the activity forward.
Budget for idle time while the service remains active. On timeout,
immediately close admission and call `stopSelf()` within the platform
deadline. Do not wait for a stream or store drain before stopping.
Use `START_NOT_STICKY` and no boot receiver, watchdog or scheduled restart.

Treat the service type for an idle listener as a feasibility question.
Prove that the intended workload qualifies for the chosen type and
measure availability during standby on real TV devices before release.
Do not declare media playback merely because another device is playing
a stream. If clients require continuous availability through sleep,
reboot or background timeouts, Android cannot guarantee it.
A standalone server remains the supported choice for that requirement.

## Alternatives and consequences

- Opening the existing private listener would expose local administration
  and mix two authorization boundaries.
- Starting one engine for each listener would split the cache and
  contend for the store lock.
- Reusing the private hidden transfer policy would leave a reachable
  server unable to satisfy a new magnet or stream request.
- A separate TV package would duplicate release and upgrade work and
  prevent owners from using the same installation in either role.
  With one APK, the manifest includes LAN permission where required,
  but private use never prompts for it.
- HTTP keeps existing household clients usable. Require an informed
  choice of trusted network. Use TLS termination where transport
  protection is needed.

## Validation before release

- Install the same signed ARM64 APK on a phone, tablet and TV. Verify
  fresh and upgraded private installations stay private, including with
  a saved foreground preference. Test all switch combinations, canceled
  promotion, failed binding and a LAN-only stop during local playback.
- On physical TV hardware, navigate from External access through DLNA
  to Peers with a remote. Start with the foreground service off and
  complete LAN setup from Network and DLNA. Verify that Playback and
  cache reflects the new foreground preference and that the browser
  offers shared DLNA settings without the External access group. Test a
  device without a secure screen lock, missing document provider,
  port conflicts, denied permissions and interrupted setup. Verify that
  no partial listener remains.
- Start with no password and an empty library on a TV without a screen
  lock. Press Home before any client connects. After a long idle period
  without health polling, connect over HTTP, add a magnet without a
  token and seek from a second client. Use a controlled seeder. Verify
  reader cleanup, disk download pause and resume, and unchanged progress.
- Run the same access tests against Android, desktop and standalone
  listeners. Cover local and nonlocal peers, IPv4 and IPv6, allowed hosts,
  password discovery, setting the first password, HTTP sign-in, scopes,
  token revocation and password removal. Verify identical responses.
  Check that API password changes leave the LAN switch unchanged in
  both positions during a live session. After a process restart, verify
  the new credentials persist and LAN access starts off.
  Test recovery separately on devices with and without a screen lock.
- Put distinct synthetic passkeys in an uploaded torrent's tracker URL
  and a saved additional tracker URL. Verify the setup warning. Without
  a password, a local client can read both through
  `GET /api/v1/torrents/{torrent_id}/metainfo` and `GET /api/v1/settings`
  respectively, and both appear in the backup. With a password, verify
  an API token can read all three resources and a playback token cannot.
  Check that DLNA responses and logs disclose neither passkey in either mode.
- On an isolated test network, route a nonlocal client to the approved
  interface, including a global IPv6 destination without port forwarding.
  Verify the setup warning. Without a password, expect `403` for a
  protected operation. Set a password locally, then verify that the
  same client can attempt sign-in, receives `401` without credentials
  on that operation and succeeds with a valid API token. Check that
  upstream filtering can block the connection independently of TorrPlay.
- Through each listener, set, change and remove a password and revoke
  a token during built-in and external playback. Disconnect the caller
  after admission, race grant issuance and verify committed changes
  cancel affected streams and prevent subsequent seeks. Check failed
  mutations, unrelated grants and ordinary API tokens separately.
- Follow ADR 23's reachability controls. On physical devices, address
  the approved endpoint through a second interface before callbacks
  arrive. Include overlapping subnets, identical addresses, IPv4, IPv6
  and dual-stack sockets. Capture both networks. Require a successful
  handshake on the approved path while serving and none on the other.
  During network replacement, blocking and permission withdrawal,
  verify that no new work is admitted until authorization is restored.
- Change an additional allowed hostname, port and address without
  restarting the private backend. Verify a removed custom hostname
  returns `421`, the new one works, old connections close and
  `/api/v1/system` lists only current origins. Check failed replacement,
  stale DNS and late callbacks. Verify the private listener is unchanged.
- Remove an allowed hostname and switch to an occupied port. After the
  bind fails, kill the process, free the port and relaunch on the same
  network. Verify neither port opens before fresh approval. Repeat with
  process death after the durable clear and before the new save. Check
  that a failed clear prevents binding and reports the storage error.
  Cancel an edit before confirmation and verify the old listener stays up.
- Force both the clear and cleanup to fail so the old binding remains
  readable. Kill the process and reopen on the same network with the
  foreground preference enabled. Verify no bind, DLNA announcement or
  automatic prompt. Confirm that another failed reset prevents serving.
  Restore storage, remove the old hostname and confirm locally. Verify
  the new binding works and the removed hostname gets `421`. Repeat
  after a failed Stop. Separately verify that activity recreation and
  a temporary block retain a live session's approval.
- Force a foreground timeout while keeping the process and network alive.
  Start a new foreground session and deliver the previous session's
  delayed unblock and bind callbacks. Verify no external listener,
  discovery or hidden library admission until fresh local confirmation.
  Repeat with service destruction and recreation in the same process.
- Temporarily block a live session, revoke and restore LAN permission,
  then deliver the delayed unblock and bind callbacks. Repeat with HTTP
  listener failure. Verify the same foreground session stays private
  until fresh confirmation. Deliver stale callbacks again after approval
  and verify they cannot replace the new listener. Check that a temporary
  block alone still permits automatic resumption.
- From a second device on an isolated LAN, open the packaged web
  interface with the Android activity hidden and DLNA off. Test with
  and without a password. When protected, verify the sign-in page loads
  and library data stays inaccessible until sign-in. In both modes, add
  a torrent, reload a title link, play, seek and save progress. Verify
  the native app sees the same library. Repeat with DLNA on. Check
  that Stop disconnects the browser stream and blocks new requests.
- Verify asset MIME types, content security policy, conditional requests,
  hashed asset caching, `HEAD` and missing files. Test an allowed alias
  and a rejected host. Check that the browser offers no Android service
  controls. Open the Backup page directly and through settings.
- In a LAN browser without the bridge, verify Stremio is absent from
  settings and a direct visit or refresh at `/settings/stremio` cannot
  create a token or link. Verify the same browser can still configure
  Stremio on a standalone server.
- Start playback in one browser and restore from another. Keep the same
  profile, torrent and file IDs. In separate runs, delay a periodic save
  or final keepalive until recovery. Verify stale checkpoints are rejected,
  no unconditional retry occurs and restored progress remains intact.
  Repeat with empty progress and a lost save acknowledgment. Confirm
  a new playback session can save from a fresh snapshot.
- With and without an API token, probe private routes, unknown API paths,
  disabled adapters and Stremio preflights.
  Verify no HTML fallback on reserved paths, Stremio CORS headers,
  or credential logging. Check that backup, web content
  and adapters still work on their existing non-Android targets.
- Test archive GET, HEAD and PUT from local and nonlocal peers, with
  authentication off and with missing, invalid, playback, metrics and
  API credentials when protected. Verify denied requests do no archive
  work, HEAD generates no ZIP and the entry point includes the link.
- Under controlled memory conditions, compare local and remote export
  and restore at each inspection tier. Send missing, forged, mixed-case
  and duplicate inspection headers. Verify the server's choice and
  capacity result remain unchanged. Test low memory after queueing,
  unavailable memory information and simultaneous playback. Confirm
  refusal sends no ZIP bytes and leaves stored records intact.
- From a second device, export during playback and restore through the
  browser while the Android activity is hidden. Repeat through the API.
  Verify no Android prompt, preserved credentials and binding, stopped
  DLNA, invalidated playback grants and rejection of stale checkpoints.
  Check readiness, restored records and restart-required recovery.
  Test malformed, oversized and stalled uploads, exhausted storage,
  concurrent requests and disconnects before and after commit. Verify
  atomicity, bounded cleanup and no automatic resubmission.
- Exercise settings on both listeners, with and without a password.
  Test local and remote enable, rename, disable, reset, stale ETags,
  playback tokens, ineligible bindings and a failed multicast setup in
  a mixed patch. Verify atomicity, readback, unchanged API availability,
  dormant preferences after Stop and explicit LAN confirmation on reuse.
  Restore an enabled backup, restart and re-export. Confirm DLNA stays
  off and the name survives. Check non-Android restore behavior is unchanged.
- Enable DLNA and change another setting in one patch. Fail multicast
  preparation and verify `503`, unchanged values and ETag, and no
  announcements. Then fail the first SSDP send after commit. Verify
  `200`, both new values, the new ETag, `failed` discovery and closed
  Android DLNA routes while the API remains usable. Repeat the send
  failure on a retry with an unchanged ETag. Send another enable while
  `starting` and verify only one discovery worker starts.
- Verify the `/api/v1/system` DLNA object on Android through both
  listeners, desktop, standalone and Docker. Exercise all reachable
  states, initial announcement, worker failure, stale worker events,
  address loss and recovery. Check reason codes, nulls, metrics-token
  access and unchanged settings ETags across runtime-only changes.
  Verify automatic retries and direct URL behavior outside Android.
- Outside Android, fail address lookup before startup and expect
  `unavailable` with `no_eligible_ipv4`. Recover, announce successfully
  and fail lookup again. Expect `running` with a null reason while the
  original announcer stays active. Recover first with the same address,
  then a different one. Verify only the latter replaces the worker.
- Compare Network and DLNA in the native app and a browser without the
  bridge. With the same saved preference, verify starting, running,
  unavailable and failed displays. Check failed status reads, Retry
  visibility, stale ETags and a concurrent disable from another client.
  Verify recovery updates both views without toggling the preference.
- Move an enabled server to IPv6. Verify a rename and an unrelated
  patch succeed without discovery and explicit retry returns `409`.
  Return to private IPv4 and force multicast preparation to fail. Check
  that the API stays available, the saved value remains true and no
  retry loop starts. Expect `503` on retry while the failure persists.
  Remove the fault and retry with the current ETag. Verify one active
  server with the new name, an unchanged ETag and no duplicate discovery
  worker on repeated enable. Race retry with disable and Stop.
- On a real Wi-Fi phone and Ethernet TV, use a second DLNA player to
  discover, browse, subscribe, seek and play after Home. Check the
  advertised origin, UUID, rename, range responses and background
  download pause. With an API password set, verify token-free private
  playback, rejection of nonprivate peers and no private bridge routes.
- Request `/dlna/description.xml` with an allowed host. On loopback,
  expect `403` without the bridge secret and `404` with it, even while
  LAN DLNA is active. On the LAN listener expect `404` with DLNA off
  and `200` for a private peer with DLNA on.
- With an API password set, put a reverse proxy on a private address.
  Enable DLNA remotely after proxy setup. Verify an outside client cannot
  reach descriptions, control, events or media through the proxy.
- Browse using a custom allowed `Host`. Verify SSDP `LOCATION`, media
  and album art URLs use the approved address and port. Check again
  after replacing the binding.
- Use a persisted torrent with a video and a text sidecar. Confirm only
  the video appears in the catalog. Direct `GET` and `HEAD` for the
  sidecar with its correct ID and name must return `404` without a reader
  or progress change. Verify playable video range requests still work.
- Stream enough video ranges to save device progress. Browse from a
  second player without credentials and verify the recently viewed entry
  and resume position. Check that browsing and `HEAD` leave progress
  unchanged and that another profile's history stays private.
- Capture both interfaces during discovery, callback delivery, network
  replacement and permission loss. Test a forged callback address,
  delayed searches, occupied UDP port, loss of multicast, repeated
  enable/disable, standby, timeout and Stop during a stream. Verify no
  traffic escapes the approved interface, no stale subscriptions or
  workers survive, and the Wi-Fi lock is released. Measure battery use
  with discovery on and off. Verify API-only operation on IPv6.
- Fail the Android discovery worker with an active DLNA stream, an idle
  reader and a GENA callback in flight. Race Retry with cleanup. Verify
  the new attempt waits for teardown, no old subscription or reader
  returns, and an API stream on the same torrent continues uninterrupted.
- With foreground mode off and playback stopped, detach the activity
  during a local picker transfer. Verify cancellation.
- With LAN serving active, verify the picker is unavailable. Detach the
  activity during built-in playback and verify its grant is revoked.
  Check that LAN clients, remote archive transfers and playback through
  a valid external player grant continue across detachment.
- While hidden, keep an external player streaming through a valid local
  grant. On the same memory torrent, create remote idle readers and
  queued, downloading and ready preloads with overlapping and disjoint
  ranges. Race LAN disable with preload creation, queue activation and
  stream completion. Verify local playback and seeking continue, remote
  pins and priorities disappear and no new remote-only pieces are
  requested. Check reader counts and background download resumption
  after the last local reader expires. Reopen LAN access and verify
  canceled IDs are absent from listings and return `404`. Repeat with
  listener replacement and a temporary block. During the block verify
  all transfers stop until the network is approved again.
- Race Stop, password removal, restore, network changes and restart with
  in-flight writes and streams. Verify one store owner, bounded shutdown
  and rejection of stale callbacks. Verify Stop survives restart.
- Measure actual reachability during Home, standby, wake, process death,
  reboot and a shortened foreground timeout. Record device, OS, target
  SDK, service type and observed outage. Confirm the expected availability
  with the intended API clients before release.

[multicast-permission]: https://developer.android.com/reference/android/Manifest.permission#CHANGE_WIFI_MULTICAST_STATE
[multicast-lock]: https://developer.android.com/reference/android/net/wifi/WifiManager.MulticastLock
[tv]: https://developer.android.com/training/tv/get-started/create
[filtering]: https://www.rfc-editor.org/rfc/rfc6092.html
[lan]: https://developer.android.com/privacy-and-security/local-network-permission
[types]: https://developer.android.com/develop/background-work/services/fgs/service-types
[timeouts]: https://developer.android.com/develop/background-work/services/fgs/timeout
