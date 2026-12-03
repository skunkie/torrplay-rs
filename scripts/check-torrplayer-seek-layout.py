# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Check the native seek track in an isolated X11 session with a renderer."""

from ctypes import CDLL, c_char_p, c_int, c_ulong, c_void_p
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import runpy
import signal
import subprocess
import sys
from threading import Thread
import time


playback = runpy.run_path(Path(__file__).with_name("check-torrplayer-playback.py"))


def player_window():
    windows = subprocess.check_output(["xwininfo", "-root", "-tree"], text=True, timeout=3)
    window = re.search(r'^\s*(0x[0-9a-f]+) "TorrPlayer":', windows, re.MULTILINE)
    if window is None:
        raise RuntimeError("Could not find the TorrPlayer window")
    return window[1]


def pause_playback(window):
    xdo = CDLL("libxdo.so.3")
    xdo.xdo_new.argtypes = [c_char_p]
    xdo.xdo_new.restype = c_void_p
    xdo.xdo_focus_window.argtypes = [c_void_p, c_ulong]
    xdo.xdo_send_keysequence_window.argtypes = [c_void_p, c_ulong, c_char_p, c_int]
    xdo.xdo_free.argtypes = [c_void_p]
    display = xdo.xdo_new(None)
    if not display:
        raise RuntimeError("Could not open the X11 display")
    try:
        if xdo.xdo_focus_window(display, int(window, 16)):
            raise RuntimeError("Could not focus TorrPlayer")
        if xdo.xdo_send_keysequence_window(display, 0, b"space", 12000):
            raise RuntimeError("Could not pause TorrPlayer")
    finally:
        xdo.xdo_free(display)


def seek_track_left(window, deadline):
    screen = subprocess.check_output(
        ["xwd", "-silent", "-id", window],
        timeout=max(0, deadline - time.monotonic()),
    )
    image = subprocess.check_output(
        ["ffmpeg", "-v", "error", "-i", "pipe:0", "-frames:v", "1", "-f", "image2pipe",
         "-c:v", "ppm", "pipe:1"],
        input=screen,
        timeout=max(0, deadline - time.monotonic()),
    )
    _, dimensions, _, pixels = image.split(b"\n", 3)
    width, height = map(int, dimensions.split())
    # In this fixture the seek fill is the longest line in the accent color
    # near the bottom of the window. Its left edge is independent of the thumb.
    accent = b"\x38\xbd\xf8"
    rows = []
    for y in range(max(0, height - 125), height - 55):
        row = pixels[y * width * 3 : (y + 1) * width * 3]
        matches = [x for x in range(width) if row[x * 3 : (x + 1) * 3] == accent]
        if len(matches) > 100:
            rows.append((len(matches), matches[0]))
    return max(rows)[1] if rows else None


def measure(executable, url, start):
    with subprocess.Popen(
        [executable, "--desktop-session", str(start)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        start_new_session=True,
        # The screenshot scan measures physical pixels in a 1× window.
        env={**os.environ, "GPUI_X11_SCALE_FACTOR": "1"},
    ) as player:
        try:
            player.stdin.write(f"{url}\n".encode())
            player.stdin.flush()
            wait_for_position = playback["wait_for_position"]
            _, pending = wait_for_position(player, minimum=start - 0.5)
            window = player_window()
            pause_playback(window)
            position, pending = wait_for_position(player, pending)
            for _ in range(3):
                next_position, pending = wait_for_position(player, pending)
                if next_position == position:
                    break
                position = next_position
            else:
                raise RuntimeError("TorrPlayer did not hold its playback position")

            deadline = time.monotonic() + 3
            while time.monotonic() < deadline:
                left = seek_track_left(window, deadline)
                if left is not None:
                    break
                time.sleep(0.05)
            else:
                raise RuntimeError("TorrPlayer did not paint the seek track")
            player.stdin.close()
            player.stdin = None
            output, _ = player.communicate(timeout=15)
            if player.returncode:
                raise RuntimeError(f"TorrPlayer exited with status {player.returncode}")
            playback["wait_for_process_group_exit"](player.pid)
            events = (json.loads(line) for line in (pending + output).splitlines())
            closed = next((event for event in events if event["event"] == "closed"), None)
            if closed is None or closed["position"] != position:
                raise RuntimeError("TorrPlayer did not hold its reported position through capture")
            return position, left
        except BaseException:
            try:
                os.killpg(player.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            raise


def main():
    executable, fixture = (Path(arg).resolve(strict=True) for arg in sys.argv[1:])
    with ThreadingHTTPServer(("127.0.0.1", 0), playback["fixture_handler"](fixture.read_bytes())) as server:
        serving = Thread(target=server.serve_forever)
        serving.start()
        try:
            url = f"http://127.0.0.1:{server.server_port}/fixture.webm"
            before_position, before = measure(executable, url, 7.5)
            after_position, after = measure(executable, url, 11)
        finally:
            server.shutdown()
            serving.join()
    if not before_position < 10 <= after_position:
        raise AssertionError(
            f"Expected captures to bracket 0:10, got {before_position:.3f}s and {after_position:.3f}s"
        )
    if before != after:
        raise AssertionError(f"Seek track started at x={before} before and x={after} after 0:10")
    print(f"The TorrPlayer seek track stayed at x={before} from {before_position:.3f}s to {after_position:.3f}s.")


if __name__ == "__main__":
    main()
