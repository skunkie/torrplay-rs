# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Exercise the real profiler listener over loopback without forwarding its token."""

import argparse
import gzip
import http.client
import io
import json
import os
from pathlib import Path, PureWindowsPath
import re
import secrets
import shlex
import signal
import socket
import subprocess
import tempfile
import time
import zipfile


BUNDLE = "/debug/pprof/bundle"
PROFILE = "/debug/pprof/heap"
MAX_BUNDLE_BYTES = 3337 * 1024


def get(port, path, token=None):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=3)
    try:
        headers = {} if token is None else {"Authorization": f"Bearer {token}"}
        connection.request("GET", path, headers=headers)
        response = connection.getresponse()
        body = response.read(MAX_BUNDLE_BYTES + 1)
        if len(body) > MAX_BUNDLE_BYTES:
            raise ValueError("profiler response exceeds the bundle size limit")
        return response.status, body
    finally:
        connection.close()


def wait_for(port, path, token=None, retry=(503,)):
    deadline = time.monotonic() + 40
    while True:
        try:
            status, body = get(port, path, token)
            if status not in retry:
                return status, body
        except (ConnectionError, TimeoutError):
            pass
        if time.monotonic() >= deadline:
            raise TimeoutError(f"timed out waiting for {path} on loopback port {port}")
        time.sleep(0.1)


def snapshot_millis(heap, sampling=None):
    def varint(data, offset):
        value = 0
        for shift in range(0, 70, 7):
            byte = data[offset]
            offset += 1
            value |= (byte & 127) << shift
            if byte < 128:
                return value, offset
        raise ValueError("invalid pprof varint")

    data = gzip.decompress(heap)
    samples = 0
    timestamp = None
    offset = 0
    while offset < len(data):
        key, offset = varint(data, offset)
        field, wire = divmod(key, 8)
        if wire == 0:
            value, offset = varint(data, offset)
            if field == 9:
                timestamp = value
        elif wire == 2:
            if field == 2:
                samples += 1
            length, offset = varint(data, offset)
            offset += length
        else:
            raise ValueError(f"unexpected pprof wire type {wire}")
    if not timestamp or offset != len(data):
        raise ValueError("missing snapshot time or truncated profile")
    if sampling is not None:
        assert sampling["live_samples"] == samples, "pprof sample count differs from occupancy"
    return timestamp // 1_000_000


def verify_diagnostics(metadata, heap):
    sampling = metadata["sampling"]
    assert sampling["capacity"] == 4096
    assert 0 <= sampling["possibly_truncated_live_stacks"] <= sampling["live_samples"] <= sampling["capacity"]
    assert sampling["dropped_since_startup"] >= 0
    assert len(heap) <= 3328 * 1024
    assert snapshot_millis(heap, sampling) == metadata["captured_unix_ms"]
    allocator = metadata["allocator"]
    if not metadata["target"].endswith("-linux-gnu"):
        assert allocator is None
    elif allocator is None:
        # Local GNU/Linux runners with glibc 2.33+ must report counters.
        import ctypes
        assert not hasattr(ctypes.CDLL(None), "mallinfo2"), "missing glibc counters"
    else:
        assert allocator["source"] == "glibc_mallinfo2"
        for key in ("arena_bytes", "arena_in_use_bytes", "arena_free_bytes",
                    "mmap_bytes", "mmap_count", "main_arena_top_bytes"):
            assert type(allocator[key]) is int and allocator[key] >= 0, key
        assert allocator["arena_bytes"] == allocator["arena_in_use_bytes"] + allocator["arena_free_bytes"]
        assert allocator["main_arena_top_bytes"] <= allocator["arena_free_bytes"]


def verify_bundle(body, target, memory):
    with zipfile.ZipFile(io.BytesIO(body)) as bundle:
        assert set(bundle.namelist()) == {"heap.pb.gz", "metadata.json"}
        metadata = json.loads(bundle.read("metadata.json"))
        heap = bundle.read("heap.pb.gz")
        verify_diagnostics(metadata, heap)
    assert metadata["target"] == target, metadata["target"]
    assert metadata["os_memory"][memory] > 0, metadata["os_memory"]
    assert metadata["cache"]["capacity_bytes"] > 0
    assert metadata["process_id"] > 0
    assert metadata["build_id"]
    return metadata, heap


def app_frames(raw, name, build_id):
    stacks = set()
    for row in re.findall(r"(?m)^\s*\d+\s+\d+:\s*([0-9 ]+)$", raw):
        stacks.update(row.split())
    mapping = re.compile(
        r"(?m)^(\d+): (0x[0-9a-f]+)/(0x[0-9a-f]+)/(0x[0-9a-f]+) (.+) ([0-9a-f]{8,}) *$"
    )
    for index, start, end, offset, module, identity in mapping.findall(raw):
        if PureWindowsPath(module).name.casefold() != name.casefold() or identity != build_id:
            continue
        start, end, offset = (int(value, 16) for value in (start, end, offset))
        frames = {
            int(address, 16)
            for loc, address, image in re.findall(r"(?m)^[ \t]*(\d+): (0x[0-9a-f]+) M=(\d+)", raw)
            if loc in stacks and image == index and start <= int(address, 16) < end
        }
        if frames:
            return start, offset, sorted(frames)
    raise AssertionError("no sampled stack refers to the application mapping and build ID")


def symbolize(heap, build_id, binary, target, pprof, symbolizer):
    with tempfile.TemporaryDirectory(prefix="torrplay-heap-") as temporary:
        profile = Path(temporary) / "heap.pb.gz"
        profile.write_bytes(heap)
        raw = subprocess.check_output([pprof, "-raw", "-symbolize=none", profile],
                                      text=True, timeout=15)
        base, offset, frames = app_frames(raw, binary.name, build_id)
        if target.endswith("-darwin"):
            arch = "arm64" if target.startswith("aarch64-") else "x86_64"
            uuids = subprocess.check_output(["dwarfdump", "--uuid", binary], text=True, timeout=15)
            architecture_ids = {
                uuid.replace("-", "").lower()
                for uuid, cpu in re.findall(r"UUID: ([0-9A-Fa-f-]+) \(([^)]+)\)", uuids)
                if cpu == arch
            }
            assert offset == 0 and build_id in architecture_ids
            command = [symbolizer, "-arch", arch, "-o", binary, "-l", hex(base),
                       *(hex(address) for address in frames)]
        elif target.endswith("-windows-msvc"):
            assert offset == 0
            command = [symbolizer, "--relative-address", f"--obj={binary}",
                       *(hex(address - base) for address in frames)]
        else:
            notes = subprocess.check_output(["readelf", "-n", binary], text=True, timeout=15)
            assert build_id in re.findall(r"Build ID: ([0-9a-f]+)", notes)
            command = [pprof, "-top", "-symbolize=local", "-nodefraction=0",
                       "-nodecount=0", binary, profile]
        symbols = subprocess.check_output(command, text=True, timeout=30)
        if target.endswith("-darwin"):
            # Count direct TorrPlay paths at the start of an atos frame. In
            # Rust v0, nested paths (N plus a namespace) and generic paths (I)
            # encode the defining crate before their identifiers and arguments.
            application_symbol = re.search(
                r"(?m)^[ \t]*(?:torrplay(?:_desktop|_engine|_profiler)?::"
                r"|_{1,2}RI?(?:N[A-Za-z]I?)+C(?:s[A-Za-z0-9]*_)?"
                r"(?:8torrplay|16torrplay_desktop|15torrplay_engine|17torrplay_profiler)"
                r"(?=(?:s[A-Za-z0-9]*_)?u?[0-9]))",
                symbols,
            )
        else:
            # llvm-symbolizer prints one function per line. pprof -top
            # precedes each function with five accounting columns.
            prefix = r"^[ \t]*" if target.endswith("-windows-msvc") else (
                r"^[ \t]*\S+[ \t]+\S+%[ \t]+\S+%[ \t]+\S+[ \t]+\S+%[ \t]+"
            )
            application_symbol = re.search(
                prefix + r"torrplay(?:_desktop|_engine|_profiler)?::", symbols, re.MULTILINE
            )
        assert application_symbol, symbols


def verify(api, profiler, token_file, target, memory, binary, pprof, symbolizer):
    assert wait_for(api, "/readyz")[0] == 200
    token = token_file.read_text(encoding="ascii").strip()
    for route in (PROFILE, BUNDLE):
        assert get(profiler, route)[0] == 401
        assert get(profiler, route, "z" * 64)[0] == 401
        assert get(api, route, token)[0] == 404
    status, body = wait_for(profiler, BUNDLE, token)
    assert status == 200, status
    metadata, heap = verify_bundle(body, target, memory)
    symbolize(heap, metadata["build_id"], binary, target, pprof, symbolizer)
    status, heap = wait_for(profiler, PROFILE, token)
    assert status == 200, status
    snapshot_millis(heap)
    return metadata["process_id"]


def free_ports():
    with socket.socket() as api, socket.socket() as profiler:
        api.bind(("127.0.0.1", 0))
        profiler.bind(("127.0.0.1", 0))
        return api.getsockname()[1], profiler.getsockname()[1]


def assert_closed(port):
    # Windows can take more than two seconds to refuse a loopback connection.
    # A timeout is inconclusive and must still fail the check.
    timeout = 10 if os.name == "nt" else 2
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=timeout):
            raise AssertionError(f"profiler still listening on loopback port {port}")
    except ConnectionRefusedError:
        pass


def write_token(directory):
    token_file = directory / "profiler-token"
    with os.fdopen(os.open(token_file, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as file:
        file.write(secrets.token_hex(32) + "\n")
    return token_file


def arguments(api, data):
    return ["--listen", f"127.0.0.1:{api}", "--peer-port", "0", "--no-dht",
            "--data-dir", str(data)]


def launch(binary, target, memory, pprof, symbolizer, arch):
    for enabled in (False, True):
        launch_once(binary, target, memory, pprof, symbolizer, arch, enabled)


def launch_once(binary, target, memory, pprof, symbolizer, arch, enabled):
    with tempfile.TemporaryDirectory(prefix="torrplay-profiler-") as temporary:
        directory = Path(temporary)
        api, profiler = free_ports()
        env = os.environ.copy()
        env.pop("TORRPLAY_PROFILER_TOKEN_FILE", None)
        env.pop("TORRPLAY_PROFILER_PORT", None)
        if enabled:
            token = write_token(directory)
            env.update(TORRPLAY_PROFILER_TOKEN_FILE=str(token), TORRPLAY_PROFILER_PORT=str(profiler))
        else:
            profiler = 8643
            assert_closed(profiler)
        command = [*(["arch", f"-{arch}"] if arch else []),
                   str(binary.resolve()), *arguments(api, directory / "data")]
        with subprocess.Popen(command, env=env) as process:
            try:
                if enabled:
                    pid = verify(api, profiler, token, target, memory, binary, pprof, symbolizer)
                    assert pid == process.pid
                else:
                    status, _ = wait_for(api, "/readyz")
                    assert status == 200 and process.poll() is None
                    assert_closed(profiler)
                if os.name == "nt":
                    # SIGTERM kills a Windows GUI process without running its
                    # desktop shutdown path. Close the last window normally.
                    subprocess.run(["pwsh", "-NoProfile", "-Command",
                                    f"if (-not (Get-Process -Id {process.pid}).CloseMainWindow()) "
                                    "{ throw 'No desktop window to close' }"], check=True, timeout=8)
                else:
                    process.send_signal(signal.SIGTERM)
                assert process.wait(timeout=8) == 0
                assert_closed(profiler)
            finally:
                if process.poll() is None:
                    process.kill()


def windows_archive(directory, target, memory, pprof, symbolizer):
    binary = directory.resolve() / "torrplay.exe"
    api, profiler = free_ports()
    with tempfile.TemporaryDirectory(prefix="archive-check-") as temporary:
        root = Path(temporary)
        # Only the archived launcher may provision the credential.
        env = dict(os.environ, TEMP=temporary, TMP=temporary, TORRPLAY_PROFILER_PORT=str(profiler))
        env.pop("TORRPLAY_PROFILER_TOKEN_FILE", None)
        command = ["pwsh", "-NoProfile", "-File", str(directory / "start.ps1"),
                   *arguments(api, root / "data")]
        with subprocess.Popen(command, env=env) as launcher:
            try:
                status, _ = wait_for(api, "/readyz")
                assert status == 200 and launcher.poll() is None
                tokens = list(root.glob("torrplay-profiler-*"))
                assert len(tokens) == 1, "expected a single launcher token"
                token = tokens[0]
                pid = verify(api, profiler, token, target, memory, binary, pprof, symbolizer)
                # Stop only the verified child. The launcher must observe its
                # exit and remove the token itself. SCM tests cover graceful stop.
                subprocess.run(["pwsh", "-NoProfile", "-Command", """
                    $ErrorActionPreference = 'Stop'
                    $child = Get-CimInstance Win32_Process -Filter "ProcessId = $env:CAPTURE_PID"
                    if ($child.ParentProcessId -ne [int]$env:LAUNCHER_PID -or
                        $child.ExecutablePath -ne $env:ARCHIVE_BINARY) {
                        throw 'Capture did not come from the archived server'
                    }
                    Stop-Process -Id $child.ProcessId -Force
                """], env=dict(os.environ, CAPTURE_PID=str(pid), LAUNCHER_PID=str(launcher.pid),
                               ARCHIVE_BINARY=str(binary)), check=True, timeout=15)
                launcher.wait(timeout=15)
                assert not token.exists(), "launcher left the token behind"
                assert_closed(profiler)
                assert_closed(api)
            finally:
                if launcher.poll() is None:
                    try:
                        subprocess.run(["taskkill", "/PID", str(launcher.pid), "/T", "/F"],
                                       check=True, timeout=15)
                    finally:
                        if launcher.poll() is None:
                            launcher.kill()


def adb(*args, **kwargs):
    return subprocess.run(["adb", *args], check=True, timeout=15, **kwargs)


def android(binary, target, memory, pprof):
    with tempfile.TemporaryDirectory(prefix="torrplay-profiler-") as temporary:
        token = write_token(Path(temporary))
        remote = adb("shell", "mktemp -d /data/local/tmp/torrplay-profiler.XXXXXX",
                     text=True, capture_output=True).stdout.strip()
        ports = []
        try:
            adb("push", str(binary), f"{remote}/torrplay")
            adb("push", str(token), f"{remote}/profiler-token")
            adb("shell", f"chmod 700 {shlex.quote(remote + '/torrplay')} && "
                f"chmod 600 {shlex.quote(remote + '/profiler-token')}")
            for port in (18642, 18643):
                forwarded = adb("forward", "tcp:0", f"tcp:{port}",
                                text=True, capture_output=True).stdout.strip()
                ports.append(int(forwarded))
            command = [f"TORRPLAY_PROFILER_TOKEN_FILE={remote}/profiler-token",
                       "TORRPLAY_PROFILER_PORT=18643", f"{remote}/torrplay",
                       *arguments(18642, f"{remote}/data")]
            # Record the PID before exec so startup failures can still be cleaned up.
            shell = f"echo $$ > {shlex.quote(remote + '/pid')} && exec env {shlex.join(command)}"
            with subprocess.Popen(["adb", "shell", shell]) as process:
                try:
                    pid = verify(*ports, token, target, memory, binary, pprof, None)
                    adb("shell", "kill", "-TERM", str(pid))
                    assert process.wait(timeout=8) == 0
                    # adb still owns the forwarded host port. Releasing the
                    # forward happens in cleanup, after the backend has exited.
                finally:
                    if process.poll() is None:
                        adb("shell", f'test ! -f {remote}/pid || kill -KILL "$(cat {remote}/pid)"',
                            capture_output=True)
        finally:
            for port in ports:
                adb("forward", "--remove", f"tcp:{port}")
            adb("shell", "rm", "-rf", remote)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--target", required=True)
    parser.add_argument("--memory", required=True)
    parser.add_argument("--pprof", required=True)
    parser.add_argument("--symbolizer")
    commands = parser.add_subparsers(dest="mode", required=True)
    for mode in ("launch", "android"):
        command = commands.add_parser(mode)
        command.add_argument("binary", type=Path)
        if mode == "launch":
            command.add_argument("--arch", choices=("arm64", "x86_64"))
    commands.add_parser("windows-archive").add_argument("directory", type=Path)
    check = commands.add_parser("verify")
    check.add_argument("api", type=int)
    check.add_argument("profiler", type=int)
    check.add_argument("token_file", type=Path)
    check.add_argument("binary", type=Path)
    args = parser.parse_args()
    if args.mode == "verify":
        print(verify(args.api, args.profiler, args.token_file, args.target, args.memory,
                     args.binary, args.pprof, args.symbolizer))
    elif args.mode == "windows-archive":
        windows_archive(args.directory, args.target, args.memory, args.pprof, args.symbolizer)
    elif args.mode == "launch":
        launch(args.binary, args.target, args.memory, args.pprof, args.symbolizer, args.arch)
    else:
        android(args.binary, args.target, args.memory, args.pprof)


if __name__ == "__main__":
    main()
