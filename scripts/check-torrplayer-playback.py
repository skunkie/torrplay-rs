# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Verify that a packaged TorrPlayer plays a local fixture and shuts down."""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
from queue import Empty, Queue
import re
import select
import signal
import subprocess
import sys
from threading import Thread
import time


def fixture_handler(media):
    class Fixture(BaseHTTPRequestHandler):
        def serve_fixture(self, send_body):
            if self.path != "/fixture.webm":
                self.send_error(404)
                return
            start, end = 0, len(media) - 1
            requested_range = self.headers.get("Range")
            if requested_range is not None:
                match = re.fullmatch(r"bytes=(\d*)-(\d*)", requested_range)
                if not match or not any(match.groups()):
                    self.send_error(416)
                    return
                first, last = match.groups()
                if first:
                    start = int(first)
                    if last:
                        end = min(end, int(last))
                else:
                    start = max(0, len(media) - int(last))
                if start > end:
                    self.send_error(416)
                    return
            self.send_response(206 if requested_range else 200)
            self.send_header("Content-Type", "video/webm")
            self.send_header("Content-Length", str(end - start + 1))
            self.send_header("Accept-Ranges", "bytes")
            if requested_range:
                self.send_header("Content-Range", f"bytes {start}-{end}/{len(media)}")
            self.end_headers()
            if send_body:
                try:
                    self.wfile.write(media[start:end + 1])
                except (BrokenPipeError, ConnectionResetError):
                    pass

        def do_GET(self):
            self.serve_fixture(True)

        def do_HEAD(self):
            self.serve_fixture(False)

    return Fixture


def wait_for_position(player, pending=b"", *, minimum=0):
    deadline = time.monotonic() + 30
    while (remaining := deadline - time.monotonic()) > 0:
        while b"\n" in pending:
            line, _, pending = pending.partition(b"\n")
            event = json.loads(line)
            if event["event"] == "position" and minimum < event["position"] <= event["duration"]:
                return event["position"], pending
        if not select.select([player.stdout], [], [], remaining)[0]:
            break
        chunk = os.read(player.stdout.fileno(), 4096)
        if not chunk:
            raise RuntimeError("TorrPlayer exited before reporting playback")
        pending += chunk
    raise TimeoutError("TorrPlayer did not report a playback position")


def wait_for_process_group_exit(group):
    # The renderer inherits TorrPlayer's process group and uses private stdio.
    deadline = time.monotonic() + 5
    while True:
        try:
            os.killpg(group, 0)
        except ProcessLookupError:
            return
        if time.monotonic() >= deadline:
            raise RuntimeError("TorrPlayer left a renderer process running")
        time.sleep(0.1)


def check_playback(executable, url):
    with subprocess.Popen(
        [executable, "--desktop-session", "0"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        start_new_session=True,
    ) as player:
        try:
            player.stdin.write(f"{url}\n".encode())
            player.stdin.flush()
            _, pending = wait_for_position(player)
            player.stdin.close()
            player.stdin = None
            output, _ = player.communicate(timeout=15)
            if player.returncode:
                raise RuntimeError(f"TorrPlayer exited with status {player.returncode}")
            events = [json.loads(line) for line in (pending + output).splitlines()]
            if sum(event["event"] == "closed" for event in events) != 1:
                raise RuntimeError("TorrPlayer did not report exactly one clean close")
            wait_for_process_group_exit(player.pid)
        except BaseException:
            try:
                os.killpg(player.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            raise


def check_windows_playback(executable, url):
    import ctypes
    from ctypes import wintypes

    # Ask the Windows shell for the executable's embedded icon groups.
    extract_icons = ctypes.WinDLL("shell32").ExtractIconExW
    extract_icons.argtypes = (
        wintypes.LPCWSTR, ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p, wintypes.UINT,
    )
    extract_icons.restype = wintypes.UINT
    if extract_icons(str(executable), -1, None, None, 0) != 1:
        raise RuntimeError("The installed TorrPlayer executable has no application icon")

    renderer = "torrplay-mpv-surface.exe"

    def renderer_running():
        output = subprocess.check_output(
            ["tasklist.exe", "/FI", f"IMAGENAME eq {renderer}", "/FO", "CSV", "/NH"],
            timeout=5,
        )
        return f'"{renderer}"'.encode() in output.lower()

    if renderer_running():
        raise RuntimeError("Close any running TorrPlayer before running the playback smoke test")
    with subprocess.Popen(
        [executable, "--desktop-session", "0"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        env=os.environ | {"TORRPLAYER_DIAGNOSTICS": "1"},
    ) as player:
        lines = Queue()

        def read_output():
            for line in player.stdout:
                lines.put(line)
            lines.put(None)

        reader = Thread(target=read_output, daemon=True)
        reader.start()
        try:
            player.stdin.write(f"{url}\n".encode())
            player.stdin.flush()
            frame = position = False
            deadline = time.monotonic() + 30
            while not (frame and position) and (remaining := deadline - time.monotonic()) > 0:
                try:
                    line = lines.get(timeout=remaining)
                except Empty:
                    break
                if line is None:
                    raise RuntimeError("TorrPlayer exited before producing a frame and progress")
                if line.startswith(b"{"):
                    event = json.loads(line)
                    if event["event"] == "position":
                        position |= 0 < event["position"] <= event["duration"]
                else:
                    print(line.decode(errors="replace").rstrip())
                    frame |= line.rstrip() == b"TorrPlayer received its first video frame"
            if not (frame and position):
                raise TimeoutError(f"TorrPlayer playback timed out (frame={frame}, position={position})")

            player.stdin.close()
            if player.wait(timeout=15):
                raise RuntimeError(f"TorrPlayer exited with status {player.returncode}")
            reader.join(timeout=5)
            if reader.is_alive():
                raise RuntimeError("TorrPlayer left its output open after exiting")
            events = [json.loads(line) for line in iter(lines.get_nowait, None) if line.startswith(b"{")]
            if sum(event["event"] == "closed" for event in events) != 1:
                raise RuntimeError("TorrPlayer did not report exactly one clean close")
            if renderer_running():
                raise RuntimeError("TorrPlayer left a renderer process running")
        finally:
            if player.poll() is None:
                try:
                    subprocess.run(
                        ["taskkill.exe", "/F", "/T", "/PID", str(player.pid)],
                        timeout=5,
                        check=False,
                    )
                finally:
                    player.kill()
            reader.join(timeout=5)


def main():
    executable, fixture = (Path(arg).resolve(strict=True) for arg in sys.argv[1:])
    handler = fixture_handler(fixture.read_bytes())
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        serving = Thread(target=server.serve_forever)
        serving.start()
        try:
            check = check_windows_playback if sys.platform == "win32" else check_playback
            check(executable, f"http://127.0.0.1:{server.server_port}/fixture.webm")
        finally:
            server.shutdown()
            serving.join()
    print("The packaged TorrPlayer played the fixture and exited cleanly.")


if __name__ == "__main__":
    main()
