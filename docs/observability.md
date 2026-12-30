<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

# Observability

TorrPlay describes itself through four resources, log records on standard
error and in rotating files, and a request ID on every response. Each
resource answers a question one kind of reader asks; a field that answers
none of them is left out.

| Resource | Reader | Question |
| --- | --- | --- |
| `GET /api/v1/system` | a bug report, an about dialog | What is running, where, since when, how big is it, and at which URLs? |
| `GET /api/v1/statistics` | a person or an agent watching playback | Is it streaming, waiting, or downloading, and how fast? |
| `GET /api/v1/log-records` | a client's log view, an agent | What went wrong recently, and before the last restart? |
| `GET /metrics` | Prometheus | Every number above, over time. |

`api/openapi.yaml` defines the three JSON resources; this document adds the
reasons behind them and the metric catalog, which the contract does not
spell out, and the format of log records.

## Access

The `metrics` access token scope reads `/metrics`, the system resource, and
the application's and the piece cache's statistics, and nothing else. A
scraper's token kept in a monitoring system's configuration then cannot
change torrents, read the library, or issue playback tokens. It travels only
as a bearer token, never in a URL.

Log records need an `api` token. They name torrents, files, profiles, and
client addresses, which is more than a monitoring system needs.

While no password is set, these resources follow every other operation: they
need no credential, and they are refused beyond the local networks.

## Design choices

- **Units in names.** Every number names its unit: `uptime_seconds`,
  `resident_memory_bytes`, `download_rate_bytes_per_second`. A rate states
  the window it averages, about 5 seconds.
- **Totals and their start.** Byte totals count from when the process
  started, which the system resource gives as `started_at`, so a reader can
  tell a restart from a drop. `uptime_seconds` comes from a monotonic clock,
  which is right even when the system clock or the client's is wrong.
- **Memory beside the cache.** `resident_memory_bytes` measures resident
  pages across the process, including resident piece buffers.
  `/api/v1/cache/statistics` reports bytes charged against cache capacity,
  including reservations that may have no resident pages yet. The cache
  capacity limits those charges only.
- **Counts by observed state.** Torrents are counted by the observed states
  every other operation uses, rather than "active" or "loaded", which the
  engine does not define.
- **Waiting readers.** A player stalls while its reader waits for a missing
  piece. The number of readers waiting now, and the histogram of how long
  waits last, are the most direct signs that peers cannot keep up.
- **Streamed against downloaded.** `streamed_bytes` beside
  `downloaded_bytes` shows how much was fetched but never played, or
  fetched again after eviction.
- **Rates only in JSON.** `/metrics` exports counters, from which Prometheus
  derives rates over any window. A rate gauge would only show the instant
  of each scrape.
- **No platform guesses.** The system resource reports what the build
  targets. It does not guess whether it runs in a container, and it does not
  list listening addresses, which the client already used and DLNA
  advertises.

## Log records

TorrPlay writes each log record to standard error and to rotating log
files. Both receive what the `log_level` setting and `--log-filter` let
through, and both carry the same members, so a collector, a person reading
a file, and a client of the API see the same record.

On Android, the log viewer reads the embedded server's rotating files in
app-private storage. The writer and run ID belong to the app process.
Restarting the service in that process continues the same log sequence
and reapplies the saved log level. The viewer excludes Android system logs.

The same lifetime applies to transfer totals, cache evictions, peer
connection attempts, hash checks and completed piece waits. A replacement
engine starts with no live peers or readers and an empty cache. Its rates
and current usage reflect only the new session.

Each HTTP response, the DLNA and Stremio interfaces' included, is logged as a
`response` record with its method, route template, status, and elapsed
milliseconds once its headers are ready. It is a `debug` record, since
clients poll and fetch media ranges continually and
[the metrics](#metrics) count every response already. A `5xx` other than
`503` is a `warn` record instead, beside any record that names its cause; a
`503` reports the lifecycle, as `/readyz` does while the engine starts, and
stays a `debug` record.

Use `--log-filter torrplay_engine::heap_trim=debug` to see heap trimming
diagnostics. When the measured memory falls after a trim, the
`trimmed the process heap` record includes the metric, its before and
after values, the observed drop, cache usage, and the trim duration.
The worker samples anonymous RSS on glibc Linux, physical footprint on
macOS, and private commit on Windows. These values differ from the
whole-process resident memory metric. A failed trim call emits a
`heap trim failed` debug record.

### Standard error

`--log-format text|json`, or the `TORRPLAY_LOG_FORMAT` environment variable,
chooses the format. Without either, it is `text` when standard error is a
terminal and `json` otherwise, so a container or a systemd unit gets JSON
without configuration. The text format is for people and may change; the
JSON format is one object per line, which collectors such as Vector, Loki,
and journald's JSON export read as it is, with these members:

| Member | Type | Meaning |
| --- | --- | --- |
| `sequence` | integer | The record's position among every record the log files have held, 1 for the first, continued across restarts; it orders records logged in the same millisecond and shows gaps. Lines in the log files and on standard error are in this order, and a later sequence never carries an earlier time. Without log files, it counts from the process's start. |
| `logged_at` | string | When the record was logged, in UTC, as RFC 3339 to the millisecond. |
| `level` | string | `error`, `warn`, `info`, `debug`, or `trace`. |
| `run_id` | string | The process's run ID, also in the system resource, which tells one run's records from another's. |
| `request_id` | string or null | The ID of the HTTP request the record was logged for, or null outside a request. |
| `target` | string | The module that logged the record, such as `torrplay_server`. |
| `message` | string | The message. |
| `fields` | object | The record's structured fields, each value as text. |

- **Bounds.** A message is cut to 4096 bytes and a field's value to 1024,
  at a character boundary, with an ellipsis. A record keeps at most 32
  fields.
- **Fields.** Values are text: strings as they are, and other values as
  the text format formats them, so `fields` stays one map of strings.
  Fields of the spans a record was logged in are included; the record's
  own field wins over a span's of the same name.
- **Redaction.** Credentials and private tracker parameters are redacted
  where they are logged. URLs and magnet URIs in messages and values are
  redacted again before a record is written anywhere.

### Log files

The files are JSON lines in the data directory's `logs/` folder:
`torrplay.jsonl`, renamed to `torrplay.1.jsonl` when the next record would
take it past 8 MiB, each older file moving up one number, with at most 4
files kept, so they hold at most 32 MiB. They survive restarts, so the
records before a crash or a failed start are still available for bug
reports, including for desktop launches without a terminal. The text
format on standard error does not change the files.

- **Never blocking.** A background thread writes the files, through a queue
  of 1024 records. When the queue is full or the disk fails, records are
  dropped rather than delaying the code that logs them, and
  `torrplay_log_records_dropped_total` counts them. Standard error is
  written by the thread that logs, so one that stalls holds up every thread
  that logs, in both formats; in the JSON format, the record has been queued
  for the files by then.
- **Crashes.** A panic is logged as an `error` record and flushed to the
  files before the process ends, and exiting flushes what is queued, each
  waiting at most 2 seconds. A line a crash cut short is ended when the
  files are next opened, so it never joins the next record.
- **Without files.** When the data directory or its `logs/` folder cannot
  be opened, a warning says so, records go to standard error only, and
  `/api/v1/log-records` lists none.
- **Ownership.** The files belong to the data directory, like the database,
  and hold what the library holds: torrent names, file names, and client
  addresses.

### Reading records

`/api/v1/log-records` reads the files, newest first, on a blocking worker,
so a request scans at most the 32 MiB they hold.

- **Runs and requests.** `run_id` tells one process's records from an
  earlier run's. `request_id` names the HTTP request a record was logged
  for, as the `X-Request-Id` response header and the `request_id` member of
  a problem give it, so a reported error leads to its records.
- **Following.** A client that follows the log passes the highest sequence
  it has seen as `after_sequence` and follows `next` links until none
  remains. If `oldest_sequence` is more than one past that sequence,
  rotation removed records the client never read. `latest_sequence` counts
  records still queued for the files.
- **Filters.** `min_level` keeps a level and the more severe ones, the
  question a person asks ("warnings and worse"), rather than one exact
  level. `contains` is a case-insensitive substring of the message, the
  target, the request ID, or a field's name or value, such as a torrent ID.
  It is not the library search, whose typo tolerance would match unrelated
  records.
- **Following live.** Server-Sent Events may come later. The
  `after_sequence` cursor serves the client and MCP without them, and a
  browser's `EventSource` cannot send an `Authorization` header.

## Request IDs

Every response carries `X-Request-Id`, and every log record written while
serving the request names it as `request_id`. A request that carries its own
`X-Request-Id` of 1 to 128 letters, digits, and `. _ : -`, as a reverse
proxy may add, keeps it, so the proxy's logs and TorrPlay's agree; any other
value is replaced with a `req_` ID the application chooses. Problems repeat
it as their `request_id` member. The name is the de facto one proxies and
platforms already use, although RFC 6648 discourages new `X-` names.

## Metrics

`/metrics` serves the Prometheus text exposition format, version 0.0.4.
Metric names follow Prometheus conventions: base units, `_total` on
counters, and the `torrplay_` prefix on everything but the standard process
metrics. No label holds a torrent ID, a name, or a raw path, so the number
of series stays bounded.

| Metric | Type | Labels | Meaning |
| --- | --- | --- | --- |
| `torrplay_build_info` | gauge | `version` | Always 1; the label carries the version. |
| `process_start_time_seconds` | gauge | | When the process started, in Unix seconds. |
| `process_resident_memory_bytes` | gauge | | The process's resident set size on Linux, Android, and macOS, and working set size on Windows. |
| `process_cpu_seconds_total` | counter | | User and system CPU time the process has used. |
| `process_open_fds` | gauge | | Open file descriptors. |
| `process_max_fds` | gauge | | The limit on open file descriptors. |
| `torrplay_torrents` | gauge | `observed_state` | Torrents in each observed state, every state present. |
| `torrplay_readers` | gauge | `state`: `active`, `idle` | Readers serving a stream, and idle readers. |
| `torrplay_waiting_readers` | gauge | | Active readers waiting for a missing piece. |
| `torrplay_peers` | gauge | | Connected peers summed over torrents. |
| `torrplay_peer_connections_total` | counter | `transport`: `tcp`, `utp`, `socks`; `outcome`: `succeeded`, `failed` | Finished attempts to connect to a peer. |
| `torrplay_piece_hash_checks_total` | counter | `result`: `passed`, `failed` | Downloaded pieces checked against their hash. A failure is bad peer data; a check that could not run counts in neither. |
| `torrplay_downloaded_bytes_total` | counter | | Piece data downloaded from peers, without duplicates. |
| `torrplay_uploaded_bytes_total` | counter | | Piece data uploaded to peers. |
| `torrplay_streamed_bytes_total` | counter | | File content sent in streams. |
| `torrplay_cache_capacity_bytes` | gauge | | The cache capacity in effect. |
| `torrplay_cache_usage_bytes` | gauge | | Bytes counted against the capacity. |
| `torrplay_cache_resident_bytes` | gauge | | Bytes in resident piece buffers, excluding reservations, reusable buffers, and buffers awaiting teardown. |
| `torrplay_cache_pinned_bytes` | gauge | | Resident pieces covered by a pinned range. |
| `torrplay_cache_evictions_total` | counter | | Pieces evicted. |
| `torrplay_piece_wait_seconds` | histogram | `outcome`: `ready`, `timed_out`, `canceled` | How long a reader waited for a missing piece, observed when the wait ends. |
| `torrplay_http_requests_total` | counter | `method`, `route`, `status` | Responses, counted when their headers are sent. |
| `torrplay_http_response_head_seconds` | histogram | `method`, `route` | Time from a request's arrival until its response headers are sent. |
| `torrplay_log_records_total` | counter | `level` | Records logged, by level, for alerting on a rise in errors. |
| `torrplay_log_records_dropped_total` | counter | | Records the log files did not receive; absent without log files. |

- **Process metrics.** They follow the Prometheus client libraries' standard
  names, so existing dashboards read them. Linux, Android, macOS, and Windows
  report resident memory and the total CPU time across all process threads.
  Linux and Android also report open file descriptors and their soft limit
  from `/proc`. Unavailable measurements are omitted.
- **Piece waits.** Reads of pieces already held are not observed, so the
  histogram's count is the number of waits. A `timed_out` wait reached the
  piece wait bound and canceled its stream. The buckets are 0.01, 0.05,
  0.1, 0.25, 0.5, 1, 2.5, 5, 10, 30, 60, and 120 seconds.
- **Response heads.** A stream's total duration measures the player, not the
  server, so the histogram ends when the headers are sent: for content, once
  its reader is open, without waiting for piece data. The buckets are
  0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2.5, 5, and 10 seconds.
- **Routes.** `route` is the matched route's template, such as
  `/api/v1/torrents/{torrent_id}`, including the DLNA and Stremio routes, or
  `unmatched`. `method` is the request method for the methods any route
  serves, `SUBSCRIBE` and `UNSUBSCRIBE` included, and `other` for the rest.

## Heap profiling

### Download a diagnostic build

Run [Profiler validation](../.github/workflows/profiler-validation.yml)
manually in GitHub Actions. Select the revision and choose whether to
enable automatic startup (`auto_start`, off by default). Download the
artifact and its SHA-256 file from the run within seven days. Keep the
exact binary and its matching symbols (PDB on Windows or universal dSYM
on macOS) to symbolize captures.

| Platform | Diagnostic artifacts |
| --- | --- |
| Linux x86-64 and ARM64 | Service `.deb` and portable desktop binary |
| Windows x64 and ARM64 | Portable server and desktop executables with PDBs |
| macOS Intel and Apple Silicon | Universal desktop binary, ad hoc signed |
| Android x64 and ARM64 | Experimental backends for the Android shell, tested in the x64 emulator only |

The diagnostic `.deb` replaces the regular service. It satisfies the
matching client's exact service dependency for the same base package
version. Use `sudo apt-get --no-remove install ./<package>.deb` and review
the proposed changes. If the installed client requires a different
version, select a matching build. Restore the regular service package
after diagnosis. APT may ask you to confirm the downgrade.

With automatic startup selected, systemd generates a private token at
`/run/torrplay-profiler/token` on each start and uses `127.0.0.1:8643`.
The automatic package overrides the saved profiler token path and port
without editing `/etc/torrplay/torrplay.env`. To use a different port,
install the manual variant. It honors both saved settings, so check for
a stale token path before switching back.

For portable builds, extract the archive and run its automatic launcher
from a terminal. Use `./start.sh` on Linux or macOS, `pwsh -File ./start.ps1`
on Windows (PowerShell 7.2 or later), or `sh start.sh` in the Android
shell with an executable backend and a writable `--data-dir`. The launcher
prints the path to a fresh private token file and removes it on normal
exit. The Windows server launcher starts a foreground process. For a
Windows service installed separately, configure its service account and
token file as described below.

Starting a binary directly still requires explicit configuration. No
credential ships in an artifact. Automatic startup enables sampling and
the authenticated loopback listener. Captures require a separate request.

### Configure profiling manually

Build the standalone server with the `heap-profiling` Cargo feature, or
add the same feature to the embedded desktop build. Create a separate
profiler token before startup. On Unix, create its file with owner-only
permissions. On Windows, restrict the file ACL to the operator and
the account that runs TorrPlay. The token file contains 64 lowercase hex
digits with an optional line ending. In a Unix terminal, run this Bash
example to create a fresh private directory and start TorrPlay in the
foreground. Copy the printed token file path for the second terminal.

```bash
(
  set -e
  umask 077
  profile_dir=$(mktemp -d "$HOME/torrplay-profiler.XXXXXXXX")
  openssl rand -hex 32 > "$profile_dir/token"
  printf 'Profiler token file: %s\n' "$profile_dir/token"
  CARGO_PROFILE_RELEASE_DEBUG=1 \
  TORRPLAY_PROFILER_TOKEN_FILE="$profile_dir/token" \
    cargo run --release -p torrplay --no-default-features --features heap-profiling
)
```

Set `TORRPLAY_PROFILER_TOKEN_FILE` in the service startup environment
when running as a service. On Windows, set the token path and optional
port in `%ProgramData%\TorrPlay\torrplay.env`, which takes precedence
over the service process environment. Without a token path, sampling and
the listener stay off. The listener binds only to IPv4 loopback and
uses port 8643 by default.
`TORRPLAY_PROFILER_PORT` changes the port and requires a token file.
Setting a port alone fails startup in a profiling-enabled build. Port
zero asks the OS to assign a port, which TorrPlay logs at startup.

For manual configuration, rotate the token by replacing the private file
and restarting TorrPlay.
To disable profiling, remove both profiler settings and restart. Keep
reports private. Module paths, addresses and process identifiers can
reveal details of the host. Remove reports after diagnosis.

### Capture a heap profile

Request `GET /debug/pprof/heap` on the loopback listener with the profiler token
in the Bearer authorization header. The profiler serves a gzip-compressed
pprof file independently of the application password. Once TorrPlay is
listening, run the following in a second Bash terminal. Enter the token
file path printed at startup. For the automatic Debian service, enter
`/run/torrplay-profiler/token`. The example uses sudo to read that file
when needed and passes the header to curl through standard input.

Save profiles and bundles in a separate private directory under your home
directory. The Unix launcher removes its token directory on exit. Systemd
clears the service's runtime directory on stop or restart.

```bash
(
  set -eo pipefail
  umask 077
  IFS= read -r -p 'Profiler token file: ' token_file
  if [[ $token_file == /run/torrplay-profiler/token && ! -r $token_file ]]; then
    token=$(sudo cat /run/torrplay-profiler/token)
  else
    token=$(cat -- "${token_file:?}")
  fi
  capture_dir=$(mktemp -d "$HOME/torrplay-capture.XXXXXXXX")
  printf 'Capture directory: %s\n' "$capture_dir"
  printf 'header = "Authorization: Bearer %s"\n' "$token" |
    curl --config - --noproxy 127.0.0.1 --fail --output "$capture_dir/heap.pb.gz" \
      http://127.0.0.1:8643/debug/pprof/heap
  pprof -top "$capture_dir/heap.pb.gz"
)
```

If you created the token manually, delete it and its private directory
after stopping the example server. Delete the separate capture directory
when you finish analyzing the reports.

The profile reports unscaled bytes from sampled live Rust allocations.
Each thread samples when it crosses 64 KiB of allocations. Large allocations
are more likely to be sampled. The pprof comment and the bundle's
`sampling` object distinguish cumulative drops from full stacks.
`live_samples` counts occupied slots in this snapshot. `capacity` is
4,096 slots divided into 256 buckets of 16. `dropped_since_startup`
counts samples rejected by a full bucket, even if other buckets had room.
Freeing a slot later cannot restore a lost sample. Compare drop deltas
within one run. Occupancy alone cannot tell you what fraction of the heap
was sampled.
`possibly_truncated_live_stacks` counts live stacks reaching `max_frames`
(16). Even with zero drops, an older caller may be missing.

The profile records module load addresses and available identifiers for
offline symbolization. The example build retains limited debug information
for source locations. Keep the unstripped binary and any separate debug
symbols, such as the matching PDB on Windows or dSYM on macOS.

For the accompanying diagnostics, request `GET /debug/pprof/bundle` with
the same authorization header. Save the response as `profile.zip`. It
contains `heap.pb.gz` and `metadata.json` and is capped at 3,337 KiB. The
metadata includes the process and run IDs, version, loaded build ID, build
target, capture time, sampling period, cache charges, and platform memory
measurements. An unavailable OS measurement is JSON null. A bundle
request returns HTTP 503 when the cache is starting or busy. Cache totals
are capacity charges. They include reservations and heap buffers, with
retained and teardown charges shown separately as subsets. The heap-backed
piece cache reports zero mapped cache bytes.

The optional `peer_tables` object in `metadata.json` reports live peer
tables without peer addresses or torrent identifiers. Match each numeric
row to `columns`. Compare the same `serial` within a run. A new table gets
a new serial. `entries` counts stored peers. `capacity` sums the entry
capacities of the table's shards. Each shard reports its current entries
plus room for growth before it needs to resize or reorganize. This value
can change without a change in allocated memory. It does not measure
physical buckets or bytes. `queued` counts peers in that state, while
`queue_depth` counts pending channel messages and `retry_waits` counts
sleeping retries. The two `without_address` counts are subsets of the
corresponding terminal states. Insertion, removal and rejection counts
are cumulative per table. Repeated rejected announcements count separately.
In IPv4-only sessions, `rejected_ipv6` counts an unsupported IPv6
alternative even when the incoming IPv4 address passes the policy checks.

The capture checks at most 128 registered torrents and includes up to 24
live tables. `registered` includes paused registrations. Deferred memory
torrents count toward neither the total nor the sample limit. Skipping a
paused torrent does not make the sample incomplete. Busy tables or limits
can produce a partial result (`truncated`). A busy registry yields `null`.
Gauges are read independently and can disagree during transitions.

The bundle's `allocator` object reports glibc counters on GNU/Linux when
`mallinfo2` is available (glibc 2.33 or newer). Other platforms and older
glibc return `null`. The source is `glibc_mallinfo2`. These are process-wide
allocator observations, including native code using glibc. Another
allocator can bypass glibc entirely.

| Field | Interpretation |
| --- | --- |
| `arena_bytes` | Total storage managed in all arenas, including arenas backed by mappings. |
| `arena_in_use_bytes` | Arena storage outside free lists, including overhead and freed chunks still held in thread caches (tcache). |
| `arena_free_bytes` | Space glibc counts as free in arenas. Fragmentation can prevent returning it to the OS. |
| `mmap_bytes`, `mmap_count` | Bytes and count of allocations mapped directly by glibc outside arenas. Excludes unrelated file mappings and other direct users of mmap. |
| `main_arena_top_bytes` | Size of the main arena's top free chunk (`keepcost`), an idealized release estimate before alignment and retention policies. It is already part of free arena space. |

Arena totals equal in-use plus free arena bytes. These counters describe
allocator space, including virtual pages that may never have been touched
or may have been reclaimed. Compare them with RSS separately. Arenas are
read sequentially, and samples, cache charges and OS counters are taken at
slightly different times. Capture scratch allocations can be visible too.

One request owns the capture slot through delivery. Another
capture returns HTTP 503. The capture deadline is one second and the
delivery deadline is 30 seconds, measured before sending response headers.
An interrupted delivery releases the report and the slot when the
connection closes. Shutdown cancels delivery and waits up to two seconds
for report tasks. Native observations hold no report resources after a
capture times out. If an OS call is still running, new capture requests
receive HTTP 503 until it returns.

## MCP

[The MCP server](mcp.md) reads the system, the statistics, and the log
records with `get_system`, `get_statistics`, and `list_log_records`, and
offers the first two as the resources `torrplay://system` and
`torrplay://statistics`.
