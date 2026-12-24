<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

# Idle memory torrents on Linux ARM64

[ADR 22](../../docs/adr/0022-idle-persisted-torrents.md) considers when
to release a saved torrent's engine registration. This spike exercises
existing engine operations directly. It changes no server code.

The separate [HTTP benchmark matrix](linux-idle-torrents-matrix.zip)
contains the release comparison against `5c90844f`, including the source
snapshot, scripts, raw runs and `results.md`. It predates the final
configuration admission fix and its regression tests.

## Playback with one local seed per torrent

Each cell below gives a median over four fresh processes. RSS and glibc
allocation estimates are absolute MiB for the engine test process at idle.
The seed ran separately. Each eager process connected to every torrent
at startup and read four to completion. Lazy startup skipped both steps,
so compare it as an untouched library. It cannot show memory reclaimed
after previous use.

| Torrents | Idle policy | RSS MiB | Allocated MiB | Connected peers | Transition ms |
| ---: | --- | ---: | ---: | ---: | ---: |
| 10 | Active | 17.71 | 5.51 | 6 | — |
| 10 | Pause and drain | 17.72 | 0.84 | 0 | 1.49 |
| 10 | Unregister | 17.76 | 0.78 | 0 | 0.97 |
| 10 | Lazy startup | 8.90 | 0.52 | 0 | — |
| 50 | Active | 21.81 | 10.17 | 46 | — |
| 50 | Pause and drain | 21.68 | 1.35 | 0 | 6.86 |
| 50 | Unregister | 21.88 | 0.99 | 0 | 4.49 |
| 50 | Lazy startup | 9.00 | 0.62 | 0 | — |
| 100 | Active | 27.40 | 15.99 | 96 | — |
| 100 | Pause and drain | 26.74 | 1.96 | 0 | 13.54 |
| 100 | Unregister | 26.62 | 1.15 | 0 | 7.79 |
| 100 | Lazy startup | 9.13 | 0.75 | 0 | — |

Active processes held 4 MiB of cache at idle. Pause and removal each
left a median 64 KiB charged globally. Lazy startup used zero. At 100
torrents the eager active group spent a median 32.3 ms adding torrents.
Lazy startup avoided the adds and all 100 initial TCP connections.
Inspection, database work and HTTP readiness were outside this measurement.

### Cost of the next read

Time starts before activation and ends at the first byte from an engine
reader. Each cell pools 32 reads across four processes. Values are median
and nearest-rank p90 in milliseconds. The active group includes four cache
hits and four previously unplayed torrents with a connected seed per run.
All other groups had to connect and download on each read.

| Torrents | Active | Pause and drain | Unregister | Lazy startup |
| ---: | ---: | ---: | ---: | ---: |
| 10 | 0.19 / 1.08 | 44.44 / 48.72 | 44.47 / 48.70 | 44.94 / 48.84 |
| 50 | 0.26 / 1.02 | 44.88 / 49.55 | 44.80 / 48.82 | 44.54 / 48.53 |
| 100 | 0.28 / 1.12 | 44.72 / 49.06 | 45.11 / 87.01 | 44.32 / 47.75 |

At 100 torrents four of 32 reads after removal took 87–94 ms to first
byte, spread across three processes. Adding the registration took under
1 ms in each of those four reads. Pause also had one read over 87 ms at
10 torrents and three at 50. The sample cannot establish the cause or a
stable tail difference. The active group's median first byte for
previously unplayed torrents was 0.67 ms. All 384 measured reads returned
the expected 256 KiB and EOF. No read timed out. There was no continuous
player or stall detector.

At 100 torrents each process served 2 MiB in the measured reads. Median
engine downloads including readahead were 2.74 MiB active, 5.88 MiB
paused, 5.88 MiB removed and 5.90 MiB lazy. Median CPU time over the
reads including validation was 45, 80, 65 and 55 ms respectively at
10 ms tick resolution. The one-second idle interval is too short for
a reliable estimate of background CPU.

## Sensitivity to piece count

A second series used 100 synthetic 8 GiB torrents of 8,192 pieces each,
with no seed and no payload reads. Each torrent describes repetitions of
one generated 1 MiB block. Four fresh processes per policy retained the
original metainfo in memory throughout. Subtracting each process's
pre-registration baseline isolates the additional allocator footprint.
Wake measures a single engine operation, excluding data transfer and
subsequent metadata verification. Medians cover 32 operations per policy.

| Policy | Idle RSS MiB | Additional allocated MiB | Wake ms | Wake p90 ms |
| --- | ---: | ---: | ---: | ---: |
| Active | 51.48 | 25.59 | — | — |
| Pause and drain | 52.26 | 23.14 | 0.014 | 0.036 |
| Unregister | 51.65 | 0.26 | 1.440 | 1.824 |
| Lazy startup | 25.08 | 0.02 | 1.854 | 2.495 |

A paused librqbit torrent keeps its metadata, chunk tracker, storage
and stream state. Unregistering made substantially more memory available
for reuse in this workload. The allocator can retain resident pages
after release. RSS barely changed across the three eager groups. Lazy
startup avoided allocating and touching these pages in the first place.

## Method and limits

- Debian 13 ARM64 VM, six CPUs, Linux 6.12.121+deb13-arm64, glibc 2.41,
  Rust 1.99.1. TorrPlay `5c90844f66c7006d030b047e52c54f4539350f70`,
  librqbit `d3fd8f303f8212b054604a7cd30181c6babbac47`. One release
  binary per series, four Tokio workers per process, 256 MiB cache.
  No manual allocator trimming or changes to the trim worker.
- Rotate policy order each round. Reverse library size order every other
  round. Keep the same isolated loopback seeder running throughout the
  playback series. Use explicit peer addresses, no DHT or trackers.
  For each size generate distinct 1 MiB torrents of 64 pieces each.
  Keep source bytes in every process, including lazy startup.
- Disable idle reader retention. Allow 500 ms after registration, warm
  torrents 1–4 in eager playback runs, then wait 300 ms. Invoke the engine
  operations directly instead of waiting for an application timer. Pause
  calls `pause_for_grace`, removal calls `remove` on memory torrents only.
  Sample after 600 ms and again one second later. Use that last sample for
  the idle tables. Time the transition for the whole library separately.
- Read the first 256 KiB of torrents 5, 1, 6, 2, 7, 3, 8 and 4 in order.
  Resume the paused registration or add the saved source with the same ID
  before reading. Check bytes, EOF, cache accounting and engine shutdown.
  No change to storage or stream code was benchmarked.
- RSS comes from `/proc/self/smaps_rollup`. Allocated bytes approximate
  glibc `mallinfo2().uordblks + hblkhd`, including mapped allocations,
  allocator rounding and some retained memory. They can include pages
  never touched. These counters do not identify live Rust objects.
- The tests bypass HTTP, persistence, timer races and real discovery.
  They cannot establish public swarm reconnect times, long-term RSS
  bounds, or behavior on other operating systems.

[Raw runs, harness and reproduction instructions](linux-idle-torrents-runs.zip)
include all 64 engine trials, the separate seeder log and binary hashes.
