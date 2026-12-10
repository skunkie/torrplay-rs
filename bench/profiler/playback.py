# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Build and replay a small local-seeder trace with identical release options."""

import json
import os
from pathlib import Path
import shutil
import socket
from statistics import median
import subprocess
import sys
import time


def run(*args, **kwargs):
    subprocess.run(args, check=True, **kwargs)


def replace_once(path, old, new):
    text = path.read_text()
    if text.count(old) != 1:
        raise ValueError(f"expected one match in {path}: {old}")
    path.write_text(text.replace(old, new, 1))


def build(source, repo):
    source.mkdir()
    with subprocess.Popen(["git", "archive", "HEAD"], cwd=repo, stdout=subprocess.PIPE) as git:
        run("tar", "-x", "-C", source, stdin=git.stdout)
        if git.wait():
            raise RuntimeError("git archive failed")
    server = source / "crates/torrplay"
    shutil.copyfile(repo / "bench/profiler/src/bounded.rs", server / "src/bounded_probe.rs")
    replace_once(server / "Cargo.toml", "[features]", '[features]\nprofiler-probe = ["dep:backtrace"]')
    replace_once(server / "Cargo.toml", "[dependencies]", '[dependencies]\nbacktrace = { version = "=0.3.77", optional = true }')
    replace_once(server / "src/main.rs", "fn main() -> ExitCode {", """#[cfg(feature = "profiler-probe")]
const SAMPLE_BYTES: usize = 64 * 1024;
#[cfg(feature = "profiler-probe")]
#[allow(dead_code, unsafe_code)]
mod bounded_probe;
#[cfg(feature = "profiler-probe")]
#[global_allocator]
static ALLOCATOR: bounded_probe::Allocator = bounded_probe::Allocator;

fn main() -> ExitCode {
    #[cfg(feature = "profiler-probe")]
    if std::env::var_os("TORRPLAY_SPIKE_BOUNDED_ENABLED").is_some() {
        bounded_probe::start();
    }
""")
    catalog = source / "crates/torrplay-fixtures/src/catalog.rs"
    replace_once(catalog, "101, 2 * MIB, 2 * GIB", "101, 2 * MIB, 128 * MIB")
    replace_once(catalog, '(format!("episode-{n}.mkv"), 512 * MIB)', '(format!("episode-{n}.mkv"), 8 * MIB)')
    flags = ("cargo", "build", "--release", "--no-default-features",
             "-p", "torrplay", "-p", "torrplay-bench")
    release = source / "target/release"
    run(*flags, cwd=source)
    shutil.copy2(release / "torrplay", release / "torrplay-stock")
    run(*flags, "--locked", "--features", "torrplay/profiler-probe", cwd=source)
    shutil.copy2(release / "torrplay", release / "torrplay-profiler")


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def replay(source, output):
    release = source / "target/release"
    bench = release / "torrplay-bench"
    fixtures = output / "fixtures"
    trace = output / "profiler-playback.jsonl"
    config = dict(t_ms=0, event="configure", cache_capacity_bytes=32 * 1024**2)
    request = dict(t_ms=0, event="request", reader="r1", fixture="bench-video",
                   file="bench-video.mkv", source="upload", range_start=0,
                   consume_bytes=8 * 1024**2, consume_rate_bytes_per_second=4 * 1024**2)
    seek = request | dict(t_ms=2200, range_start=96 * 1024**2)
    del seek["source"]
    trace.write_text("".join(f"{json.dumps(event)}\n" for event in (config, request, seek)))
    tracker_port, peer_port = free_port(), free_port()
    while peer_port == tracker_port:
        peer_port = free_port()
    announce = f"http://127.0.0.1:{tracker_port}/announce"
    run(bench, "fixtures", "--dir", fixtures, "--tracker", announce, timeout=120)
    tracker = subprocess.Popen([bench, "tracker", "--listen", f"127.0.0.1:{tracker_port}",
                                "--peer", f"127.0.0.1:{peer_port}"])
    try:
        seeder = subprocess.Popen([bench, "seed", "--dir", fixtures, "--listen", f"127.0.0.1:{peer_port}"])
        try:
            wait_until_listening(tracker, tracker_port)
            wait_until_listening(seeder, peer_port)
            compare(bench, release, fixtures, trace, output)
        finally:
            stop(seeder)
    finally:
        stop(tracker)


def wait_until_listening(process, port):
    for _ in range(100):
        if process.poll() is not None:
            raise RuntimeError(f"fixture process exited: {process.returncode}")
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                return
        except OSError:
            time.sleep(0.1)
    raise TimeoutError(f"fixture is not listening on port {port}")


def compare(bench, release, fixtures, trace, output):
    env = os.environ.copy()
    env.pop("TORRPLAY_SPIKE_BOUNDED_ENABLED", None)
    summaries = {}
    for trial in range(4):
        modes = ("stock", "profiler") if trial % 2 == 0 else ("profiler", "stock")
        for mode in modes:
            report = output / f"{mode}-{trial + 1}.json"
            run(bench, "run", "--trace", trace, "--dir", fixtures,
                "--torrplay", release / f"torrplay-{mode}", "--out", report,
                "--label", f"collector={mode}", env=env, timeout=90)
            data = json.loads(report.read_text())
            record = data["run"]
            assert data["server"]["exit_success"] and len(record["requests"]) == 2, report
            assert all(request["body_bytes"] == 8 * 1024**2 and request["error"] is None
                       for request in record["requests"]), report
            summaries.setdefault(mode, []).append(record)
    for mode, runs in summaries.items():
        rss = median(run["summary"]["peak_rss_bytes"] for run in runs)
        cpu = median(run["summary"]["user_seconds"] + run["summary"]["system_seconds"] for run in runs)
        first_byte, seek = [
            median(run["requests"][index]["time_to_first_byte_ms"] for run in runs)
            for index in (0, 1)
        ]
        print(f"{mode}: median peak RSS {rss / 1024:.0f} KiB, median CPU {cpu:.3f} s, "
              f"median first byte {first_byte:.2f} ms, median seek {seek:.2f} ms")


def main():
    repo = Path(__file__).resolve().parents[2]
    output = Path(sys.argv[1]).resolve()
    output.mkdir()
    source = Path(sys.argv[2]).resolve() if len(sys.argv) > 2 else output / "source"
    if len(sys.argv) == 2:
        build(source, repo)
    replay(source, output)


if __name__ == "__main__":
    main()
