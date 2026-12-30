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

## Proposed decision

Select the in-tree `torrplay-profiler` collector and the standard pprof
format. Keep the system allocator so switching diagnostics on preserves
the application's allocation strategy. The collector needs fixed tracking
storage, repeated live snapshots, cancellable encoding and native MSVC
support. None of the evaluated libraries demonstrated all four properties.
Use the same collector in the probe and application so the experiment
tests the implementation we intend to maintain. Acceptance remains pending
the checks below.

### Build and access

Offer opt-in profiling builds across TorrPlay's native backend targets.
Validate Linux x86_64 and ARM64, Windows MSVC x64 and ARM64, and Intel and
Apple Silicon macOS, including the architectures in the universal build.
Exercise the standalone Rust backend experimentally on Android. The
[Android test APK](0020-android-delivery.md) excludes the profiler. Install
the collector in each executable that owns the torrent engine, including
the standalone service and the embedded desktop server. Compile it only with
the explicit `heap-profiling` feature. Ordinary debug and release binaries omit it.
Use optimized diagnostic builds with matching symbols for performance
and attribution checks.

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

Read the token once per process. To rotate it, replace the private file
and restart TorrPlay. To disable profiling and revoke access, remove both
`TORRPLAY_PROFILER_TOKEN_FILE` and `TORRPLAY_PROFILER_PORT` and restart
TorrPlay. A port without a token file fails startup. Reject invalid
configuration at startup. Unix rejects group or other permission
bits. On Windows the operator provisions the ACL. Never pass the secret in
a URL or log it. Treat captures as sensitive because they include module
paths, memory addresses and process identifiers. Store them privately,
share only with authorized investigators and delete them after analysis.

### Collection and resource limits

Record observed live samples without extrapolating total heap size.
Each thread samples the allocation that crosses a 64 KiB threshold,
then resets its counter. Large allocations are more likely to appear.
A successful reallocation is a new sampling opportunity. Bucket collisions
can drop samples before the table fills. A missing stack does not establish
that the allocation was freed. Report cumulative drops since startup and
the number of live stacks that filled the frame array in the pprof comment
and bundle metadata. A full array indicates possible truncation because
unwinding stops at the limit.

| Resource | Limit |
| --- | --- |
| Live tracker | 256 buckets of 16 entries, 16 frames each, about 576 KiB on 64-bit targets |
| Snapshot | One table copy and up to 65,536 frame addresses plus the profiler address |
| Native mappings | 128 executable ranges, 4,096 UTF-8 bytes per path, 1,024 loaded modules on Windows |
| Encoding | 3,200 KiB protobuf, 3,328 KiB gzip, 8 KiB metadata, 3,337 KiB ZIP |
| Capture heap budget | 16 MiB per capture, including scratch storage |
| Connections | 16 concurrent, 8 KiB HTTP read buffer, five seconds to read headers |
| Capture | One second from slot acquisition through preparation, OS observation and encoding |
| Delivery | 30 seconds total, including response headers |
| Listener close | Two seconds total to join connections and report workers |

Use 4,096 slots to leave headroom for busy caches without extending the
16-entry scan on each free. Distribute addresses by the high eight bits
of the multiplicative hash. Before enabling sampling, allocate the table
and one reusable snapshot buffer on the heap (576 KiB each on 64-bit
targets). Return busy if the previous capture still holds the buffer or
the tracker lock is unavailable. Copy only entries and the cumulative
drop count under that lock. Keep the buffer allocated between captures
so cleanup never reenters the tracker through deallocation.

Allow up to 11 bytes per frame reference and 27 per distinct mapped
location, 16 more per sample, 64 bytes of overhead per mapping plus
its path and up to 128 identifier bytes, and 1 KiB for remaining fields.
Size buffers for the actual sample and mapping counts within the caps.
Reserve space for incompressible gzip output and stored ZIP entries.

Enforce the heap budget through bounded inputs, capped buffers and
allocation regression checks for the pinned dependencies. Count the
snapshot, address and location tables, module names and identifiers,
OS and cache metadata, compressor and ZIP workspace and final report.
Exclude the persistent tracker, thread stacks, allocator overhead,
OS-internal allocations, socket buffers and HTTP runtime. This budget
does not limit process RSS. Check dependencies again when upgrading.

Repeated captures must preserve the running collection so allocations
that survive more than one snapshot remain visible. Give collection,
encoding, and report delivery one shared slot. While that slot is
occupied, reject concurrent capture requests with HTTP 503 without
queuing them. Perform capture off request workers. Bound retained
tracking state, peak memory used to build and encode a snapshot, and the
encoded report size. When a limit is reached, report dropped samples
or truncation in the bundle. Return an explicit limit error if the
capture cannot produce a usable bundle.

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
still running. The close deadline starts when the application joins the
listener. Signal cancellation at the beginning of application shutdown.
Return a shutdown error on timeout.

### Allocator observation

On GNU/Linux, resolve glibc's `mallinfo2` dynamically at capture time.
It was introduced in glibc 2.33 and returns ten native `size_t` fields by
value. Use the libc binding's layout and avoid a required symbol version
or the older 32-bit `mallinfo` counters. A missing symbol or unsupported
platform produces an explicit JSON null for `allocator`. Only bundles
request this observation. Keep it on the same isolated native worker as
the OS counters, outside allocator hooks and tracker locks. The call can
wait for glibc arena locks. It shares the native observation permit,
deadline and shutdown rules above.

The [glibc implementation](https://codebrowser.dev/glibc/glibc/malloc/malloc.c.html#5328)
walks arenas one at a time. Report total, in-use and free arena bytes,
direct mmap bytes and count, and the main arena's top chunk separately.
Thread caches can count as in use and fragmentation can keep free space
resident. None of these figures establishes live ownership or predicts
RSS reclamation. See [counter semantics](../observability.md#heap-profiling).

### Export

Export live allocation stacks as a [pprof heap profile][pprof], using
the standard gzip-compressed protobuf format. Include module identifiers
and load mappings needed for offline symbolization. Apply the capture and
report limits during pprof encoding.

Serve the raw profile at `GET /debug/pprof/heap`. Offer the profile and
diagnostic context at `GET /debug/pprof/bundle` as a single ZIP containing
`heap.pb.gz` and `metadata.json`. Both routes share the bearer token, capture
slot, and timeouts. Cap the raw profile at 3,328 KiB and the bundle at
3,337 KiB.

Each bundle identifies the process, build, target, capture time, and
sampling configuration. Report `sampling.live_samples`, `sampling.capacity`
and cumulative `sampling.dropped_since_startup` from the same snapshot as
the profile. Occupancy measures occupied slots, not the percentage of live
bytes represented. A later free cannot recover a rejected sample.
Report bounded, best-effort peer table occupancy, state counts, queue
depth, retries and rejection counters alongside the heap profile. Use
process-local table serials and omit peer addresses and torrent identifiers.
Skip busy tables so collection cannot wait for a peer transition.
Include cache charges for reservations and heap
buffers, including buffers retained for reuse or awaiting teardown. Report
zero mapped cache bytes for the heap-backed cache. Pair those charges with
the OS measurements available on the target. Use RSS and mapping residency on
Linux, resident size and physical footprint on macOS, working set and
private commit on Windows, and RSS and PSS on Android. Keep the OS values
under their own names. A Rust heap report covers allocations routed through
the Rust allocator. OS measurements and native tools provide evidence about
memory outside that scope.

## Alternatives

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
  collector. Android is experimental. The more important gaps for
  shipping platforms are the lack of demonstrated fixed capture budgets
  and the cost of active recording in the allocation probe.
- [jemalloc](https://jemalloc.net/jemalloc.3.html) provides sampled live
  dumps and allocator statistics. Replacing the allocator can change
  residency, and the Rust wrapper's documented Windows target is MinGW.
- [DHAT](https://docs.rs/dhat/latest/dhat/) can serve as a controlled
  allocation reference. Its public API writes the profile when the session
  ends.
- OS-native profilers can provide independent evidence about allocations
  made outside Rust. Their capture and symbolization workflows differ by
  platform.

## Consequences

TorrPlay owns allocator safety, reentrancy, platform mapping readers and
compatibility with pprof consumers. Keep the unsafe code isolated and
verify actual captures with the pinned external reader. Recording adds
synchronous stack unwinding on sampled allocations and a shared table
lookup on frees. Keep it opt-in even in diagnostic builds. Retain the
matching symbols for as long as captures need to be analyzed. The
one-second deadline may reject a capture on a busy host. Retry after
the outstanding work ends.

## Validation before acceptance

Use the [edition matrix](0013-packaging.md#platforms) to select native
checks. Each required cell needs an authenticated capture, resolution
against the matching executable and clean shutdown. A cross-build alone
does not satisfy a native check.

| Platform | Standalone service | Embedded application |
| --- | --- | --- |
| Linux x86_64 and ARM64 | Both architectures | Both architectures |
| Windows MSVC x64 and ARM64 | Both through SCM | Both architectures |
| macOS Intel and Apple Silicon | No service edition | Both slices of the universal binary |
| Android | Experimental x64 emulator and ARM64 build | Profiler excluded from test APK |

The [validation workflow](../../.github/workflows/profiler-validation.yml)
keeps this matrix separate from release packaging. Require a successful
run of the expanded desktop matrix before acceptance.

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

Run Android backend checks as an experiment. These checks cover only the
standalone binary and do not validate the Android app.

Exercise sustained torrent and allocation churn with many distinct stacks
and live allocations. Drive the collector beyond each configured limit.
Verify that retained tracking state, peak capture memory, and encoded
report size stay within their bounds, and that an over-limit capture
reports dropped samples or truncation, or returns a limit error. Use at least
32 distinct live allocation stacks while other allocations continue.
Count distinct sequences of frame addresses in the exported pprof file.
Run a separate 32-cycle replay against one instrumented server. In each
cycle create a torrent from a local fixture, stream and compare a 4 MiB
range, capture a bundle, delete the torrent and verify its absence.
Check the launched PID and a stable run ID throughout.
Check a deep stack with no table drops and a saturated table separately.
For the heap budget, count cumulative Rust allocation requests without
subtracting frees on an isolated test thread. This overestimates peak
live bytes for the measured path. Exercise a full tracker and mapping
table, including maximum-length paths, successful ZIP generation and
explicit overflow. Verify the exported sample count against live occupancy
and test collisions while other buckets are empty. For glibc, compare
arena totals with the sum of per-heap `malloc_info` system sizes while
multiple allocating threads hold their blocks at a barrier. Check null
allocator data on other platforms and when the symbol is unavailable.

Verify that shutdown completes within its bound and the encoder exits when
shutdown begins during capture. With an injected stalled OS observation,
verify that the request times out, releases the capture slot, and leaves
no report to finish during shutdown.

Verify that profiling requires explicit startup configuration in the
Windows service and embedded desktop server. Launch each desktop build
with both profiler settings removed and verify that the default port is
closed at readiness before testing a separate configured launch.
Test that the dedicated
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

Run four matched trials of the same local-seeder playback trace with
stock, compiled but disabled, sampling without capture, and sampling
with capture. Rotate control order across trials. Compare disabled with
stock, sampling with disabled and capture with sampling. Collect startup,
full-cache and post-playback measurements. Use the successful full-cache capture
request's duration to set the three control timers in that trial.
Start capture and control windows with a full resident cache and an
active reader. Compare playback behavior and piece waits completed
between the scrapes bracketing each window. Record both the operation
duration and the estimated interval between scrapes. Verify that each
bundle contains live heap stacks, cache accounting, and process memory
measurements for the profiled process. Match each bundle's process ID to
the child PID recorded by the benchmark harness.

Require successful shutdown, exact byte counts and no request failures.
Investigate any additional stall, or a median increase over the preceding
mode of more than 50 ms for first byte or seek, 25% for CPU time or
8 MiB for peak RSS. Repeat on an idle host before accepting a regression.
These are review thresholds for this short diagnostic workload. Keep
per-trial reports and record a rationale for any exception. Avoid making
shared-runner timing a release gate.

Use the synthetic mapping probe to check that heap and OS measurements
reflect their respective sources. Review native results and capture
overhead before accepting the proposal.

[pprof]: https://github.com/google/pprof/blob/main/proto/profile.proto
