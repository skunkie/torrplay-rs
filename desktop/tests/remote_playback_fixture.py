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
from urllib.parse import parse_qs, unquote, urlsplit

TORRENT = "trr_" + "a" * 26
FILES = ["fil_" + letter * 26 for letter in "bc"]
PROFILES = ["prf_" + letter * 26 for letter in "def"]
TORRENT_PATH = f"/api/v1/torrents/{TORRENT}"
WATCH = [f"/watch/{TORRENT}/{file}" for file in FILES]
UNSAVED_AFTER_RECOVERY_CASES = ("close-after-recovery", "switch-away-after-recovery")
RECOVERY_AFTER_RESUME_CASES = ("recover-after-resume", *UNSAVED_AFTER_RECOVERY_CASES)
DATE = "2026-01-01T00:00:00Z"
MEDIA = [b"episode one", b"episode two fixture"]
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
REPLACEMENT_SECRET = "tpn_" + "m" * 52


def remote_player_page(fixture):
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
""" if fixture.final_save_release is not None or fixture.omit_status else ""
    settle_outgoing = """
      const checked = await fetch('/remote-play-before-prepare');
      if (!checked.ok) throw new Error('no authorization check while the launch was reserved');
""" if fixture.authorization_checked is not None else ""
    return f"""
<button id="remote-play" disabled>Play in TorrPlayer</button>
<script>
const play = document.querySelector("#remote-play");
let request = 0;
const documentId = Array.from(crypto.getRandomValues(new Uint32Array(4))).join("-");
let previousReservation;
function native(command) {{
  return new Promise((resolve, reject) => {{
    const id = documentId + ":" + ++request;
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
async function reserve(target) {{
  const {{ generation }} = await native({{ action: "options" }});
  const response = await fetch({json.dumps(GRANTS)}, {{
    method: "POST",
    headers: {{ "Content-Type": "application/json", Authorization: "Bearer {SECRET}" }},
    body: JSON.stringify(target),
  }});
  if (!response.ok) throw new Error("grant request returned " + response.status);
  const {{ grant }} = await response.json();
  return native({{ action: "reserve", grant, generation, deadline_unix_ms: Date.now() + 15000 }});
}}
async function waitForClose() {{
  const options = await native({{ action: "options" }});
  if (options.external) setTimeout(() => waitForClose().catch(error), 250);
  else {{
    play.disabled = false;
    await fetch("/remote-play-released");
  }}
}}
if (bridge) {{
  native({{ action: "options" }}).then(async options => {{
    if ({json.dumps(fixture.player_path is not None)}) {{
      if (!options.torrplay) throw new Error("missing initial player");
      await fetch("/remote-play-disable");
      if ((await native({{ action: "options" }})).torrplay) throw new Error("stale executable");
      await fetch("/remote-play-enable");
      options = await native({{ action: "options" }});
      if (!options.torrplay) throw new Error("missing restored executable");
    }}
    if (options.torrplay) {{
      play.disabled = false;
      return fetch("/remote-play-ready");
    }}
  }}).catch(error);
  play.onclick = async () => {{
    play.disabled = true;
    try {{
      if ({json.dumps(fixture.invalidate_exchange)}) {{
        const first = reserve({target}).then(() => true, () => false);
        const sent = await fetch("/remote-exchange-started");
        if (!sent.ok) throw new Error("no exchange");
        await native({{ action: "invalidate", sign_out: false }});
        if (await first) throw new Error("stale reservation");
        await reserve({{ ...{target}, profile_id: {json.dumps(PROFILES[0])} }});
        await fetch("/remote-play-reserved");
        return;
      }}
      const {{ reservation }} = await reserve({target});
      if ({json.dumps(fixture.stop_before_prepare)}) {{
        if ({json.dumps(fixture.revocation_reply is not None)}) await native({{ action: "cancel", reservation }});
        await fetch("/remote-play-reserved");
        return;
      }}
      if ({json.dumps(fixture.omit_status)} && previousReservation !== undefined) {{
        for (const action of ["status", "skip", "cancel"]) {{
          const accepted = await native({{ action, reservation: previousReservation }})
            .then(() => true, () => false);
          if (accepted) throw new Error("accepted stale native action: " + action);
        }}
      }}
      {settle_outgoing}
      await native({{ action: "prepare", reservation }});
      if ({json.dumps(fixture.play_now)} === "early") await native({{ action: "skip", reservation }});
      if ({json.dumps(fixture.omit_status)}) {{
        previousReservation = reservation;
        await fetch("/remote-play-prepared");
        await waitForClose();
        return;
      }}
      const deadline = performance.now() + 30000;
      let skipped = false;
      while (performance.now() < deadline) {{
        const status = await native({{ action: "status", reservation }});
        if (status.ready) {{
          if ({json.dumps(fixture.cancel_ready)}) {{
            await native({{ action: "cancel", reservation }});
            const accepted = await native({{ action: "accept", reservation }}).then(() => true, () => false);
            if (accepted) throw new Error("accepted a canceled launch");
            await waitForClose();
            return;
          }}
          await native({{ action: "accept", reservation }});
          if ({json.dumps(fixture.cancel_replacement)}) {{
            const {{ reservation: replacement }} = await reserve({{ ...{target}, profile_id: {json.dumps(PROFILES[0])} }});
            await native({{ action: "cancel", reservation: replacement }});
          }}
          await fetch("/remote-player-ready");
          await waitForClose();
          return;
        }}
        if (!status.active) throw new Error("TorrPlayer stopped before launch");
        if ({json.dumps(fixture.play_now)} === "queued" && !skipped && status.preload?.state === "queued") {{
          const {{state, completed_bytes, target_bytes}} = status.preload;
          await fetch("/remote-play-preload?" + new URLSearchParams({{state, completed_bytes, target_bytes}}));
          await native({{ action: "skip", reservation }});
          skipped = true;
        }}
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


def progress(index, position, viewed=False, duration=100):
    return dict(
        file_id=FILES[index], position_seconds=position, duration_seconds=duration,
        updated_at=DATE, viewed=viewed, viewed_at=DATE if viewed else None,
        completion_ratio=position / duration,
        links=links("self", "content", "file", "profile", "torrent"),
    )


def snapshot(parent, revision, sample):
    return dict(revision=revision, progress=sample, links=dict(
        self=parent + "/snapshot", progress=parent,
    ))


class Fixture:
    def __init__(self, entry, media=None, cold_switch=False, page_status=200, late_navigation=False,
                 blocked_frame=False, delayed_preload=False, hold_final_save=False,
                 language_switch=False, wait_for_authorization=False, omit_status=False,
                 stop_before_prepare=False, defer_exchange=False, cancel_before_close=False,
                 hold_initial_preload=False, play_now=None, cancel_replacement=False,
                 switch_save_case=None):
        self.entry = entry
        self.probed = threading.Event()
        self.media = MEDIA if media is None else media
        self.extension = "mp4" if media is None else "webm"
        self.browser = None
        self.frame_browser = None
        self.play_control_ready = threading.Event()
        self.play_control_reserved = threading.Event()
        self.play_control_released = threading.Event()
        self.player_ready = threading.Event()
        self.play_prepares = 0
        self.play_pending_polls = 0
        self.stop_requested = False
        self.stop_ack = threading.Event()
        self.final_save_received = threading.Event()
        self.final_save_release = threading.Event() if hold_final_save else None
        self.changes = []
        self.requests = []
        self.positions = [progress(0, 17, True), progress(1, 41)]
        self.revisions = [f"{version:032x}" for version in (1, 2)]
        self.drop_next_checkpoint = False
        self.dropped_checkpoint = None
        self.dropped_checkpoint_retried = threading.Event()
        self.next_revision = 10
        self.checkpoints = [None, None]
        self.progress_lock = threading.Lock()
        self.requested_profiles = False
        self.signed_in = False
        self.revoked = False
        self.invalidate_exchange = False
        self.exchange_started = threading.Event()
        self.player_path = None
        self.pending_grant = False
        self.pending_target = None
        self.native_session = False
        self.cancel_replacement = cancel_replacement
        self.replacement_revoked = threading.Event()
        self.authorization_checked = threading.Event() if wait_for_authorization else None
        self.omit_status = omit_status
        self.stop_before_prepare = stop_before_prepare
        self.exchange_reply = threading.Event() if defer_exchange else None
        self.revocation_started = threading.Event()
        self.revocation_reply = threading.Event() if cancel_before_close else None
        self.exchanges = 0
        self.conflict_requested = False
        self.conflict_position = None
        self.refuse_progress = False
        self.switch_save_case = switch_save_case
        self.second_episode_opened = threading.Event()
        self.retry_after_resume = threading.Event()
        self.outgoing_recovered = threading.Event()
        self.rejected_return = False
        self.errors = []
        self.window_closing = False
        self.cold_switch = cold_switch
        self.waiting_for_preload = False
        self.page_status = page_status
        self.language_switch = language_switch
        self.late_navigation = late_navigation
        self.navigate_to_rejected_watch = False
        self.block_completion_journal = None
        self.blocked_completion = False
        self.blocked_frame = blocked_frame
        self.preload_created = threading.Event()
        self.preload_reply = threading.Event() if delayed_preload else None
        self.preload_cancel_requested = threading.Event()
        self.preload_cancel_reply = threading.Event() if delayed_preload else None
        self.preload_offsets = []
        self.preload_created_at = {}
        self.expired_preload = False
        self.cancel_ready = False
        self.initial_preload_polled = threading.Event()
        self.play_now = play_now
        self.reported_preload = None
        self.initial_preload_ready = threading.Event() if hold_initial_preload or play_now else None
        self.initial_preload_reply = threading.Event() if play_now == "early" else None
        self.initial_preload_created = threading.Event()
        self.initial_preload_canceled = threading.Event()

    def read_snapshot(self, index, parent):
        with self.progress_lock:
            return snapshot(parent, self.revisions[index], self.positions[index])

    def apply_checkpoint(self, index, body):
        """Return the current result and whether this request changed progress."""
        assert re.fullmatch("[0-9a-f]{32}", body["checkpoint_id"])
        assert re.fullmatch("[0-9a-f]{32}", body["expected_revision"])
        with self.progress_lock:
            if self.conflict_requested and self.conflict_position is None:
                assert index == 0
                self.conflict_position = 72
                self.positions[index] = progress(index, self.conflict_position, True)
                self.next_revision += 1
                self.revisions[index] = f"{self.next_revision:032x}"
                self.checkpoints[index] = None

            current = self.checkpoints[index]
            if current == body:
                if self.dropped_checkpoint == body:
                    self.dropped_checkpoint_retried.set()
                    self.dropped_checkpoint = None
                return dict(self.positions[index], revision=self.revisions[index]), False
            if self.revisions[index] != body["expected_revision"]:
                after = body.get("after")
                if not after or current != dict(after, expected_revision=body["expected_revision"]):
                    return None, False

            sample = body["progress"]
            position = sample["position_seconds"]
            duration = sample["duration_seconds"]
            completed = round(position * 1000) * 10 >= round(duration * 1000) * 9
            viewed = completed or sample["viewed"]
            if completed or (viewed and not self.positions[index]["viewed"]):
                position = 0
            self.positions[index] = progress(index, position, viewed, duration)
            self.checkpoints[index] = body
            self.next_revision += 1
            self.revisions[index] = f"{self.next_revision:032x}"
            return dict(self.positions[index], revision=self.revisions[index]), True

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
                if path in ("/", WATCH[0], "/ipc-frame"):
                    top = path != "/ipc-frame"
                    frame = "top" if top else "frame"
                    watch = f'history.pushState(null, "", {json.dumps(WATCH[0])});' if top else ""
                    unavailable = f'<a href="{WATCH[1]}">Unavailable page</a>' if top and fixture.late_navigation else ""
                    frame_barrier = (
                        'window.addEventListener("load", () => fetch("/blocked-frame-complete"));'
                        if top and fixture.blocked_frame else ""
                    )
                    language_button = """<button type="button" id="switch-language">Switch language</button>
<script>
let locale = "en-US";
window.__TORRPLAY_SET_LANGUAGE__(locale);
document.getElementById("switch-language").addEventListener("click", () => {
  locale = locale === "ru" ? "en-US" : "ru";
  window.__TORRPLAY_SET_LANGUAGE__(locale);
});
</script>""" if top and fixture.language_switch else ""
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
{language_button}
{remote_player_page(fixture) if top else ''}
{ '<iframe src="/ipc-frame" title="IPC isolation probe"></iframe>' if top else '' }
{ '<iframe src="/blocked-frame"></iframe>' if top and fixture.blocked_frame else '' }
{unavailable}
"""
                    return self.send(script.encode(), fixture.page_status if top else 200, "text/html")
                if path == "/transport/top":
                    fixture.browser = urlsplit(self.path).query
                    return self.send(b"", 204)
                if path == "/transport/frame":
                    fixture.frame_browser = urlsplit(self.path).query
                    return self.send(b"", 204)
                if path == "/remote-play-error":
                    failure = unquote(urlsplit(self.path).query)
                    closing_poll = fixture.window_closing and failure == "native action was rejected: options"
                    if not fixture.revoked and not closing_poll:
                        fixture.errors.append(f"remote page handoff failed: {failure}")
                    return self.send(b"", 204)
                if fixture.player_path and path in ("/remote-play-disable", "/remote-play-enable"):
                    fixture.player_path.chmod(0o700 if path.endswith("enable") else 0o600)
                    return self.send(b"", 204)
                if path == "/remote-exchange-started":
                    return self.send(b"", 204 if fixture.exchange_started.wait(4) else 504)
                if path == "/remote-play-ready":
                    fixture.play_control_ready.set()
                    return self.send(b"", 204)
                if path == "/remote-play-reserved":
                    fixture.play_control_reserved.set()
                    return self.send(b"", 204)
                if path == "/remote-play-before-prepare" and fixture.authorization_checked is not None:
                    return self.send(b"", 204 if fixture.authorization_checked.wait(10) else 504)
                if path == "/remote-play-released":
                    fixture.play_control_released.set()
                    return self.send(b"", 204)
                if path == "/remote-player-ready":
                    fixture.player_ready.set()
                    return self.send(b"", 204)
                if path == "/remote-play-prepared":
                    fixture.play_prepares += 1
                    return self.send(b"", 204)
                if path == "/remote-play-pending":
                    fixture.play_pending_polls += 1
                    return self.send(b"", 204)
                if path == "/remote-play-preload":
                    fixture.reported_preload = parse_qs(urlsplit(self.path).query)
                    return self.send(b"", 204)
                if path == "/remote-play-should-stop":
                    return self.send(fixture.stop_requested)
                if path == "/remote-play-stop-ack":
                    fixture.stop_ack.set()
                    return self.send(b"", 204)
                if path == GRANTS and method == "POST":
                    assert auth == f"Bearer {SECRET}" and not fixture.pending_grant
                    profile = PROFILES[0] if (fixture.cancel_replacement or fixture.invalidate_exchange) and fixture.exchanges else PROFILES[1]
                    assert body == dict(profile_id=profile, torrent_id=TORRENT, file_id=FILES[0])
                    fixture.pending_grant = True
                    fixture.pending_target = body
                    return self.send(dict(grant=GRANT))
                if path == SESSIONS and method == "POST":
                    assert not auth and body == dict(grant=GRANT) and fixture.pending_grant
                    fixture.pending_grant = False
                    fixture.native_session = True
                    fixture.revoked = False
                    target = fixture.pending_target
                    secret = REPLACEMENT_SECRET if target["profile_id"] == PROFILES[0] else NATIVE_SECRET
                    fixture.exchanges += 1
                    fixture.exchange_started.set()
                    if fixture.exchanges == 1 and fixture.exchange_reply is not None and not fixture.exchange_reply.wait(4):
                        return self.send(b"", 504)
                    return self.send(dict(
                        token=secret, target=target,
                        issuer_access_token_id=None,
                        expires_at=(datetime.now(timezone.utc) + timedelta(minutes=10)).isoformat(),
                    ), 201)
                if path == CURRENT_SESSION:
                    if auth == f"Bearer {REPLACEMENT_SECRET}":
                        assert (fixture.cancel_replacement or fixture.invalidate_exchange) and method in ("GET", "DELETE")
                        if method == "DELETE":
                            fixture.replacement_revoked.set()
                        return self.send(b"", 204)
                    assert auth == f"Bearer {NATIVE_SECRET}" and method in ("GET", "DELETE")
                    if fixture.revoked:
                        return self.send(b"", 401)
                    assert fixture.native_session
                    if method == "DELETE":
                        fixture.revocation_started.set()
                        if fixture.revocation_reply is not None and not fixture.revocation_reply.wait(4):
                            return self.send(b"", 504)
                        fixture.revoked = True
                    elif fixture.authorization_checked is not None:
                        fixture.authorization_checked.set()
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
                    desired_state = "started"
                    if (fixture.switch_save_case == "reject-settled-return"
                            and fixture.outgoing_recovered.is_set() and not fixture.rejected_return):
                        fixture.rejected_return = True
                        desired_state = "paused"
                    return self.send(dict(
                        categories=[], genres=[], desired_state=desired_state, storage_mode="memory",
                        retention="temporary", links=links("self", "torrent"),
                    ))
                if path == TORRENT_PATH + "/files":
                    return self.send(dict(items=[file_data(0, fixture.media, fixture.extension), file_data(1, fixture.media, fixture.extension)], links=links("self")))
                for index, file in enumerate(FILES):
                    parent = f"{TORRENT_PATH}/files/{file}"
                    if path == parent:
                        return self.send(file_data(index, fixture.media, fixture.extension))
                    if path == parent + "/content":
                        if index == 1 and method == "GET":
                            fixture.second_episode_opened.set()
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
                        initial = index == 0 and fixture.initial_preload_ready is not None
                        cold = fixture.cold_switch and index == 1
                        if path == preload:
                            assert method == "POST"
                            created = datetime.now(timezone.utc)
                            if initial and fixture.expired_preload:
                                created -= timedelta(minutes=3)
                            fixture.preload_created_at[index] = created
                            fixture.preload_offsets.append((index, body.get("offset_bytes")))
                            if initial and not fixture.initial_preload_created.is_set():
                                fixture.initial_preload_created.set()
                                if fixture.initial_preload_reply is not None:
                                    assert fixture.initial_preload_reply.wait(6), "the test did not release the initial preload reply"
                            if cold and fixture.preload_reply is not None:
                                fixture.preload_created.set()
                                assert fixture.preload_reply.wait(4), "the test did not release the preload reply"
                        else:
                            rejected_preload = (index == 0 and fixture.rejected_return
                                                and method == "DELETE")
                            assert (cold or initial or rejected_preload) and method in ("GET", "DELETE")
                            if method == "DELETE":
                                if initial:
                                    fixture.initial_preload_canceled.set()
                                if fixture.preload_cancel_reply is not None:
                                    fixture.preload_cancel_requested.set()
                                    assert fixture.preload_cancel_reply.wait(4), "the test did not release the cleanup reply"
                                return self.send(b"", 204)
                            if initial:
                                fixture.initial_preload_polled.set()
                            else:
                                fixture.waiting_for_preload = True
                        cold = cold or (initial and not fixture.initial_preload_ready.is_set())
                        return self.send(dict(
                            id=PRELOAD_ID, created_at=fixture.preload_created_at[index].isoformat(),
                            expires_at=(fixture.preload_created_at[index] + timedelta(seconds=120)).isoformat(),
                            completed_bytes=0 if cold else 1,
                            ranges=[dict(start_bytes=0, length_bytes=1)], target_bytes=1,
                            state="queued" if cold else "ready",
                            links=links("self", "content", "file", "torrent"),
                            torrent_statistics=dict(download_rate_bytes_per_second=0, peer_count=0),
                        ), 201 if method == "POST" else 200)
                    parent = f"/api/v1/profiles/{PROFILES[1]}/torrents/{TORRENT}/progress/{file}"
                    if path == parent + "/snapshot":
                        assert method == "GET"
                        return self.send(fixture.read_snapshot(index, parent))
                    if path == parent:
                        assert method == "PUT"
                        if fixture.refuse_progress:
                            return self.send(dict(detail="The save is unavailable."), 503)
                        sample = body["progress"]
                        position = sample["position_seconds"]
                        if fixture.switch_save_case == "reject-settled-return" and index == 0 and position == 23:
                            if (1, 52, False) not in fixture.changes:
                                return self.send(dict(detail="The save is unavailable."), 503)
                        if fixture.switch_save_case == "blocked-replay" and index == 0 and position == 100:
                            if not fixture.second_episode_opened.is_set():
                                return self.send(dict(detail="The save is unavailable."), 503)
                        if fixture.switch_save_case in RECOVERY_AFTER_RESUME_CASES and index == 0 and position == 100:
                            if not fixture.retry_after_resume.is_set():
                                return self.send(dict(detail="The save is unavailable."), 503)
                        if fixture.final_save_release is not None and index == 0 and sample["position_seconds"] == 29:
                            fixture.final_save_received.set()
                            assert fixture.final_save_release.wait(4), "the test did not release the final save"
                        saved, changed = fixture.apply_checkpoint(index, body)
                        if saved is None:
                            return self.stale_save()
                        if not changed:
                            return self.send(saved)
                        fixture.changes.append((index, position, sample["viewed"]))
                        if index == 0 and (
                            (fixture.switch_save_case == "reject-settled-return" and position == 23)
                            or (fixture.switch_save_case in ("blocked-replay", *RECOVERY_AFTER_RESUME_CASES)
                                and position == 100)
                        ):
                            fixture.outgoing_recovered.set()
                        if fixture.drop_next_checkpoint:
                            # Commit once, then lose the reply before the player sees its revision.
                            fixture.drop_next_checkpoint = False
                            fixture.dropped_checkpoint = body
                            self.close_connection = True
                            return
                        return self.send(saved)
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
                    return self.send(local.read_snapshot(0, parent))
                if path == parent and self.command == "PUT":
                    request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                    sample = request["progress"]
                    if sample["position_seconds"] == 42:
                        saving.set()
                        assert release.wait(7), "the blocked close save was not released"
                    saved, changed = local.apply_checkpoint(0, request)
                    if saved is None:
                        return self.stale_save()
                    if changed:
                        local.changes.append(sample["position_seconds"])
                    return self.send(saved)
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
    restarting = (root / "restarting").exists()
    initial_position = 29 if restarting else 17
    assert float(sys.argv[-1]) == initial_position, sys.argv[-1]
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
    event("position", 0, initial_position)
    if (root / "wait-for-ready-cancel").exists():
        sys.stdin.buffer.read()
        return
    assert command(b"b")["next"]
    lose_completion = (root / "unretained-completion").exists()
    blocked_replay = (root / "blocked-replay").exists()
    reject_settled_return = (root / "reject-settled-return").exists()
    close_after_recovery = (root / "close-after-recovery").exists()
    switch_away_after_recovery = (root / "switch-away-after-recovery").exists()
    recovered_after_resume = any((root / case).exists() for case in RECOVERY_AFTER_RESUME_CASES)
    if recovered_after_resume:
        deadline = time.monotonic() + 20
        while not (root / "completion-recovered").exists():
            assert time.monotonic() < deadline, "the prior completion did not settle"
            time.sleep(0.05)
    if close_after_recovery:
        event("position", 0, 60)
        (root / "companion-ready").touch()
        sys.stdin.buffer.read()
        event("closed", 0, 61)
        return
    if lose_completion:
        path = Path((root / "completion-journal-path").read_text())
        path.mkdir(parents=True)
        event("completed", 0, 100)
        event("switch", 0, 100, direction="next", completed=True)
    elif blocked_replay:
        event("completed", 0, 100)
        event("position", 0, 21)
        event("switch", 0, 23, direction="next", completed=False)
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
    assert second["start_at"] == (52 if restarting else 41), second
    assert second["url"] != first and second["sequence"] == 1
    assert second["title"] == "Fixture S01E02.mp4", second
    check_media(second["url"])
    if blocked_replay or reject_settled_return or switch_away_after_recovery:
        event("position", 1, second["start_at"])
        if reject_settled_return:
            event("switch", 1, 52, direction="previous")
            assert sys.stdin.buffer.read(1) == b"r"
        (root / "companion-ready").touch()
        sys.stdin.buffer.read()
        event("closed", 1, 56)
        return
    event("completed", 0, 100)
    event("position", 1, second["start_at"])
    event("switch", 1, 52, direction="previous")
    back = command(b"l")
    expected_position = 0 if recovered_after_resume else 17 if lose_completion else 23
    assert back["start_at"] == expected_position, back
    assert back["url"] != first and back["sequence"] == 2
    assert back["title"] == "Fixture S01E01.mp4", back
    check_media(back["url"])
    event("position", 2, back["start_at"])
    (root / "companion-ready").write_text("ready")
    sys.stdin.buffer.read()
    event("closed", 2, 29)


if __name__ == "__main__":
    companion(Path(sys.argv[1]))
