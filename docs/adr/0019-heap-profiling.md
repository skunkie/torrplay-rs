<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

# 19. Capture live heap profiles across platforms

- Status: proposed
- Date: 2026-12-10

## Context

TorrPlay exposes cache statistics and aggregate process metrics. To
diagnose memory behavior during a running workload, developers also need
to know where live allocations originated and how they changed between
captures. Cache accounting includes reservations and heap-backed buffers
through teardown. Pairing allocation stacks with cache counters and OS
measurements shows how cache charges relate to sampled allocations and
process memory.

## Proposal

Offer opt-in profiling builds across TorrPlay's native backend targets.
Validate Linux x86_64 and ARM64, Windows MSVC x64 and ARM64, and Intel and
Apple Silicon macOS, including the architectures in the universal build.
TorrPlay does not ship an Android app. Exercise the standalone Rust
backend experimentally on Android for future platform support. Install
the collector in each executable that owns the torrent engine, including
the standalone service and the embedded desktop server. The
`heap-profiling` feature uses the in-tree `torrplay-profiler` collector
for validation. It wraps the system allocator and bounds live sample
tracking and report generation.

Enable collection explicitly at startup, including for the Windows
service and embedded desktop server. Support sampling from process startup.
Serve captures on a dedicated loopback listener that requires profiler
credentials even when the application password is unset. Keep the capture
route off the application listener.

Enable the listener by setting `TORRPLAY_PROFILER_TOKEN_FILE` to a private
file containing a separate 32-byte secret encoded as 64 lowercase hex
digits. The client sends it as an HTTP Bearer credential. Use a generated
secret and restrict the file to the account running TorrPlay. On Windows,
apply the equivalent file ACL for the service account. The listener binds
IPv4 loopback only. Configure its port with `TORRPLAY_PROFILER_PORT` or
use the default port 8643.

Repeated captures must preserve the running collection so allocations
that survive more than one snapshot remain visible. Give collection,
encoding, and report delivery one shared slot. While that slot is
occupied, reject concurrent capture requests with HTTP 503 without
queuing them. Perform capture off request workers. Bound retained
tracking state, peak memory used to build and encode a snapshot, and the
encoded report size. Document these limits before acceptance. When a
limit is reached, report dropped samples or truncation in the bundle, or
return an explicit limit error if the capture cannot produce a usable
bundle.

Use a 30-second total delivery deadline starting before the response
headers are sent. Partial writes leave the deadline unchanged. On timeout,
disconnect, or shutdown, cancel delivery and close the response if it is
still open. Drop the report buffers and remove any temporary report files
before releasing the slot. Shutdown cancels a stalled delivery without
waiting for the delivery deadline. Release the capture slot and join any
in-flight report encoding within the documented shutdown bound. Run OS
observations separately because native calls cannot always be interrupted.
An observation may finish after shutdown, but it holds no heap snapshot,
report buffers, or capture slot. Allow one native observation at a time
and reject further captures promptly while a timed-out observation is
still running. Keep ordinary builds free of profiling dependencies.

Export live allocation stacks as a [pprof heap profile][pprof], using
the standard gzip-compressed protobuf format. Include module identifiers
and load mappings needed for offline symbolization. Identify whether
the byte counts represent observed samples or estimates of live heap
size. Apply the capture and report limits during pprof encoding.

Serve the raw profile at `GET /debug/pprof/heap`. Offer the profile and
diagnostic context at `GET /debug/pprof/bundle` as a single ZIP containing
`heap.pb.gz` and `metadata.json`. Both routes share the bearer token, capture
slot, and timeouts. Cap the raw profile at 384 KiB and the bundle at 393 KiB.

Each bundle identifies the process, build, target, capture time, and
sampling configuration. Include cache charges for reservations and heap
buffers, including buffers retained for reuse or awaiting teardown. Report
zero mapped cache bytes for the heap-backed cache. Pair those charges with
the OS measurements available on the target. Use RSS and mapping residency on
Linux, resident size and physical footprint on macOS, working set and
private commit on Windows, and RSS and PSS on Android. Keep the OS values
under their own names. A Rust heap report covers allocations routed through
the Rust allocator. OS measurements and native tools provide evidence about
memory outside that scope.

## Options

- [pprof-alloc](https://github.com/howardjohn/pprof-alloc) wraps the system
  allocator and exports sampled live bytes in pprof format. Version 0.6.0
  passed the Android ARM64 compile check. On-device capture and
  symbolization remain unverified. This version keeps uncapped tracking
  maps and generates the entire encoded profile in memory. It needs
  enforceable limits on both tracking and capture before selection.
- [heapscope](https://docs.rs/heapscope/latest/heapscope/) wraps the system
  allocator and supports repeated snapshots in exact and sampled modes.
  Version 0.3.0 rejected the Android ARM64 target. Supporting Android with
  this option requires an upstream port or a separately validated Android
  collector. Evaluate the thread-owned profiler handle, maintenance
  status, and recording overhead.
- [jemalloc](https://jemalloc.net/jemalloc.3.html) provides sampled live
  dumps and allocator statistics. Replacing the allocator can change
  residency, and the Rust wrapper's documented Windows target is MinGW.
- [DHAT](https://docs.rs/dhat/latest/dhat/) can serve as a controlled
  allocation reference. Its public API writes the profile when the session
  ends.
- OS-native profilers can provide independent evidence about allocations
  made outside Rust. Their capture and symbolization workflows differ by
  platform.

## Validation before acceptance

Use the [standalone spike](../../bench/profiler/README.md) to verify that
two captures in one process show the known allocation while it is live
and after it is freed, with a readable Rust stack. Compare optimized
builds with the system allocator and an instrumented wrapper. Measure
capture time, tracking overhead, and output size. Capture from the
release-style standalone service and embedded desktop builds on their
supported architectures, including both slices of the universal macOS
app. Verify offline symbolization with the matching release debug
artifacts. Open the exported profile with the standard `pprof` tool and
verify that it shows the expected change in live bytes on the same Rust
stack across the two captures.

Run Android backend checks as an experiment. Native Android app acceptance
belongs to future Android release work.

Exercise sustained torrent and allocation churn with many distinct stacks
and live allocations. Drive the collector beyond each configured limit.
Verify that retained tracking state, peak capture memory, and encoded
report size stay within their bounds, and that an over-limit capture
reports dropped samples or truncation, or returns a limit error. Verify
that shutdown completes within its bound and the encoder exits when
shutdown begins during capture. With an injected stalled OS observation,
verify that the request times out, releases the capture slot, and leaves
no report to finish during shutdown.

Verify that profiling requires explicit startup configuration in the
Windows service and embedded desktop server. Test that the dedicated
listener binds only to loopback, rejects missing and invalid profiler
credentials even with the application password unset, and accepts valid
credentials. Verify that the application listener has no capture route.

Use a report large enough to fill the test connection's send buffer and
have an authenticated client stop reading after the response headers.
While delivery is stalled, issue a second authenticated capture request
and verify that it promptly receives HTTP 503 and starts no capture.
Use an injected shorter deadline to verify timeout cleanup, then repeat
with a client disconnect. In both cases, verify that the report buffers
and temporary files are released and a fresh capture can start. Repeat
with shutdown while delivery is stalled and a concurrent request is
rejected. Verify that delivery ends, report resources are released, and
the listener and capture worker exit within the shutdown bound.

Use the same large report and an injected deadline for a trickle-reader
test. Read small chunks at intervals shorter than the delivery timeout
and verify that writes make progress while the report remains incomplete.
Verify that delivery ends at the original deadline despite the partial
writes, and that cleanup releases the slot for a fresh capture.

Replay the same local-seeder playback trace with the stock binary and
the selected profiler build. Collect startup, full-cache, and
post-playback measurements. Use the successful full-cache capture
request's duration to set control timers in stock and disabled runs.
Start capture and control windows with a full resident cache and an
active reader. Compare playback behavior and piece waits completed
between the scrapes bracketing each window. Record both the operation
duration and the estimated interval between scrapes. Verify that each
bundle contains live heap stacks, cache accounting, and process memory
measurements for the profiled process.
Use the synthetic mapping probe to check that heap and OS measurements
reflect their respective sources. Review native results and capture
overhead before accepting the proposal.

[pprof]: https://github.com/google/pprof/blob/main/proto/profile.proto
