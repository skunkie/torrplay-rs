<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

# API conventions

These conventions govern the native REST API described by
`api/openapi.yaml`. Domain terms follow the [glossary](glossary.md). HTTP
semantics follow [RFC 9110](https://www.rfc-editor.org/rfc/rfc9110.html);
patches follow [RFC 7396](https://www.rfc-editor.org/rfc/rfc7396.html);
errors follow [RFC 9457](https://www.rfc-editor.org/rfc/rfc9457.html).
Naming choices below are project conventions; protocol semantics follow the
cited standards. Compatibility adapters such as Stremio, DLNA/UPnP, and MCP
follow their own specifications instead.

`.vacuum.yml` enforces the rules marked *(linted)*.

## Versioning and evolution

- The API is served under `/api/v1`. The version changes only for an
  incompatible change.
- Within a version, changes are additive: new resources, operations, optional
  request members, response members, query parameters, enum values, problem
  types, and link names.
- Clients must ignore unknown response members and link names, and must
  handle unknown enum values without failing, for example by treating an
  unknown observed state as unavailable.
- An incompatible change requires a new version. A deprecated operation or
  member stays in the contract, marked `deprecated: true`, until the version
  that removes it. Deprecated operations send a `Deprecation` header
  ([RFC 9745](https://www.rfc-editor.org/rfc/rfc9745.html)) and, once a
  removal date is set, a `Sunset` header
  ([RFC 8594](https://www.rfc-editor.org/rfc/rfc8594.html)).

## Naming

| Element | Convention | Example |
|---|---|---|
| Path segment | lowercase with hyphens between words *(linted)*; plural nouns for collections, singular nouns for single resources | `/torrents/{torrent_id}/files`, `/cache/statistics` |
| Path and query parameter | `snake_case` *(linted)* | `torrent_id`, `page_size` |
| JSON member | `snake_case` *(linted)*, except link names | `size_bytes` |
| Enum value | lowercase `snake_case` | `retrieving_metadata` |
| Operation ID | lowerCamelCase verb and resource, unique *(linted)* | `listTorrentFiles` |
| Schema name | PascalCase noun | `Torrent`, `TorrentConfiguration` |
| Tag | title-case noun *(linted)* | `Torrents` |

- Operation IDs start with `list`, `get`, `create`, `update`, or `delete`
  for the standard methods on a resource, with `set` for a `PUT` that
  creates or replaces it, and with `head` for an explicit HEAD operation.
  Every GET also answers HEAD; the contract declares HEAD explicitly only
  where clients use it to learn a download's size or validator first:
  file content, posters, avatars, and metainfo.
- A request body that differs from the resource's representation is named
  after the resource with a purpose suffix: `TorrentCreation` for creation
  input, `TorrentConfigurationPatch` for a merge patch.
- Members carry their unit in the name when the value has one, and integers
  use the `int64` format:

  | Quantity | Suffix | Type | Example |
  |---|---|---|---|
  | Size | `_bytes` | integer | `size_bytes` |
  | Rate | `_bytes_per_second` | integer | `download_rate_bytes_per_second` |
  | Duration | `_seconds` or `_milliseconds` | integer | `uptime_seconds` |
  | Point in time | `_at` | string, `date-time` | `created_at` |
  | Ratio | `_ratio` | number, 0.0 to 1.0 inclusive | `completion_ratio` |
  | Count | `_count` | integer | `piece_count` |

- Every integer declares its `format` *(linted)*. Timestamps are
  [RFC 3339](https://www.rfc-editor.org/rfc/rfc3339.html) date-times in UTC
  with a `Z` suffix.
- Booleans are named as adjectives or past participles, without an `is_`
  prefix: `private`, `verified`.

## Identifiers

- Resource IDs are opaque, server-assigned strings. Clients must not parse
  them or derive them from other values. They are stable for the lifetime of
  the resource and are not reused after deletion: an ID never names another
  resource. Restoring a backup brings the backup's resources back under the
  IDs they had, which are theirs.
- Engine handles and internal indexes never appear as public identifiers.
- Protocol identifiers are exposed separately from resource IDs, for example
  `info_hashes`, a list of objects with `algorithm` and `value`. `value` is
  lowercase hexadecimal.

## Representations

- JSON bodies use `application/json` in UTF-8, except merge patches, which
  use `application/merge-patch+json`. Torrent files are uploaded as
  `multipart/form-data`. Errors use `application/problem+json`.
- Each resource has separate request and response schemas when they differ.
  Response-only members are `readOnly`. Request schemas set
  `additionalProperties: false`, so unknown and read-only members are
  rejected with `422 Unprocessable Content`.
- Response representations include every documented member. A member whose
  value is unknown or absent is `null` and declared nullable; a member is
  omitted only where the contract says so explicitly.
- In requests, an omitted member keeps its current or default value. `null`
  is accepted only where the contract allows removing a value, and never
  stands in for `false` or zero.
- Each schema documents defaults, bounds, enum values, and the meaning of
  `null` for its members.
- Examples are written with the Example Object's `value` field, not
  `dataValue` or `serializedValue` *(linted)*. Schemas use the JSON Schema
  `examples` array, not the deprecated `example` keyword. Every request and
  response body, parameter, and schema property has an example *(linted)*.

## Links

Resources link to related resources instead of leaving clients to build
URLs.

- Every resource representation has a `links` object. Each member is a link
  name whose value is a URI reference resolved against the request URI.
  Responses use absolute paths, such as `/api/v1/torrents/trr_01`.
- `self` is always present. Collections add `next` while another page
  exists and omit it on the last page. Registered link relations of
  [RFC 8288](https://www.rfc-editor.org/rfc/rfc8288.html) keep their
  registered names, even with hyphens such as `service-desc`; the
  `snake_case` rule for JSON members does not apply inside `links` *(linted)*.
- Other link names are project names documented with the resource, such as
  `configuration`, `files`, `statistics`, and `content`. Project link names
  are `snake_case`; the lint cannot tell them from registered names, so
  review holds them to it. A link to a resource that does not exist yet,
  such as `files` before metadata is available, is present and returns the
  documented status when followed.

## Collections and pagination

- A collection response is an object with an `items` array and `links`.
  Collections are never returned as bare arrays.
- Pagination uses opaque cursors. `page_size` sets the page length, from 1 to
  200 with a default of 50; values outside the bounds are rejected as
  `malformed-request` rather than clamped. `cursor` continues from a `next`
  link.
- Clients follow `next` links rather than building cursors. A cursor is valid
  only with the filters it was issued for; changing them, or sending a
  malformed or expired cursor, is a `malformed-request`.
- Each collection documents its sort order. Sorting is deterministic and
  ends with the resource ID as a tie-breaker, so pages neither repeat nor
  skip items that existed for the whole traversal.
- Filters are query parameters named after the member they filter. A filter
  may repeat to match any of several values, such as
  `?observed_state=downloading&observed_state=paused`. Unknown query
  parameters are a `malformed-request`.
- Collections do not report total counts unless the contract adds them for
  a specific collection.

## Methods and status codes

| Method | Use | Success |
|---|---|---|
| GET | Read a resource or collection. Safe. | `200 OK`, or `304 Not Modified` for a matching `If-None-Match` |
| HEAD | GET without a body. Safe; never creates readers or prefetches. | as GET |
| POST | Create a member of a collection. | `201 Created` with `Location` and the new representation |
| PATCH | Apply an `application/merge-patch+json` patch to a writable resource. | `200 OK` with the updated representation |
| DELETE | Remove a resource. | `204 No Content` |

- Creation returns `201 Created` as soon as the resource exists, even while
  background work such as metadata retrieval continues. `202 Accepted` is
  used only for operations whose result is not yet a resource, together with
  a documented status resource.
- Operations that change state are modeled through writable fields rather
  than action routes. Pausing a torrent is a PATCH of its desired state.
- A method a resource does not support returns `405 Method Not Allowed` with
  an `Allow` header.
- A request body in a media type the operation does not accept returns
  `415 Unsupported Media Type` with an `Accept` header listing the accepted
  types, or `Accept-Patch` for PATCH
  ([RFC 5789](https://www.rfc-editor.org/rfc/rfc5789.html)).

## Conditional requests and concurrency

- Resources that clients cache send an `ETag`. GET honors `If-None-Match`.
- An ETag is opaque to clients, but each `ETag` header in the contract
  declares its format as a `pattern`, such as a prefix naming the resource
  and a digest, so contract tests check every tag the server sends and the
  examples show real ones. Each `If-Match` parameter shows its own
  resource's tag; the parameters declare no pattern, since any stale value
  is a `412`.
- PATCH must carry `If-Match`. A request without it receives
  `428 Precondition Required`
  ([RFC 6585](https://www.rfc-editor.org/rfc/rfc6585.html)), and a stale
  value receives `412 Precondition Failed`.
- A torrent's configuration ETag is independent of its observed engine
  state. A title estimate's ETag covers both title and selected file
  progress. A change to file progress can invalidate it even when the
  title's progress is unchanged.
- State-bearing responses normally send `Cache-Control: no-cache`, so
  caches revalidate before reuse. The OpenAPI document, posters, and avatars
  also send it. Health checks, responses that hold a secret, file
  progress snapshots, and title-estimate responses with status `200`, `201`,
  or `304` use `no-store`. File content sends no cache directive and relies
  on its strong ETag, which identifies its bytes.

### File progress checkpoints

API clients can use checkpoints for a person profile. A native playback
credential requires them. Each checkpoint protects one file. It does not
also update [title progress](lifecycle.md#profiles-and-progress).

At the start of a watch, read
`GET /api/v1/profiles/{profile_id}/torrents/{torrent_id}/progress/{file_id}/snapshot`.
Use the position, viewed mark, and opaque `revision` from that same response.
A successful snapshot with `progress: null` provides a valid first revision.
If the read fails, retry the read before starting or play without saving.
A later read cannot establish which revision the viewer started from.

Send a JSON `PUT` to the snapshot's `links.progress` URL. For example, a
player that started from revision `3fd20cfbe76a49c0a2a5ade27fe9f69c` can
save its position at 20 seconds with this body.

```json
{
  "expected_revision": "3fd20cfbe76a49c0a2a5ade27fe9f69c",
  "checkpoint_id": "90c04bfe73814e9f87dccd528cd1bbdd",
  "progress": { "position_seconds": 20, "duration_seconds": 100, "viewed": false }
}
```

Serialize writes for each watch. Generate 16 fresh random bytes encoded as
32 lowercase hexadecimal characters for each new checkpoint ID. On `201`
(creation) or `200` (update or replay), use the returned `revision` as the
next `expected_revision`. Keep the returned viewed mark for subsequent saves.

If the response is lost, retry the identical request while still authorized.
Bound the retries and keep the same checkpoint ID and body on each attempt.
While the checkpoint is current, a retry succeeds without applying the sample
again. If the outcome remains unknown, a conservative client can pause
periodic saves. TorrPlayer checks the snapshot before resuming. The local
built-in player can send its next sample against the last confirmed
revision. A competing write makes that revision stale. See
[ADR 15](adr/0015-remote-service-client.md#progress-saves-and-recovery).

A player closing at 30 seconds can send one final checkpoint with
the original revision and the outstanding sample in `after`.

```json
{
  "expected_revision": "3fd20cfbe76a49c0a2a5ade27fe9f69c",
  "checkpoint_id": "41462fdb8c3945ddaf794d608346c5fe",
  "progress": { "position_seconds": 30, "duration_seconds": 100, "viewed": false },
  "after": {
    "checkpoint_id": "90c04bfe73814e9f87dccd528cd1bbdd",
    "progress": { "position_seconds": 20, "duration_seconds": 100, "viewed": false }
  }
}
```

The final save can commit if the original revision is still current or if
that one preceding checkpoint just committed. If the final save arrives
first, the late 20-second write cannot undo it.

- On `409 stale-progress-save`, stop saving for this watch and discard its
  queued writes. A new watch can start from a fresh snapshot. Never attach
  an older sample to a competing writer's revision.
- Checkpoints need no extra HTTP preconditions. If supplied, `If-Match` and
  `If-None-Match` are checked before duplicate recognition. A failed condition
  returns `412 Precondition Failed` even if the original write committed.
  Reconcile with a fresh snapshot before starting a new watch.

## Content resources

File content is served by the `content` subresource of a file.

- The response carries `Accept-Ranges: bytes`, `Content-Length`, a
  `Content-Type`, a strong `ETag` that identifies the file's bytes, and a
  `Content-Disposition` that carries the file name, encoded as
  [RFC 6266](https://www.rfc-editor.org/rfc/rfc6266.html) specifies.
- Torrent files are untrusted, and a browser renders an inline response as a
  page on the API's origin, where its scripts could call the API. Only audio,
  video, raster image, and WebVTT subtitle types are served with their own
  `Content-Type` and `Content-Disposition: inline`. Every other file,
  including HTML and SVG, is served as `application/octet-stream` with
  `Content-Disposition: attachment`. Every content response also sends
  `X-Content-Type-Options: nosniff` and `Content-Security-Policy: sandbox`.
- A single byte range, including open-ended and suffix ranges, returns
  `206 Partial Content` with `Content-Range`. An unsatisfiable range returns
  `416 Range Not Satisfiable` with `Content-Range: bytes */<length>`.
  `If-Range` is honored.
- The server does not produce `multipart/byteranges` responses. It ignores a
  `Range` header that asks for more than one range and serves the full
  representation with `200 OK`, as RFC 9110 permits.
- Once headers are sent, a failure ends the stream as described in the
  [implementation plan](implementation-plan.md); it never becomes a second
  response. Over HTTP/1.1 the connection closes. Over HTTP/2 only that
  stream is reset: with `CANCEL` when the stream was canceled, by pausing,
  failure, deletion, or shutdown, or when its piece wait bound expired, and
  with `INTERNAL_ERROR` otherwise.

## Errors

Errors use Problem Details with `application/problem+json`.

- Every problem has `type`, `title`, and `status`; `detail` explains the
  specific occurrence and `instance` may identify it. `title` is the same for
  every occurrence of a type.
- A problem type is a [`tag:` URI](https://www.rfc-editor.org/rfc/rfc4151.html)
  formed from the base `tag:skunkie.github.io,2026:torrplay/problems/` and the
  type's name, such as
  `tag:skunkie.github.io,2026:torrplay/problems/not-found`. Tag URIs are
  stable identifiers that need no hosting; they are not meant to be
  dereferenced, so the contract documents each type instead.
- Clients branch on `type`, never on `title` or `detail`.
- An invalid path or query parameter is a `malformed-request` (400); a body
  that parses but violates its schema or a documented rule is a
  `validation-failed` (422). Both add an `errors` array whose entries each
  have a `detail` and either a `parameter` name or, for a body member, a
  `pointer`, an [RFC 6901](https://www.rfc-editor.org/rfc/rfc6901.html) JSON
  Pointer. A multipart body is addressed through the object schema OpenAPI
  describes it with, so a form field is a pointer such as `/metainfo`.
- An uploaded file that is not valid torrent metainfo, or a magnet URI that
  cannot be parsed, is a `validation-failed` whose `pointer` names the field.
  `unsupported-torrent` is reserved for valid torrents the engine cannot
  handle, such as v2-only torrents and memory torrents whose piece length
  exceeds cache capacity.
- Every problem the application answers has a `request_id` member, the
  request's ID that the `X-Request-Id` header of every response gives, so a
  reported problem leads to its log records
  ([observability](observability.md#request-ids)).
- Problems never include credentials, private tracker parameters, or
  internal paths.

The initial problem types, by name, each appended to the base above:

| Name | Status | Used when |
|---|---|---|
| `malformed-request` | 400 | The body cannot be parsed, or a path or query parameter is unknown, malformed, or out of bounds, including an invalid cursor. |
| `authentication-required` | 401 | The operation requires a valid credential. Native playback grant exchange and session checks require one even without a password. |
| `insufficient-scope` | 403 | The credential's scope or torrent does not allow the operation. |
| `invalid-credentials` | 403 | The password a request gives does not match. |
| `forbidden` | 403 | The resource is not served to the client's address: the DLNA media server is not to public addresses, nor, while authentication is off, are operations that need a credential once a password is set. |
| `not-found` | 404 | The target resource does not exist. |
| `method-not-allowed` | 405 | The resource does not support the method. |
| `not-acceptable` | 406 | No supported media type matches `Accept`. |
| `request-timeout` | 408 | The request body did not arrive within the request body timeout, 30 seconds by default, or, for a backup's restore, stopped arriving for that long. |
| `lifecycle-conflict` | 409 | The resource's current state does not allow the request, such as reading files before metadata is available. |
| `stale-progress-save` | 409 | The checkpoint conflicts with the current file progress revision. |
| `duplicate-torrent` | 409 | A torrent with the same info hash already exists; the `torrent` extension member holds its URI. |
| `too-many-preloads` | 409 | Creating a preload would exceed the limit of active preloads per file or in total. |
| `duplicate-profile` | 409 | Another profile has the name; the `profile` extension member holds its URI. |
| `too-many-profiles` | 409 | Creating a profile would exceed the limit of profiles. |
| `too-many-access-tokens` | 409 | Creating an access token would exceed the limit of access tokens. |
| `too-many-temporary-torrents` | 409 | Adding a temporary torrent would exceed `temporary_torrent_limit`, and too few existing torrents are eligible for eviction. |
| `precondition-failed` | 412 | A request precondition failed, such as a nonmatching `If-Match` or a matching `If-None-Match` on a write. |
| `content-too-large` | 413 | The request body exceeds its documented limit. |
| `unsupported-media-type` | 415 | The request's `Content-Type` is not accepted by the operation. |
| `range-not-satisfiable` | 416 | No requested range overlaps the content. |
| `validation-failed` | 422 | The body parses but violates its schema or a documented rule, including unknown and read-only members, invalid torrent metainfo, and an unparsable magnet URI. |
| `misdirected-request` | 421 | The request's `Host` is not an allowed host. |
| `unsupported-torrent` | 422 | A valid torrent's version or features are not supported, such as a v2-only torrent, pieces longer than cache capacity in memory storage, or files the download directory cannot hold in disk storage. |
| `precondition-required` | 428 | A PATCH omits `If-Match`. |
| `too-many-attempts` | 429 | Recent wrong passwords make the request wait; `Retry-After` gives how long. |
| `internal-error` | 500 | An unexpected failure. |
| `engine-unavailable` | 503 | The engine is unavailable or the native playback grant or session limit was reached. The service sends `Retry-After` when a retry time is known. |
| `insufficient-storage` | 507 | A filesystem has less free space than the request needs: the download directory's for a torrent in disk storage, or the data directory's for a backup's temporary file. |

Adding a problem type is an additive change; changing a type's meaning or
status is not.

## Service endpoints

- `GET /api/v1` returns the API's entry point, and `/api/v1/` with a
  trailing slash answers `308 Permanent Redirect` to it, since paths never
  end in a slash *(linted)*. The entry point has links to the top-level
  collections and resources and a `service-desc` link
  ([RFC 8631](https://www.rfc-editor.org/rfc/rfc8631.html)) to the OpenAPI
  document, served at `/api/v1/openapi.yaml` as `application/yaml`
  ([RFC 9512](https://www.rfc-editor.org/rfc/rfc9512.html)).
- A `service-doc` link names `/api/v1/reference`, an HTML page that renders
  the document with [Scalar](https://scalar.com)'s API reference. The server
  holds Scalar's bundle, which `/api/v1/reference/scalar.js` serves, so the
  page works without internet access, and its Content-Security-Policy keeps
  it from loading anything from another origin. Like the document, the page
  needs no credential; test requests made from it do while authentication
  is on.
- `/.well-known/api-catalog` serves the API catalog
  ([RFC 9727](https://www.rfc-editor.org/rfc/rfc9727.html)): a linkset
  ([RFC 9264](https://www.rfc-editor.org/rfc/rfc9264.html)) as
  `application/linkset+json` of the RFC 9727 profile, whose one link
  context, `/api/v1`, links the document as `service-desc`, the reference
  page as `service-doc`, and `/readyz` as `status`, each with its media
  type. It answers GET and HEAD without a credential, and the entry point
  links it as `api-catalog`, so clients and crawlers find the API from the
  host alone.
- Liveness and readiness are outside the versioned API at `/livez` and
  `/readyz`. Both return `200 OK` when healthy and `503 Service Unavailable`
  with a Problem Details body when not. `/readyz` reports unavailable while
  the engine is starting or shutting down.
- The [web client](adr/0011-web-client.md) takes every other path, outside
  the contract. A `GET` or `HEAD` of a file of its bundle answers the file;
  of a path whose last segment names no file, the client's `index.html`,
  since the client routes its pages itself. Its files need no credential,
  since the client signs in itself, and are cached by strong ETags. Paths
  under `/api`, `/dlna`, `/stremio`, `/.well-known`, `/metrics`, `/livez`,
  and `/readyz` are never the client's: an unknown one, a missing file, and
  any other method answer `not-found`, as they do without a client.

## Security

- The default security alternatives allow anonymous local access until
  a password is set. Operations with `security: []` accept requests without
  a bearer token. The contract lists `accessToken` and `nativePlaybackToken`
  bearer credentials and the `playbackToken` query scheme where supported.
  Native session checks and deletion always require the session credential.
  See [authentication](lifecycle.md#authentication).
- Any operation that needs a credential may answer `401
  authentication-required`, with `WWW-Authenticate`, `403 insufficient-scope`,
  and, while authentication is off, `403 forbidden` to a client beyond the
  local networks; any operation may answer `421 misdirected-request` for a
  `Host` that is not allowed. Like `405` and `406`, the contract leaves these
  to the conventions rather than repeating them on each operation.
- Every response carries `X-Request-Id`, as
  [observability](observability.md#request-ids) describes. Like the
  statuses above, the contract leaves it to the conventions rather than
  declaring it on each response.
- Responses that hold a secret carry `Cache-Control: no-store`.
- Request bodies, uploaded torrent files, and magnet URIs have documented
  size limits, and oversized input is rejected before it is fully buffered.
  A request body must arrive within the request body timeout, so a client
  that stops sending cannot hold a request open; a backup's restore, whose
  body may be far larger, must instead never stop arriving for that long.
  Streamed responses are exempt from fixed deadlines.
- Private tracker parameters and other credentials are redacted from logs,
  problems, and examples.
