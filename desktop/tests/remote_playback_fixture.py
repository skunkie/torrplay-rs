#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Synthetic service and desktop companion used by the remote playback smoke."""

import http.server
import json
import re
import sys
import threading
import time
import urllib.request
from datetime import datetime, timedelta, timezone
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

TORRENT = "trr_" + "a" * 26
FILES = ["fil_" + letter * 26 for letter in "bc"]
PROFILES = ["prf_" + letter * 26 for letter in "def"]
TORRENT_PATH = f"/api/v1/torrents/{TORRENT}"
WATCH = [f"/watch/{TORRENT}/{file}" for file in FILES]
DATE = "2026-01-01T00:00:00Z"
MEDIA = [b"episode one", b"episode two"]
LINK = "/api/v1"
TOK_ID = "atk_" + "f" * 26
PRELOAD_ID = "prl_" + "h" * 26
SECRET = "tpa_" + "g" * 52
PASSWORD = "invented password"
GRANTS = "/api/v1/native-playback-grants"
SESSIONS = "/api/v1/native-playback-sessions"
CURRENT_SESSION = SESSIONS + "/current"
GRANT = "tpg_" + "j" * 52
NATIVE_SECRET = "tpn_" + "k" * 52


def remote_player_page(hold_final_save):
    # The fixture represents a page that is already signed in with a person
    # profile selected. Native calls must use the exchanged credential.
    target = json.dumps(dict(profile_id=PROFILES[1], torrent_id=TORRENT, file_id=FILES[0]))
    request_stop = """
async function stopWhenRequested() {
  const response = await fetch("/remote-play-should-stop");
  if (await response.json()) {
    await native({ action: "stop" });
    await fetch("/remote-play-stop-ack");
  } else setTimeout(() => stopWhenRequested().catch(error), 100);
}
stopWhenRequested().catch(error);
""" if hold_final_save else ""
    return f"""
<button id="remote-play" disabled>Play in TorrPlayer</button>
<script>
const play = document.querySelector("#remote-play");
let request = 0;
function native(command) {{
  return new Promise((resolve, reject) => {{
    const id = ++request;
    const stop = () => window.removeEventListener("torrplay-remote-player-response", receive);
    const timer = setTimeout(() => {{
      stop();
      reject(new Error("native response timed out: " + command.action));
    }}, 12000);
    function receive(event) {{
      const reply = JSON.parse(event.detail);
      if (reply.id !== id) return;
      clearTimeout(timer);
      stop();
      if (reply.ok) resolve(reply.value);
      else reject(new Error("native action was rejected: " + command.action));
    }}
    window.addEventListener("torrplay-remote-player-response", receive);
    window.dispatchEvent(new CustomEvent("torrplay-remote-player-request", {{
      detail: JSON.stringify({{ id, ...command }}),
    }}));
  }});
}}
const error = (failure) => fetch("/remote-play-error?" + encodeURIComponent(failure.message));
async function waitForClose() {{
  const options = await native({{ action: "options" }});
  if (options.external) setTimeout(() => waitForClose().catch(error), 250);
  else {{
    play.disabled = false;
    await fetch("/remote-play-released");
  }}
}}
if (bridge) {{
  native({{ action: "options" }}).then(options => {{
    if (options.torrplay) {{
      play.disabled = false;
      return fetch("/remote-play-ready");
    }}
  }}).catch(error);
  play.onclick = async () => {{
    play.disabled = true;
    try {{
      const {{ generation }} = await native({{ action: "options" }});
      const response = await fetch({json.dumps(GRANTS)}, {{
        method: "POST",
        headers: {{ "Content-Type": "application/json", Authorization: "Bearer {SECRET}" }},
        body: JSON.stringify({target}),
      }});
      if (!response.ok) throw new Error("grant request returned " + response.status);
      const {{ grant }} = await response.json();
      const {{ reservation }} = await native({{ action: "reserve", grant, generation }});
      await native({{ action: "prepare", reservation }});
      const deadline = performance.now() + 30000;
      while (performance.now() < deadline) {{
        const status = await native({{ action: "status", reservation }});
        if (status.started) {{
          await fetch("/remote-play-started");
          await waitForClose();
          return;
        }}
        if (!status.active) throw new Error("TorrPlayer stopped before launch");
        await fetch("/remote-play-pending");
        await new Promise(resolve => setTimeout(resolve, 250));
      }}
      throw new Error("TorrPlayer did not become ready");
    }} catch (failure) {{
      await error(failure);
    }}
  }};
}}
{request_stop}
</script>"""


def links(*keys):
    return dict.fromkeys(keys, LINK)


def file_data(index, media, extension):
    return dict(
        id=FILES[index], size_bytes=len(media[index]), media_type=f"video/{extension}",
        path=[f"Fixture S01E0{index + 1}.{extension}"], episode=dict(season=1, number=index + 1),
        links=links("self", "preloads", "content", "torrent", "viewings"),
    )


def progress(index, position, viewed=False):
    return dict(
        file_id=FILES[index], position_seconds=position, duration_seconds=100,
        updated_at=DATE, viewed=viewed, completion_ratio=position / 100,
        links=links("self", "content", "file", "profile", "torrent"),
    )


def snapshot(parent, revision, sample):
    return dict(revision=revision, progress=sample, links=dict(
        self=parent + "/snapshot", progress=parent, save=parent + "/saves/{save_id}",
    ))


def save_receipt(path, parent, revision, sample, applied):
    return dict(applied=applied, snapshot=snapshot(parent, revision, sample),
                links=dict(self=path, snapshot=parent + "/snapshot"))


class Fixture:
    def __init__(self, entry, media=None, cold_switch=False, page_status=200, late_navigation=False,
                 blocked_frame=False, delayed_preload=False, hold_final_save=False,
                 caption_keyboard=False):
        self.entry = entry
        self.probed = threading.Event()
        self.media = MEDIA if media is None else media
        self.extension = "mp4" if media is None else "webm"
        self.browser = None
        self.frame_browser = None
        self.play_control_ready = threading.Event()
        self.play_control_released = threading.Event()
        self.play_control_started = threading.Event()
        self.play_pending_polls = 0
        self.stop_requested = False
        self.stop_ack = threading.Event()
        self.final_save_received = threading.Event()
        self.final_save_release = threading.Event() if hold_final_save else None
        self.changes = []
        self.requests = []
        self.positions = [progress(0, 17, True), progress(1, 41)]
        self.revisions = [f"{version:032x}" for version in (1, 2)]
        self.receipts = {}
        self.drop_next_save_response = False
        self.dropped_save_path = None
        self.dropped_save_receipt_read = threading.Event()
        self.next_revision = 10
        self.requested_profiles = False
        self.signed_in = False
        self.revoked = False
        self.pending_grant = False
        self.native_session = False
        self.exchanges = 0
        self.conflict_requested = False
        self.conflict_position = None
        self.refuse_progress = False
        self.errors = []
        self.cold_switch = cold_switch
        self.waiting_for_preload = False
        self.page_status = page_status
        self.caption_keyboard = caption_keyboard
        self.caption_focus = (0, "")
        self.late_navigation = late_navigation
        self.navigate_to_rejected_watch = False
        self.block_completion_journal = None
        self.blocked_completion = False
        self.blocked_frame = blocked_frame
        self.preload_created = threading.Event()
        self.preload_reply = threading.Event() if delayed_preload else None
        self.preload_cancel_requested = threading.Event()
        self.preload_cancel_reply = threading.Event() if delayed_preload else None

    def handle(self):
        fixture = self

        class Service(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def send(self, value, status=200, kind="application/json", **headers):
                payload = value if isinstance(value, bytes) else json.dumps(value).encode()
                self.send_response(status)
                self.send_header("Content-Length", str(len(payload)))
                self.send_header("Content-Type", kind)
                for name, value in headers.items():
                    self.send_header(name.replace("_", "-"), value)
                self.end_headers()
                if self.command != "HEAD" and status != 204:
                    try:
                        self.wfile.write(payload)
                    except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
                        pass  # mpv can replace a read when it seeks or switches.

            def dispatch(self):
                try:
                    self.route()
                except (AssertionError, ValueError) as error:
                    fixture.errors.append(str(error) or f"unexpected {self.command} {self.path}")
                    self.send(b"", 500)

            def route(self):
                path = urlsplit(self.path).path
                method = self.command
                fixture.requests.append(f"{method} {path}")
                auth = self.headers.get("Authorization")
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"]))) if self.headers.get("Content-Length", "0") != "0" else None
                if path == "/api/v1":
                    assert not auth
                    fixture.probed.set()
                    return self.send(fixture.entry)
                if path == "/blocked-frame" and fixture.blocked_frame:
                    return self.send(b"", 302, Location="http://127.0.0.1:1/")
                if path == "/blocked-frame-complete" and fixture.blocked_frame:
                    return self.send(b"", 204)
                if path == WATCH[1] and fixture.late_navigation:
                    return self.send(b"<!doctype html><title>Unavailable</title>", 404, "text/html")
                if path == "/smoke-navigation" and fixture.late_navigation:
                    return self.send(fixture.navigate_to_rejected_watch)
                if path == "/caption-focus" and fixture.caption_keyboard:
                    return self.send(fixture.caption_focus[1])
                if path == "/caption-focus-event" and fixture.caption_keyboard:
                    focus = parse_qs(urlsplit(self.path).query, keep_blank_values=True)
                    event = (int(focus["sequence"][0]), focus["target"][0])
                    if event[0] > fixture.caption_focus[0]:
                        fixture.caption_focus = event
                    return self.send(b"", 204)
                if path in ("/", WATCH[0], "/ipc-frame"):
                    top = path != "/ipc-frame"
                    frame = "top" if top else "frame"
                    watch = f'history.pushState(null, "", {json.dumps(WATCH[0])});' if top else ""
                    unavailable = f'<a href="{WATCH[1]}">Unavailable page</a>' if top and fixture.late_navigation else ""
                    frame_barrier = (
                        'window.addEventListener("load", () => fetch("/blocked-frame-complete"));'
                        if top and fixture.blocked_frame else ""
                    )
                    caption_probe = """<script>
let focusSequence = 0;
function reportCaptionFocus() {
  const target = document.hasFocus() ? document.activeElement?.id ?? '' : '';
  fetch('/caption-focus-event?' + new URLSearchParams({target, sequence: ++focusSequence}));
}
for (const event of ['focusin', 'focusout', 'focus', 'blur']) {
  window.addEventListener(event, () => setTimeout(reportCaptionFocus, 0));
}
</script>""" if top and fixture.caption_keyboard else ""
                    navigation = ""
                    if top and fixture.late_navigation:
                        navigation = f"""
const poll = async () => {{
  const response = await fetch("/smoke-navigation", {{cache: "no-store"}});
  if (await response.json()) location.assign({json.dumps(WATCH[1])});
  else setTimeout(poll, 100);
}};
setTimeout(poll, 100);
"""
                    script = f"""<!doctype html><title>Playback fixture</title>
<script>
{watch}
let bridge = false;
window.addEventListener("torrplay-remote-player-ready", () => bridge = true, {{ once: true }});
window.dispatchEvent(new Event("torrplay-remote-player-discover"));
const transports = {{
  bridge,
  tauri: !!window.__TAURI_INTERNALS__,
  wry: !!window.ipc,
  webkit: !!window.webkit?.messageHandlers?.ipc,
  privileged: !!window.webkit?.messageHandlers?.torrplayRemotePlayer,
}};
fetch('/transport/{frame}?' + new URLSearchParams(transports));
{frame_barrier}
{navigation}
</script>
{'<button type="button" id="caption-first">First caption keyboard test target</button>' if caption_probe else ''}
{remote_player_page(fixture.final_save_release is not None) if top else ''}
{ '<iframe src="/ipc-frame" title="IPC isolation probe"></iframe>' if top else '' }
{ '<iframe src="/blocked-frame"></iframe>' if top and fixture.blocked_frame else '' }
{unavailable}
{'<button type="button" id="caption-last">Last caption keyboard test target</button>' if caption_probe else ''}
{caption_probe}"""
                    return self.send(script.encode(), fixture.page_status if top else 200, "text/html")
                if path == "/transport/top":
                    fixture.browser = urlsplit(self.path).query
                    return self.send(b"", 204)
                if path == "/transport/frame":
                    fixture.frame_browser = urlsplit(self.path).query
                    return self.send(b"", 204)
                if path == "/remote-play-error":
                    if not fixture.revoked:
                        fixture.errors.append(f"remote page handoff failed: {urlsplit(self.path).query}")
                    return self.send(b"", 204)
                if path == "/remote-play-ready":
                    fixture.play_control_ready.set()
                    return self.send(b"", 204)
                if path == "/remote-play-released":
                    fixture.play_control_released.set()
                    return self.send(b"", 204)
                if path == "/remote-play-started":
                    fixture.play_control_started.set()
                    return self.send(b"", 204)
                if path == "/remote-play-pending":
                    fixture.play_pending_polls += 1
                    return self.send(b"", 204)
                if path == "/remote-play-should-stop":
                    return self.send(fixture.stop_requested)
                if path == "/remote-play-stop-ack":
                    fixture.stop_ack.set()
                    return self.send(b"", 204)
                if path == GRANTS and method == "POST":
                    assert auth == f"Bearer {SECRET}" and not fixture.pending_grant
                    assert body == dict(profile_id=PROFILES[1], torrent_id=TORRENT, file_id=FILES[0])
                    fixture.pending_grant = True
                    return self.send(dict(grant=GRANT))
                if path == SESSIONS and method == "POST":
                    assert not auth and body == dict(grant=GRANT) and fixture.pending_grant
                    fixture.pending_grant = False
                    fixture.native_session = True
                    fixture.revoked = False
                    fixture.exchanges += 1
                    return self.send(dict(
                        token=NATIVE_SECRET, target=dict(
                            profile_id=PROFILES[1], torrent_id=TORRENT, file_id=FILES[0],
                        ),
                        issuer_access_token_id=None,
                        expires_at=(datetime.now(timezone.utc) + timedelta(minutes=10)).isoformat(),
                    ), 201)
                if path == CURRENT_SESSION:
                    assert auth == f"Bearer {NATIVE_SECRET}" and method in ("GET", "DELETE")
                    if fixture.revoked:
                        return self.send(b"", 401)
                    assert fixture.native_session
                    if method == "DELETE":
                        fixture.revoked = True
                    return self.send(b"", 204)
                if path == "/api/v1/access-tokens" and method == "POST":
                    assert body["password"] == PASSWORD and body["scope"] == "api"
                    assert 3600 <= body["expires_in_seconds"] <= 86400
                    fixture.signed_in = True
                    return self.send(dict(id=TOK_ID, secret=SECRET, name="TorrPlayer", scope="api",
                                          created_at=DATE, expires_at=DATE, links=links("self")), 201)
                if path == "/api/v1/profiles" and not auth:
                    fixture.requested_profiles = True
                    return self.send(b"", 401)
                if path == "/favicon.ico":
                    return self.send(b"", 404)
                expected = NATIVE_SECRET if fixture.native_session else SECRET
                assert auth == f"Bearer {expected}" and (fixture.native_session or fixture.signed_in)
                if fixture.revoked:
                    assert fixture.cold_switch and method == "DELETE"
                    assert path == f"{TORRENT_PATH}/files/{FILES[1]}/preloads/{PRELOAD_ID}"
                    return self.send(b"", 401)
                if path == f"/api/v1/access-tokens/{TOK_ID}" and method == "DELETE":
                    fixture.revoked = True
                    return self.send(b"", 204)
                if path == "/api/v1/profiles":
                    people = [dict(id=id_, name=name, kind=kind, created_at=DATE,
                                   links=links("avatar", "self", "title_progress", "up_next"))
                              for id_, name, kind in zip(PROFILES, ["Other", "Selected", "Device"],
                                                        ["person", "person", "device"])]
                    return self.send(dict(items=people, links=links("self")))
                if path == TORRENT_PATH:
                    if fixture.block_completion_journal is not None and fixture.block_completion_journal.is_dir():
                        fixture.blocked_completion = True
                        fixture.block_completion_journal.rmdir()
                        fixture.block_completion_journal = None
                    return self.send(dict(
                        id=TORRENT, name="Fixture", categories=[], genres=[], file_count=2,
                        created_at=DATE, kind="series", observed_state="downloading",
                        storage_mode="memory", retention="temporary",
                        info_hashes=[dict(algorithm="sha1", value="0" * 40)],
                        links=links("self", "configuration", "files", "metainfo", "poster", "statistics"),
                    ))
                if path == TORRENT_PATH + "/configuration":
                    return self.send(dict(
                        categories=[], genres=[], desired_state="started", storage_mode="memory",
                        retention="temporary", links=links("self", "torrent"),
                    ))
                if path == TORRENT_PATH + "/files":
                    return self.send(dict(items=[file_data(0, fixture.media, fixture.extension), file_data(1, fixture.media, fixture.extension)], links=links("self")))
                for index, file in enumerate(FILES):
                    parent = f"{TORRENT_PATH}/files/{file}"
                    if path == parent:
                        return self.send(file_data(index, fixture.media, fixture.extension))
                    if path == parent + "/content":
                        media = fixture.media[index]
                        content_type = f"video/{fixture.extension}"
                        requested = self.headers.get("Range")
                        if fixture.extension == "mp4":
                            assert requested == "bytes=0-6"
                        if requested is None:
                            return self.send(media, kind=content_type, Accept_Ranges="bytes")
                        match = re.fullmatch(r"bytes=(\d+)-(\d*)", requested)
                        if not match:
                            return self.send(b"", 416, Content_Range=f"bytes */{len(media)}")
                        first, last = match.groups()
                        start = int(first)
                        end = min(int(last), len(media) - 1) if last else len(media) - 1
                        if start > end:
                            return self.send(b"", 416, Content_Range=f"bytes */{len(media)}")
                        return self.send(media[start:end + 1], 206, content_type,
                                         Content_Range=f"bytes {start}-{end}/{len(media)}", Accept_Ranges="bytes")
                    preload = parent + "/preloads"
                    if path in (preload, f"{preload}/{PRELOAD_ID}"):
                        cold = fixture.cold_switch and index == 1
                        if path == preload:
                            assert method == "POST"
                            if cold and fixture.preload_reply is not None:
                                fixture.preload_created.set()
                                assert fixture.preload_reply.wait(4), "the test did not release the preload reply"
                        else:
                            assert cold and method in ("GET", "DELETE")
                            if method == "DELETE":
                                if fixture.preload_cancel_reply is not None:
                                    fixture.preload_cancel_requested.set()
                                    assert fixture.preload_cancel_reply.wait(4), "the test did not release the cleanup reply"
                                return self.send(b"", 204)
                            fixture.waiting_for_preload = True
                        return self.send(dict(
                            id=PRELOAD_ID, created_at=DATE, expires_at=DATE, completed_bytes=0 if cold else 1,
                            ranges=[dict(start_bytes=0, length_bytes=1)], target_bytes=1,
                            state="queued" if cold else "ready",
                            links=links("self", "content", "file", "torrent"),
                            torrent_statistics=dict(download_rate_bytes_per_second=0, peer_count=0),
                        ), 201 if method == "POST" else 200)
                    parent = f"/api/v1/profiles/{PROFILES[1]}/torrents/{TORRENT}/progress/{file}"
                    if path == parent + "/snapshot":
                        assert method == "GET"
                        return self.send(snapshot(parent, fixture.revisions[index], fixture.positions[index]))
                    if path.startswith(parent + "/saves/"):
                        key = (index, path.split("/")[-1])
                        if method == "GET":
                            if key not in fixture.receipts:
                                return self.send(b"", 404)
                            self.send(fixture.receipts[key][1])
                            if path == fixture.dropped_save_path:
                                fixture.dropped_save_receipt_read.set()
                            return
                        assert method == "PUT"
                        if key in fixture.receipts:
                            original, receipt = fixture.receipts[key]
                            assert original == body
                            if receipt["applied"]:
                                return self.send(receipt)
                            return self.stale_save()
                        fixture.next_revision += 1
                        revision = f"{fixture.next_revision:032x}"
                        if fixture.conflict_requested and fixture.conflict_position is None:
                            assert index == 0
                            fixture.conflict_position = 72
                            fixture.positions[index] = progress(index, fixture.conflict_position, True)
                            fixture.revisions[index] = revision
                        if body["expected_revision"] != fixture.revisions[index]:
                            receipt = save_receipt(path, parent, fixture.revisions[index], fixture.positions[index], False)
                            fixture.receipts[key] = (body, receipt)
                            return self.stale_save()
                        if fixture.refuse_progress:
                            return self.send(dict(detail="The save is unavailable."), 503)
                        sample = body["progress"]
                        if fixture.final_save_release is not None and index == 0 and sample["position_seconds"] == 29:
                            fixture.final_save_received.set()
                            assert fixture.final_save_release.wait(4), "the test did not release the final save"
                        fixture.revisions[index] = revision
                        fixture.changes.append((index, sample["position_seconds"], sample["viewed"]))
                        fixture.positions[index] = progress(index, sample["position_seconds"], sample["viewed"])
                        receipt = save_receipt(path, parent, revision, fixture.positions[index], True)
                        fixture.receipts[key] = (body, receipt)
                        if fixture.drop_next_save_response:
                            fixture.drop_next_save_response = False
                            fixture.dropped_save_path = path
                            self.close_connection = True
                            return
                        return self.send(receipt, 201)
                raise AssertionError(f"unexpected {method} {path}")

            def stale_save(self):
                return self.send(dict(
                    type="tag:skunkie.github.io,2026:torrplay/problems/stale-progress-save",
                    title="Stale progress save", status=409), 409)

            do_GET = do_HEAD = do_POST = do_PUT = do_DELETE = dispatch

        return Service


class LocalDrain(Fixture):
    """Local UI and final-save barrier for both Linux and Windows clients."""

    def __init__(self, entry):
        super().__init__(entry)
        local = self
        local.signed_in = True
        self.saving = saving = threading.Event()
        self.release = release = threading.Event()
        self.ready = ready = threading.Event()
        self.started = started = threading.Event()
        self.launch_error = launch_error = []
        target = json.dumps(dict(
            profile_id=PROFILES[1], torrent_id=TORRENT, file_id=FILES[0], credential=SECRET,
        ))
        parent = f"/api/v1/profiles/{PROFILES[1]}/torrents/{TORRENT}/progress/{FILES[0]}"

        class LocalPage(super().handle()):
            def route(self):
                path = urlsplit(self.path).path
                if path == "/":
                    page = f"""<!doctype html>
                    <button autofocus>Play in TorrPlayer</button>
                    <script>
                    const bridge = window.__TORRPLAY_PLAYER_CHOICE__;
                    const button = document.querySelector("button");
                    bridge({{action: "options"}}).then(({{
                        generation, torrplay
                    }}) => {{
                        if (!torrplay) throw new Error("TorrPlayer unavailable");
                        button.onclick = async () => {{
                            try {{
                                await bridge({{action: "launch", player: "torrplay", generation,
                                    stopped_installed: false, target: {target}}}, async (_, preparation) => {{
                                    await preparation.begin();
                                    await preparation.finish();
                                    return 17;
                                }});
                                await fetch("/local-player-started");
                            }} catch (error) {{
                                await fetch("/local-player-error?" + encodeURIComponent(error.message));
                            }}
                        }};
                        button.focus();
                        fetch("/local-player-ready");
                    }}).catch(error => fetch("/local-player-error?" + encodeURIComponent(error.message)));
                    </script>"""
                    return self.send(page.encode(), kind="text/html")
                if path == "/local-player-ready":
                    ready.set()
                    return self.send(b"", 204)
                if path == "/local-player-started":
                    started.set()
                    return self.send(b"", 204)
                if path == "/local-player-error":
                    launch_error.append(self.path)
                    return self.send(b"", 204)
                if path == "/api/v1/playback-tokens":
                    return self.send(b"", 204)
                if path == parent + "/snapshot":
                    return self.send(snapshot(parent, local.revisions[0], local.positions[0]))
                if path.startswith(parent + "/saves/") and self.command == "PUT":
                    request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                    assert request["expected_revision"] == local.revisions[0]
                    sample = request["progress"]
                    if sample["position_seconds"] == 42:
                        saving.set()
                        assert release.wait(7), "the blocked close save was not released"
                    local.changes.append(sample["position_seconds"])
                    local.next_revision += 1
                    local.revisions[0] = f"{local.next_revision:032x}"
                    local.positions[0] = progress(0, sample["position_seconds"], sample["viewed"])
                    return self.send(save_receipt(path, parent, local.revisions[0], local.positions[0], True), 201)
                return super().route()

        self.page = LocalPage

    def handle(self):
        return self.page


def companion(root):
    def event(kind, sequence, position, **extra):
        print(json.dumps(dict(event=kind, sequence=sequence, position=position, duration=100, **extra)), flush=True)

    def command(expected):
        actual = sys.stdin.buffer.read(1)
        assert actual == expected, (expected, actual)
        return json.loads(sys.stdin.buffer.readline())

    def check_media(url):
        parsed = urlsplit(url)
        assert parsed.hostname == "127.0.0.1" and parsed.path.startswith("/media/") and not parsed.query
        assert SECRET not in url and NATIVE_SECRET not in url and TORRENT not in url
        request = urllib.request.Request(url, headers={"Range": "bytes=0-6"})
        with urllib.request.urlopen(request, timeout=5) as response:
            assert response.status == 206 and response.read() == b"episode"

    first = sys.stdin.readline().strip()
    assert float(sys.argv[-1]) == 17
    if (root / "local-drain").exists():
        event("position", 0, 17)
        sys.stdin.buffer.read()
        event("closed", 0, 42)
        return
    check_media(first)
    if (root / "wait-for-startup-cancel").exists():
        (root / "companion-still-starting").touch()
        sys.stdin.buffer.read()
        return
    event("position", 0, 17)
    assert command(b"b")["next"]
    lose_completion = (root / "unretained-completion").exists()
    if lose_completion:
        path = Path((root / "completion-journal-path").read_text())
        path.mkdir(parents=True)
        event("completed", 0, 100)
        event("switch", 0, 100, direction="next", completed=True)
    else:
        event("switch", 0, 23, direction="next")
    if (root / "cold-switch").exists():
        deadline = time.monotonic() + 10
        while not (root / "close-companion").exists():
            assert time.monotonic() < deadline, "the test never closed the companion"
            time.sleep(0.05)
        event("closed", 0, 29)
        return
    second = command(b"l")
    assert second["start_at"] == 41 and second["url"] != first and second["sequence"] == 1
    assert second["title"] == "Fixture S01E02.mp4", second
    check_media(second["url"])
    event("completed", 0, 100)
    event("position", 1, 41)
    event("switch", 1, 52, direction="previous")
    back = command(b"l")
    assert back["start_at"] == (17 if lose_completion else 23)
    assert back["url"] != first and back["sequence"] == 2
    assert back["title"] == "Fixture S01E01.mp4", back
    check_media(back["url"])
    event("position", 2, back["start_at"])
    (root / "companion-ready").write_text("ready")
    sys.stdin.buffer.read()
    event("closed", 2, 29)


if __name__ == "__main__":
    companion(Path(sys.argv[1]))
