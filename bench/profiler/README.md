<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

# Heap profiler spikes

This standalone workspace tests the candidates in
[ADR 19](../../docs/adr/0019-heap-profiling.md). It uses the repository's
Rust toolchain and leaves the application and desktop dependencies out
of the experiment.

## Run the probes

From the repository root, run each variant with a fresh output directory.
On Unix the probe, playback harness and `--profiler-bundles` create
owner-only output directories (mode `0700`). On Windows choose a fresh
path inside a private directory. Keep the reports and symbols private.

```text
cargo run --locked --release --manifest-path bench/profiler/Cargo.toml --target-dir target/profiler -- /tmp/torrplay-stock
cargo run --locked --release --manifest-path bench/profiler/Cargo.toml --target-dir target/profiler --features pprof -- /tmp/torrplay-pprof
cargo run --locked --release --manifest-path bench/profiler/Cargo.toml --target-dir target/profiler --features heapscope -- /tmp/torrplay-heapscope
```

Keep the matching executable and debug symbols before building another
variant. On MSVC keep its matching PDB. Use the same release profile for
each variant. Compare several runs on an idle host and alternate which
variant goes first. Both collectors wrap the system allocator and use a
64 KiB sampling interval. The timer at the end measures wall time for
200,000 short-lived allocations across four threads.

To measure the overhead of shipping a collector with recording disabled,
run the same profiler executable again in a fresh process. Set
`PPROF_ALLOC_SAMPLE_RATE=0` for pprof-alloc or
`TORRPLAY_SPIKE_HEAPSCOPE_DISABLED=1` for heapscope. Both disabled modes
still use the allocator wrapper compiled into that executable. Compare
against the stock variant and the same executable with recording enabled.
Check that disabled and stock runs produce no heap report. On Linux,
measure initial RSS from `baseline.smaps-rollup` and compare executable
sizes after stripping debug symbols from copies of each binary.

The probe takes five captures in one process:

| Capture | Anonymous mapping | Rust heap allocation |
| --- | --- | --- |
| `baseline` | Absent | Absent |
| `mapped` | 64 MiB, touched | Absent |
| `live` | Held | 64 MiB, touched |
| `freed` | Held | Freed |
| `unmapped` | Released | Freed |

On Linux each capture also saves `smaps_rollup` before generating the
heap profile. Compare its `Rss` field across phases. The mapping should
raise RSS without introducing the known heap allocation. Use a native
process memory tool alongside the harness on macOS, Windows, and Android
when measuring the footprint of the TorrPlay workload.

## Check the allocation stacks

For pprof, inspect `inuse_space`, which measures estimated live bytes.
The known stack should account for about 64 MiB in `live` and zero in
`freed`. Provide the matching binary when pprof needs local symbols.

```text
pprof -top -sample_index=inuse_space -focus=known_allocation -unit=bytes /tmp/torrplay-pprof/live.pb.gz
pprof -top -sample_index=inuse_space -focus=known_allocation -unit=bytes /tmp/torrplay-pprof/freed.pb.gz
```

For heapscope, `eb` in the DHAT JSON is the number of bytes live when the
snapshot was taken. The program point for the known allocation should
show 67,108,864 bytes in `live.json` and zero in `freed.json`. Resolve
frame IDs in `pps[].fs` through `ftbl`. If the Linux output contains
unresolved frames, use the executable-relative offset printed in the
frame, subtract one for the return address, and resolve the resulting
address with `addr2line -i -C -f -e <matching-executable> <address>`.
Confirm the stack includes `known_allocation` in `src/main.rs`.

## Initial results

Three optimized runs of each variant on Linux ARM64 (Debian, Rust 1.99.1)
showed 64 MiB on the known Rust stack while the allocation was held and
zero after it was freed. This includes offline symbol resolution for
heapscope. The anonymous mapping raised RSS by about 64 MiB without
appearing as that heap allocation.

| Variant | Live snapshot time | Allocation workload | RSS above baseline after both releases |
| --- | --- | --- | --- |
| Stock allocator | — | 6.7–8.8 ms | 72 KiB |
| pprof-alloc 0.6.0 | 57–149 ms | 16.8–30.3 ms | About 48 MiB |
| heapscope 0.3.0 | 95–215 µs | 15.3–22.1 ms | 336–340 KiB |

These short runs measure the probe, including profile generation where
enabled. The pprof-alloc build's extra residency and capture time warrant
investigation before using it to explain a production RSS discrepancy.

Both collectors passed `cargo check` for Linux x64, Intel and Apple Silicon
macOS, and Windows MSVC x64 and ARM64. On Android ARM64, pprof-alloc passed
and heapscope stopped at its unsupported-platform check. Native capture
and symbol resolution were exercised only on Linux ARM64.

## Cost with recording disabled

A follow-up on Linux ARM64 used 16 fresh processes per mode in shuffled
order, with the same optimized build options for all variants. The table
reports medians for the four-thread allocation workload and baseline RSS.
Size deltas are from stripped copies of the standalone probe executables.
Active and disabled runs use the same executable for each collector.

| Mode | Allocation workload | Baseline RSS | Stripped size increase |
| --- | ---: | ---: | ---: |
| Stock | 1.280 ms | 1,680 KiB | — |
| pprof-alloc disabled | 1.255 ms | 1,960 KiB | 451 KiB |
| heapscope disabled | 1.315 ms | 2,072 KiB | 636 KiB |
| pprof-alloc active | 4.995 ms | 2,284 KiB | 451 KiB |
| heapscope active | 22.850 ms | 2,384 KiB | 636 KiB |

The disabled allocation times were close to stock in this short probe.
They do not measure application-level performance or establish a bound
across platforms. The executable size deltas also describe this probe,
since the application may already link some of the same dependencies.

## Fixed-storage collector probe

The published pprof-alloc wrapper does not expose bounds for both live
allocation tracking and report generation. Build the probe with
`--features bounded` to exercise TorrPlay's in-tree system allocator
wrapper with fixed tracking and report budgets. Set
`TORRPLAY_SPIKE_BOUNDED_DISABLED=1` to run the same executable without
tracking, or `TORRPLAY_SPIKE_BOUNDED_STRESS=1` to hold 8,192 allocations
of 64 KiB each (512 MiB) across four threads and take an over-limit
snapshot.
The stress probe also captures a deep stack before saturation, then uses
different recursive call paths and keeps allocating during capture.
The `bounded` feature alone writes text profiles. For pprof verification,
build with `--features bounded-pprof` as shown in
[Standard pprof export](#standard-pprof-export).
The verifier reads the exported pprof file with `-raw -symbolize=none`,
requires 95% to 100% occupancy by the stress allocations and at least
32 distinct address sequences, and checks the separate drop and possible
truncation counts.

The collector allocates 4,096 fixed tracking slots across 256 buckets.
Each slot records up to 16 instruction addresses. A full bucket drops
new samples and increments the count reported in subsequent snapshots.
The count is cumulative. Each thread samples at a byte interval, so
the report contains bytes of the observed live samples. It does not
estimate the full heap.

Capture copies the fixed table and encodes it into a 1,280 KiB text buffer.
Overflow returns an error before the report is written. On a 64-bit
target the table and its reusable snapshot buffer each use about 576 KiB
while sampling is enabled.
Linux captures include process mappings in a separate file capped at
128 KiB. Profiles are plain text with raw instruction addresses, which
can be resolved offline using the mapping and the matching binary. On
Windows and macOS, use the pprof export below to obtain load mappings.

Check the known 64 MiB allocation before and after free. In the stress
report, expect a positive drop count and up to 4,096 live samples.
Allocations continue during capture, so drop counts can vary.

Native stack capture and offline symbolization passed for the probe on
Windows ARM64 and on the Android x64 emulator. Android ARM64 runtime
validation remains part of the Android experiment. The probe tests the
same bounded collector used by the server's `heap-profiling` feature.
Platform unwinder overhead and release-build performance remain part of
ADR 19's acceptance checks.

The dedicated [profiler validation workflow](../../.github/workflows/profiler-validation.yml)
runs on manual dispatch and on pushes to `feat/heap-profiling` that
change files matching the workflow's path filters. It exercises profiling
through Windows SCM on x64 and ARM64. On manual runs, the Apple Silicon
job archives the signed desktop binary and its dSYM, removes the build
directory and tests the extracted executable. It resolves live frames
with the extracted symbols after matching both UUIDs to the capture.
Desktop jobs also launch both Linux and Windows architectures, verify
application frames and close the application.
Desktop checks first start without either profiler setting and verify
that port 8643 remains closed at readiness. The
Linux jobs also exercise the standalone listener. The experimental Android
job runs the standalone backend on an x64 emulator and builds the ARM64
backend and probe.
The Android probe runs outside the APK. The integrated checks confirm the
bundle timestamp and resolve live stacks against the profiled build.
The ARM64 macOS and Linux jobs also run the listener unit tests,
including stalled HTTP delivery during shutdown. The Linux playback job
compares the stock headless server with the profiler build running with
collection disabled. Each of four trials includes sampling
without capture and a separate run with captures at startup, at full
cache during playback and after playback. Each trial runs its capture
first to calibrate all three controls and reverses the order of controls
on alternate trials. The reports include histogram deltas
by outcome for piece waits that complete between scrapes before and after
each replay, successful full-cache capture request, and no-capture
control. The full-cache capture and all three controls start with a full
resident cache and an active reader. Each control uses the
successful request's elapsed time as its timer. The report lists the
operation duration and the estimated interval between scrapes separately.
Review individual stall counts as well as median durations.

## Standard pprof export

Build the fixed-storage probe with `--features bounded-pprof` to write
gzip-compressed pprof profiles alongside the text reports. The sample
types represent observed live objects and bytes. They do not estimate
unsampled allocations. A profile comment shows the cumulative number of
dropped samples. Profiles include executable load mappings and
available module IDs on Linux, Android, macOS, and Windows.

The profiler crate's all-feature tests meter cumulative heap allocations
for a full snapshot, native observations, synthetic mappings, pprof
encoding and ZIP bundling. Ignoring frees gives an upper bound on peak
live bytes in each measured case. The [ADR](../../docs/adr/0019-heap-profiling.md#collection-and-resource-limits)
defines the 16 MiB budget and exclusions.

The encoder bounds the protobuf buffer at 3,200 KiB and the compressed
buffer at 3,328 KiB. It stores at most 65,536 frame addresses and 128
executable mappings. It checks cancellation and the capture deadline
during encoding and compression. A skipped or failed encoding produces
no pprof file. The compressor uses its own scratch storage separately
from those buffers.

```bash
TORRPLAY_SPIKE_BOUNDED_STRESS=1 cargo run --locked --release \
  --manifest-path bench/profiler/Cargo.toml --target-dir target/profiler \
  --features bounded-pprof -- /tmp/torrplay-bounded-pprof
python3 bench/profiler/verify_pprof.py /tmp/torrplay-bounded-pprof \
  target/profiler/release/torrplay-profiler-spike "$(command -v pprof)"
```

## Replay playback on Linux

Run the same local-seeder replay as CI, including on Armbian. From the
repository root, choose a new output directory and make `pprof`
available on `PATH` or set `PPROF_BINARY` to its path.

```bash
CARGO_PROFILE_RELEASE_DEBUG=1 python3 bench/profiler/playback.py /tmp/torrplay-profiler-playback
```

The harness builds release binaries with the stock configuration and
with `heap-profiling`. It starts fresh servers with disposable data
directories and writes per-trial timing reports and three bundles per
capture run under `active-bundles/<trial>/`. Each bundle must match
`server.process_id` in its trial report. After the timed trials, a fresh
instrumented server stays up for 32 create, stream, capture and delete
cycles. Each cycle compares a different 4 MiB range to the fixture and
checks that deletion returns the torrent to HTTP 404. The harness
writes the capture metadata to `churn.json` and verifies the process
and run identifiers across all cycles. Keep the matching binary under
`source/target/release/torrplay-profiler` for offline symbolization.
For captures from an existing service, see
[heap profiling in the observability guide](../../docs/observability.md#heap-profiling).
