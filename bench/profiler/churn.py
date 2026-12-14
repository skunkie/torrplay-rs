# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Exercise repeated torrent lifecycles in one instrumented Linux server."""

from contextlib import closing
import http.client
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time

from check_listener import BUNDLE, arguments, assert_closed, free_ports, verify_bundle, wait_for, write_token


def request(api, method, path, expected, body=None, headers=None):
    with closing(http.client.HTTPConnection("127.0.0.1", api, timeout=10)) as connection:
        connection.request(method, path, body, headers or {})
        with connection.getresponse() as response:
            assert response.status == expected, (method, path, response.status)
            data = response.read(1024 * 1024 + 1)
            assert len(data) <= 1024 * 1024
            if expected in (200, 201):
                return json.loads(data)


def stream(api, path, source, offset):
    length = 4 * 1024**2
    headers = {"Range": f"bytes={offset}-{offset + length - 1}"}
    with closing(http.client.HTTPConnection("127.0.0.1", api, timeout=10)) as connection:
        connection.request("GET", path, headers=headers)
        with connection.getresponse() as response, source.open("rb") as expected:
            assert response.status == 206 and response.length == length
            expected.seek(offset)
            started = time.monotonic()
            for block in range(16):
                chunk = response.read(length // 16)
                assert len(chunk) == length // 16 and chunk == expected.read(len(chunk))
                # Pace the local reader at 4 MiB/s.
                time.sleep(max(0, started + (block + 1) / 16 - time.monotonic()))


def cycles(api, profiler, token, pid, fixtures, count=32):
    boundary = "torrplay-profiler-churn"
    body = (f'--{boundary}\r\nContent-Disposition: form-data; name="metainfo"; '
            'filename="bench.torrent"\r\nContent-Type: application/x-bittorrent\r\n\r\n').encode()
    body += (fixtures / "bench-video.torrent").read_bytes() + f"\r\n--{boundary}--\r\n".encode()
    headers = {"Content-Type": f"multipart/form-data; boundary={boundary}"}
    records = []
    for iteration in range(count):
        torrent = request(api, "POST", "/api/v1/torrents", 201, body, headers)["links"]["self"]
        files = request(api, "GET", f"{torrent}/files", 200)
        path = files["items"][0]["links"]["content"]
        stream(api, path, fixtures / "content/bench-video.mkv", iteration % 32 * 4 * 1024**2)
        status, bundle = wait_for(profiler, BUNDLE, token)
        assert status == 200, status
        metadata, _ = verify_bundle(bundle, "aarch64-unknown-linux-gnu" if os.uname().machine == "aarch64"
                                    else "x86_64-unknown-linux-gnu", "rss_bytes")
        assert metadata["process_id"] == pid
        assert not records or records[0]["run_id"] == metadata["run_id"]
        request(api, "DELETE", torrent, 204)
        request(api, "GET", torrent, 404)
        records.append(metadata)
    return records


def run(binary, fixtures, output):
    with tempfile.TemporaryDirectory(prefix="torrplay-churn-") as temporary:
        root = Path(temporary)
        token = write_token(root)
        api, profiler = free_ports()
        env = os.environ | {"TORRPLAY_PROFILER_TOKEN_FILE": str(token),
                            "TORRPLAY_PROFILER_PORT": str(profiler)}
        with subprocess.Popen([binary, *arguments(api, root / "data"), "--log-level", "warn"],
                              env=env) as process:
            try:
                assert wait_for(api, "/readyz")[0] == 200
                records = cycles(api, profiler, token.read_text().strip(), process.pid, fixtures)
                process.terminate()
                assert process.wait(timeout=8) == 0
                assert_closed(profiler)
            finally:
                if process.poll() is None:
                    process.kill()
    (output / "churn.json").write_text(json.dumps(records, indent=2))
    print(f"Verified {len(records)} create, stream, capture and delete cycles in one server")
