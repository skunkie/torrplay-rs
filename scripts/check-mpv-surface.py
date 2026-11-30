# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Exercise an installed software renderer with local synthetic video."""

import json
import os
from pathlib import Path
import select
import socket
import struct
import subprocess
import sys
import tempfile
import time


def read_exact(pipe, length, deadline):
    data = bytearray()
    while len(data) < length:
        remaining = deadline - time.monotonic()
        if remaining <= 0 or not select.select([pipe], [], [], remaining)[0]:
            raise TimeoutError("the renderer did not send a frame")
        chunk = os.read(pipe.fileno(), length - len(data))
        if not chunk:
            raise EOFError("the renderer pipe closed before sending a frame")
        data.extend(chunk)
    return data


def upright_subtitle(frame, width, height):
    bright = [
        (pixel % width, pixel // width)
        for pixel in range(width * height)
        if min(frame[pixel * 4 : pixel * 4 + 3]) > 235
    ]
    if not bright:
        return False
    x, y = zip(*bright)
    if min(y) < height // 2 or max(x) - min(x) < 2 * (max(y) - min(y)):
        raise RuntimeError("the subtitle should be horizontal near the bottom of the rotated video")
    return True


def check_surface(helper, environment, media, width, height, *, kind="plain"):
    ipc, child = socket.socketpair()
    with ipc, child:
        ipc.settimeout(5)
        with subprocess.Popen(
            [helper, "0", "0", "yes"], env=environment, stdin=child, stdout=subprocess.PIPE
        ) as renderer:
            child.close()
            try:
                deadline = time.monotonic() + 10
                if read_exact(renderer.stdout, 1, deadline) != b"R":
                    raise RuntimeError("the renderer did not report readiness")
                load = json.dumps({"command": ["loadfile", str(media)]}) + "\n"
                ipc.sendall(load.encode())
                while True:
                    frame_width, frame_height = struct.unpack(
                        "<HH", read_exact(renderer.stdout, 4, deadline)
                    )
                    if not (
                        0 < max(frame_width, frame_height) <= 1280
                        and 0 < min(frame_width, frame_height) <= 720
                    ):
                        raise RuntimeError("the renderer sent invalid frame dimensions")
                    frame = read_exact(renderer.stdout, frame_width * frame_height * 4, deadline)
                    if kind == "anamorphic":
                        if frame_width != frame_height or abs(frame_width - width) > 1:
                            raise RuntimeError(f"expected a square frame around {width} pixels")
                        center = 4 * ((frame_height // 2) * frame_width + frame_width // 2)
                        if frame[center : center + 3] != b"\0\0\0":
                            break
                        continue
                    if (frame_width, frame_height) != (width, height):
                        raise RuntimeError(f"expected a {width} × {height} frame")
                    # Wait for decoded video if the first frame is a blank one.
                    if frame[:3] != b"\0\0\0":
                        if frame[3] != 255 or frame[-4:-1] == b"\0\0\0":
                            raise RuntimeError("the decoded frame should reach all corners")
                        if kind == "subtitled" and frame[0] < frame[-4] + 40:
                            raise RuntimeError("the bright right half should rotate to the top")
                        if kind == "subtitled" and not upright_subtitle(frame, width, height):
                            continue
                        break
                ipc.sendall(b'{"command":["quit"]}\n')
                # Keep draining stdout while mpv shuts down.
                renderer.communicate(timeout=5)
                if renderer.returncode:
                    raise RuntimeError(f"renderer exited with status {renderer.returncode}")
            finally:
                if renderer.poll() is None:
                    renderer.kill()


def main():
    helper = sys.argv[1]
    environment = os.environ.copy()
    if len(sys.argv) > 2:
        environment["LD_LIBRARY_PATH"] = sys.argv[2]
    with tempfile.TemporaryDirectory(prefix="torrplay-surface-") as directory:
        media = Path(directory) / "gray.y4m"
        width, height = 66, 50
        header = f"YUV4MPEG2 W{width} H{height} F5:1 Ip A1:1 C420jpeg\n"
        luma = (bytes([48]) * (width // 2) + bytes([200]) * (width // 2)) * height
        chroma = bytes([128]) * (width * height // 2)
        media.write_bytes(header.encode() + (b"FRAME\n" + luma + chroma) * 5)
        check_surface(helper, environment, media, width, height)
        movie = Path(directory) / "unrotated.mp4"
        rotated = Path(directory) / "rotated.mp4"
        subtitle = Path(directory) / "caption.srt"
        subtitle.write_text("1\n00:00:00,000 --> 00:00:01,000\nTORRPLAY TEST\n", encoding="utf-8")
        ffmpeg = ["ffmpeg", "-nostdin", "-loglevel", "error"]
        subprocess.run(
            ffmpeg + ["-i", media, "-vf", "scale=320:240,setsar=1", "-c:v", "mpeg4", movie],
            check=True,
            timeout=10,
        )
        subprocess.run(
            ffmpeg
            + [
                "-display_rotation:v:0", "90", "-i", movie, "-i", subtitle, "-map", "0:v",
                "-map", "1:s", "-c:v", "copy", "-c:s", "mov_text", "-disposition:s:0",
                "default+forced", rotated,
            ],
            check=True,
            timeout=10,
        )
        check_surface(helper, environment, rotated, 240, 320, kind="subtitled")

        wide_pixels = Path(directory) / "wide-pixels.mp4"
        diagonal = Path(directory) / "diagonal.mp4"
        subprocess.run(
            ffmpeg + ["-i", movie, "-vf", "setsar=2", "-c:v", "mpeg4", wide_pixels],
            check=True,
            timeout=10,
        )
        subprocess.run(
            ffmpeg + ["-display_rotation:v:0", "45", "-i", wide_pixels, "-c", "copy", diagonal],
            check=True,
            timeout=10,
        )
        # 320 × 240 with 2:1 sample pixels becomes 640 × 240 before
        # rotation. At 45 degrees its bounding square is about 622 pixels.
        check_surface(helper, environment, diagonal, 622, 622, kind="anamorphic")
    print("The libmpv helper decoded the aspect, rotation, and subtitle fixtures and exited cleanly.")


if __name__ == "__main__":
    main()
