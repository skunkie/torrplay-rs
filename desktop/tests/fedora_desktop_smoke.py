#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Exercise the installed Fedora client from an unprivileged graphical session."""

import contextlib
import hashlib
import http.server
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys
import tempfile
import threading
from types import SimpleNamespace
import urllib.request

import smoke

CLIENT = "/usr/bin/torrplay-client"
HELP = Path("/usr/share/doc/torrplay-client/help/index.html").as_uri()
HELP_TITLE = "TorrPlay Client Help"
HELP_HANDLER = "org.torrplay.test.Help.desktop"
MEDIA_SEEDS = (("test-pattern.webm", 18644), ("test-pattern.mp4", 18645))
AUDIO_SINK = "torrplay_test"
FIXTURES = Path(__file__).resolve().parent


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=10)


@contextlib.contextmanager
def audio_output():
    """Route the test session's audio to a private PipeWire monitor."""
    runtime = Path(os.environ["XDG_RUNTIME_DIR"])
    os.environ["PULSE_SERVER"] = f"unix:{runtime / 'pulse/native'}"
    with contextlib.ExitStack() as children:
        def start(command):
            process = subprocess.Popen([command])
            children.callback(stop, process)

        start("pipewire")
        socket_path = runtime / "pipewire-0"
        smoke.wait_until(socket_path.is_socket, 20, "the test session's PipeWire socket")
        start("wireplumber")
        start("pipewire-pulse")

        def pulse_ready():
            return subprocess.run(
                ["pactl", "info"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                timeout=3, check=False,
            ).returncode == 0

        smoke.wait_until(pulse_ready, 20, "the test session's PulseAudio socket")
        subprocess.run(
            ["pactl", "load-module", "module-null-sink", f"sink_name={AUDIO_SINK}"],
            check=True, timeout=10,
        )
        def monitor_ready():
            sources = subprocess.check_output(["pactl", "list", "short", "sources"], text=True, timeout=3)
            return f"\t{AUDIO_SINK}.monitor\t" in sources

        smoke.wait_until(monitor_ready, 20, "the test audio monitor")
        os.environ["PULSE_SINK"] = AUDIO_SINK
        yield


def verify_audio(work, media):
    capture = work / f"{media.name}.pcm"
    with capture.open("wb") as stream:
        recorder = subprocess.Popen([
            "parec", "--raw", f"--device={AUDIO_SINK}.monitor", "--format=s16le",
            "--rate=16000", "--channels=1",
        ], stdout=stream)
        try:
            def audible():
                if recorder.poll() is not None:
                    raise AssertionError(f"the audio recorder exited with status {recorder.returncode}")
                with capture.open("rb") as recorded:
                    # Check complete PCM blocks and ignore sample magnitudes near silence.
                    for block in iter(lambda: recorded.read(4096), b""):
                        samples = struct.iter_unpack("<h", block[:len(block) & ~1])
                        if sum(abs(sample) >= 128 for (sample,) in samples) >= 100:
                            return True
                return False

            smoke.wait_until(audible, 12, f"audible PCM from {media.name}")
        finally:
            stop(recorder)


@contextlib.contextmanager
def packaged_client(address):
    environment = SimpleNamespace(binary=CLIENT, arguments=[], variables=os.environ.copy())
    smoke.ORIGIN = address
    # Keep a handle even if WebDriver starts but cannot create a session.
    driver = smoke.Driver.__new__(smoke.Driver)
    try:
        driver.__init__(environment)
        smoke.wait_until(
            lambda: driver.script("return location.origin") == address,
            60,
            "the installed client to discover the nondefault service address",
        )
        yield driver
    finally:
        process = getattr(driver, "process", None)
        if process is not None:
            try:
                if getattr(driver, "session", None):
                    driver._call("DELETE", driver.session, timeout=20)
            finally:
                stop(process)
        smoke.wait_until(
            lambda: subprocess.run(
                ["pgrep", "-u", str(os.getuid()), "-x", "torrplay-client"], check=False
            ).returncode == 1,
            20,
            "the client process to exit",
        )


class Tracker(http.server.BaseHTTPRequestHandler):
    """Announce the single local seeder in compact BitTorrent form."""

    def do_GET(self):
        if self.path.partition("?")[0] != "/announce":
            self.send_error(404)
            return
        peer = socket.inet_aton("127.0.0.1") + struct.pack(">H", self.server.peer_port)
        body = b"d8:intervali10e5:peers6:" + peer + b"e"
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


@contextlib.contextmanager
def local_tracker(peer_port):
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Tracker) as server:
        server.peer_port = peer_port
        worker = threading.Thread(target=server.serve_forever)
        worker.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}/announce".encode()
        finally:
            server.shutdown()
            worker.join(timeout=10)
            if worker.is_alive():
                raise AssertionError("the local tracker did not exit")


def torrent_for(media, announce):
    payload = media.read_bytes()
    piece_length = 16384
    pieces = b"".join(
        hashlib.sha1(payload[start:start + piece_length]).digest()
        for start in range(0, len(payload), piece_length)
    )
    name = media.name.encode("ascii")
    return (
        b"d8:announce%d:" % len(announce) + announce
        + b"4:infod6:lengthi%de4:name%d:" % (len(payload), len(name)) + name
        + b"12:piece lengthi%de6:pieces%d:" % (piece_length, len(pieces)) + pieces
        + b"7:privatei1eee"
    )


def watch_path(address, torrent_file):
    torrent = json.loads(subprocess.check_output(
        ["curl", "--silent", "--show-error", "--fail", "--max-time", "30",
         "--form", f"metainfo=@{torrent_file};type=application/x-bittorrent",
         address + "/api/v1/torrents"],
    ))
    with urllib.request.urlopen(address + torrent["links"]["files"], timeout=10) as response:
        files = json.load(response)["items"]
    if len(files) != 1:
        raise AssertionError(f"expected one playable file, got {files!r}")
    return f"/watch/{torrent['id']}/{files[0]['id']}"


def play(driver, address, work, media, announce, peer_port):
    print(f"== play {media.name} from the installed service", flush=True)
    torrent_file = work / f"{media.name}.torrent"
    torrent_file.write_bytes(torrent_for(media, announce))
    # aria2 verifies the synthetic file already present in its download directory.
    (work / media.name).write_bytes(media.read_bytes())
    seeder = subprocess.Popen([
        "aria2c", f"--dir={work}", f"--listen-port={peer_port}", "--check-integrity=true",
        "--seed-ratio=0.0", "--enable-dht=false", "--enable-dht6=false",
        "--enable-peer-exchange=false", "--bt-enable-lpd=false", "--summary-interval=0",
        "--console-log-level=warn", "--show-console-readout=false", str(torrent_file),
    ])
    try:
        driver.go(watch_path(address, torrent_file))
        state = None

        def position():
            nonlocal state
            if seeder.poll() is not None:
                raise AssertionError(f"the local seeder stopped with status {seeder.returncode}")
            state = driver.script(
                "const media = document.querySelector('video');"
                "return media && {time: media.currentTime, width: media.videoWidth,"
                "  ready: media.readyState, network: media.networkState, paused: media.paused,"
                "  source: media.currentSrc,"
                "  error: media.error?.message ?? null};"
            )
            if state and state["error"]:
                raise AssertionError(f"{media.name} failed to play: {state['error']}")
            return state["time"] if state and state["width"] else 0

        try:
            smoke.wait_until(lambda: position() >= 1, 120, f"decoded {media.name} to play")
        except AssertionError as error:
            raise AssertionError(f"{error}. Last browser media state: {state!r}") from error
        verify_audio(work, media)
        driver.go("/")
    finally:
        stop(seeder)


def show_help(uri):
    import gi
    gi.require_version("Gtk", "3.0")
    gi.require_version("WebKit2", "4.1")
    from gi.repository import Gio, GLib, Gtk, WebKit2

    uri = Gio.File.new_for_commandline_arg(uri).get_uri()
    if uri != HELP:
        raise AssertionError(f"the HTML handler received {uri!r}, expected {HELP!r}")
    window = Gtk.Window()
    view = WebKit2.WebView()
    window.add(view)
    window.show_all()
    loaded = False
    verified = False

    def check_title(*_):
        nonlocal verified
        if loaded and view.get_uri() == HELP and view.get_title() == HELP_TITLE:
            verified = True
            Gtk.main_quit()

    def load_changed(_view, event):
        nonlocal loaded
        if event == WebKit2.LoadEvent.FINISHED:
            loaded = True
            check_title()

    view.connect("load-changed", load_changed)
    view.connect("notify::title", check_title)
    GLib.timeout_add_seconds(45, Gtk.main_quit)
    view.load_uri(uri)
    Gtk.main()
    if not verified:
        raise AssertionError(f"the offline Help page did not load: {view.get_uri()}, {view.get_title()}")
    Path(os.environ["TORRPLAY_HELP_RESULT"]).write_text(uri, encoding="utf-8")


def check_help(work):
    import pyatspi

    handler = Path.home() / ".local/share/applications" / HELP_HANDLER
    handler.parent.mkdir(parents=True, exist_ok=True)
    handler.write_text(
        "[Desktop Entry]\nType=Application\nName=TorrPlay test HTML viewer\n"
        f"Exec=/usr/bin/python3 {__file__} --view-help %u\n"
        "MimeType=text/html;\nNoDisplay=true\n",
        encoding="utf-8",
    )
    subprocess.run(["xdg-mime", "default", HELP_HANDLER, "text/html"], check=True, timeout=20)
    if subprocess.check_output(["xdg-mime", "query", "default", "text/html"],
                               text=True, timeout=20).strip() != HELP_HANDLER:
        raise AssertionError("the disposable user's HTML viewer was not selected")
    opened = work / "help-opened"

    print("== open offline Help from the applications-menu entry", flush=True)
    subprocess.run(["gtk-launch", "org.torrplay.client.help"], check=True, timeout=30)
    smoke.wait_until(opened.is_file, 60, "the HTML handler to load Help from the desktop entry")
    opened.unlink()

    print("== open offline Help from the client's title-bar button", flush=True)
    desktop = pyatspi.Registry.getDesktop(0)
    button = smoke.wait_until(
        lambda: pyatspi.findDescendant(
            desktop, lambda item: item.getRole() == pyatspi.ROLE_PUSH_BUTTON and item.name == "Help"
        ),
        30,
        "the GTK Help button",
    )
    if not button.queryAction().doAction(0):
        raise AssertionError("the GTK Help button refused activation")
    smoke.wait_until(opened.is_file, 60, "the HTML handler to load Help from the title-bar button")


def main(address, mode):
    if os.getuid() == 0:
        raise AssertionError("the installed client must run as an ordinary user")
    if mode not in {"connection", "desktop"}:
        raise ValueError(f"unknown test mode: {mode}")
    if mode == "desktop":
        subprocess.run([
            "gdbus", "call", "--session", "--dest", "org.a11y.Bus", "--object-path", "/org/a11y/bus",
            "--method", "org.freedesktop.DBus.Properties.Set", "org.a11y.Status", "IsEnabled", "<true>",
        ], check=True, timeout=20)
    with tempfile.TemporaryDirectory(prefix="torrplay-fedora-desktop-") as temporary:
        work = Path(temporary)
        # The native client inherits this before either Help launcher runs.
        os.environ["TORRPLAY_HELP_RESULT"] = str(work / "help-opened")
        if mode == "connection":
            with packaged_client(address):
                return
        with audio_output(), packaged_client(address) as driver:
            for name, peer_port in MEDIA_SEEDS:
                with local_tracker(peer_port) as announce:
                    play(driver, address, work, FIXTURES / name, announce, peer_port)
            check_help(work)


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--view-help":
        show_help(sys.argv[2])
    elif len(sys.argv) == 3:
        main(sys.argv[1], sys.argv[2])
    else:
        sys.exit(f"usage: {sys.argv[0]} SERVICE_ADDRESS desktop|connection")
