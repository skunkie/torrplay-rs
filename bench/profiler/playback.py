# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Build and replay a small local-seeder trace with identical release options."""

import json
import re
import secrets
import os
from pathlib import Path
import shutil
import socket
from statistics import median
import subprocess
import sys
import tempfile
import time
import zipfile

import churn
from check_listener import snapshot_millis, symbolize


def run(*args, **kwargs):
    subprocess.run(args, check=True, **kwargs)


def replace_once(path, old, new):
    text = path.read_text()
    if text.count(old) != 1:
        raise ValueError(f"expected one match in {path}: {old}")
    path.write_text(text.replace(old, new, 1))


def build(source, repo):
    source.mkdir(mode=0o700)
    files = subprocess.check_output(
        ["git", "ls-files", "--cached", "--others", "--exclude-standard", "-z"], cwd=repo
    )
    for entry in files.rstrip(b"\0").split(b"\0"):
        path = Path(os.fsdecode(entry))
        original = repo / path
        if original.is_file() or original.is_symlink():
            (source / path).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(original, source / path, follow_symlinks=False)
    catalog = source / "crates/torrplay-fixtures/src/catalog.rs"
    replace_once(catalog, "101, 2 * MIB, 2 * GIB", "101, 2 * MIB, 128 * MIB")
    replace_once(catalog, '(format!("episode-{n}.mkv"), 512 * MIB)', '(format!("episode-{n}.mkv"), 8 * MIB)')
    flags = ("cargo", "build", "--locked", "--release", "--no-default-features",
             "-p", "torrplay", "-p", "torrplay-bench")
    release = source / "target/release"
    run(*flags, cwd=source)
    shutil.copy2(release / "torrplay", release / "torrplay-stock")
    run(*flags, "--features", "torrplay/heap-profiling", cwd=source)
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
    config = dict(t_ms=0, event="configure", cache_capacity_bytes=8 * 1024**2)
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
            churn.run(release / "torrplay-profiler", fixtures, output)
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
    env.pop("TORRPLAY_PROFILER_TOKEN_FILE", None)
    env.pop("TORRPLAY_PROFILER_PORT", None)
    summaries = {}
    piece_waits = {}
    windows = {}
    (output / "active-bundles").mkdir(mode=0o700)
    for trial in range(1, 5):
        with tempfile.TemporaryDirectory(prefix="torrplay-profiler-token-") as private:
            token = Path(private) / "token"
            with os.fdopen(os.open(token, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "w") as file:
                file.write(secrets.token_hex(32) + "\n")
            capture_ns = None
            controls = ("stock", "disabled", "sampling")
            for mode in ("active", *(controls if trial % 2 else reversed(controls))):
                instrumented = mode in ("active", "sampling")
                environment = env.copy()
                if instrumented:
                    environment.update(TORRPLAY_PROFILER_TOKEN_FILE=str(token),
                                       TORRPLAY_PROFILER_PORT=str(free_port()))
                binary = release / ("torrplay-stock" if mode == "stock" else "torrplay-profiler")
                report = output / f"{mode}-{trial}.json"
                waits = output / f"{mode}-{trial}-piece-waits.json"
                bundles = output / "active-bundles" / str(trial)
                options = (("--profiler-bundles", bundles) if mode == "active" else
                           ("--control-window-ns", str(capture_ns)))
                run(bench, "run", "--trace", trace, "--dir", fixtures,
                    "--torrplay", binary, "--out", report, "--piece-waits", waits,
                    "--label", f"collector={mode}", *options, env=environment, timeout=90)
                data = json.loads(report.read_text())
                record = data["run"]
                assert data["server"]["exit_success"] and len(record["requests"]) == 2, report
                assert all(request["body_bytes"] == 8 * 1024**2 and request["error"] is None
                           for request in record["requests"]), report
                summaries.setdefault(mode, []).append(record)
                measurement = json.loads(waits.read_text())
                piece_waits.setdefault(mode, []).append(measurement["playback"])
                if mode == "active":
                    verify_bundles(bundles, binary, data["server"]["process_id"])
                    window = measurement["full_cache_capture"]
                    capture_ns = window["elapsed_ns"]
                else:
                    window = measurement["full_cache_control"]
                    assert window["elapsed_ns"] >= capture_ns, waits
                windows.setdefault(mode, []).append(window)
    for mode, runs in summaries.items():
        rss = median(run["summary"]["peak_rss_bytes"] for run in runs)
        cpu = median(run["summary"]["user_seconds"] + run["summary"]["system_seconds"] for run in runs)
        first_byte, seek = [
            median(run["requests"][index]["time_to_first_byte_ms"] for run in runs)
            for index in (0, 1)
        ]
        stalls = median(sum(stall["duration_ms"] for request in run["requests"]
                            for stall in request["stalls"]) for run in runs)
        print(f"{mode}: median peak RSS {rss / 1024:.0f} KiB, median CPU {cpu:.3f} s, "
              f"median first byte {first_byte:.2f} ms, median seek {seek:.2f} ms, "
              f"median playback stalls {stalls:.2f} ms")
        counts = [sum(len(request["stalls"]) for request in run["requests"]) for run in runs]
        print(f"{mode}: playback stall counts by trial {counts}")
        print_piece_waits(f"{mode} playback", piece_waits[mode])
    for mode, measurements in windows.items():
        kind = "capture" if mode == "active" else "control"
        print_window(f"{mode} full-cache {kind}", measurements)


def print_window(label, measurements):
    elapsed_ms = ", ".join(f"{window['elapsed_ns'] / 1_000_000:.3f}"
                           for window in measurements)
    scrape_ms = ", ".join(f"{window['scrape_interval_estimate_ns'] / 1_000_000:.3f}"
                          for window in measurements)
    print(f"{label} operation durations (ms): {elapsed_ms}")
    print(f"{label} estimated intervals between histogram scrapes (ms): {scrape_ms}")
    print_piece_waits(label, [window["waits"] for window in measurements])


def print_piece_waits(label, measurements):
    for outcome in ("ready", "timed_out", "canceled"):
        count = median(run[outcome]["count"] for run in measurements)
        seconds = median(run[outcome]["sum_seconds"] for run in measurements)
        print(f"{label}, piece waits completed with outcome {outcome}: median count {count:g}, "
              f"median total wait {seconds * 1000:.2f} ms")


def verify_bundles(directory, binary, expected_pid):
    pprof = os.environ.get("PPROF_BINARY") or shutil.which("pprof")
    assert pprof, "pprof is required to validate active playback profiles"
    runs = set()
    for phase in ("startup", "full-cache", "post-playback"):
        with zipfile.ZipFile(directory / f"{phase}.zip") as bundle:
            assert set(bundle.namelist()) == {"heap.pb.gz", "metadata.json"}, phase
            metadata = json.loads(bundle.read("metadata.json"))
            heap = bundle.read("heap.pb.gz")
        assert metadata["build_id"], phase
        assert metadata["process_id"] == expected_pid, f"{phase} bundle came from another process"
        assert snapshot_millis(heap) == metadata["captured_unix_ms"], phase
        assert metadata["os_memory"]["rss_bytes"] > 0, phase
        cache = metadata["cache"]
        assert cache["usage_bytes"] == sum(
            cache[field] for field in ("reservation_bytes", "heap_bytes", "mapped_bytes")
        ), phase
        if phase == "full-cache":
            assert cache["reservation_bytes"] == cache["retained_bytes"] == cache["teardown_bytes"] == 0, cache
            assert cache["heap_bytes"] + cache["mapped_bytes"] == cache["capacity_bytes"], cache
        with tempfile.NamedTemporaryFile(suffix=".pb.gz") as profile:
            profile.write(heap)
            profile.flush()
            raw = subprocess.check_output(
                [pprof, "-raw", "-symbolize=none", profile.name], text=True, timeout=15
            )
        assert "sampled_live_space/bytes" in raw, phase
        assert re.search(r"(?m)^\s+[1-9]\d*\s+[1-9]\d*: \d+", raw), phase
        if phase == "full-cache":
            symbolize(heap, metadata["build_id"], binary, metadata["target"], pprof, None)
        runs.add((metadata["process_id"], metadata["run_id"]))
    assert len(runs) == 1, "all bundles must come from the same run"


def main():
    repo = Path(__file__).resolve().parents[2]
    output = Path(sys.argv[1]).resolve()
    output.mkdir(mode=0o700)
    source = Path(sys.argv[2]).resolve() if len(sys.argv) > 2 else output / "source"
    if len(sys.argv) == 2:
        build(source, repo)
    replay(source, output)


if __name__ == "__main__":
    main()
