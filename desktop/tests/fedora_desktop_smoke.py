#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Exercise the installed Fedora client from an unprivileged graphical session."""

import contextlib
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import urllib.parse
import urllib.request

import smoke

CLIENT = "/usr/bin/torrplay-client"
HELP_TITLE = "TorrPlay Client Help"
SEED_PORT = 18644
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


class PackagedClientDriver(smoke.Driver):
    """Stop the WebDriver session while the packaged API service stays up."""

    def stop(self):
        self._stop_processes()


@contextlib.contextmanager
def packaged_client(address, *, variables=None):
    uid = str(os.getuid())

    def wait_for_client_exit():
        def no_running_clients():
            processes = subprocess.check_output(
                ["ps", "-u", uid, "-o", "stat=,comm="],
                text=True, timeout=3,
            )
            # WebDriver can leave an exited child in the process table until it reaps it.
            return not any(
                command == "torrplay-client" and not state.startswith("Z")
                for state, command in (line.split(maxsplit=1) for line in processes.splitlines())
            )

        smoke.wait_until(no_running_clients, 20, "the client process to exit")

    def clean_up_client():
        # This user is dedicated to the test. Also clean up a client that left WebDriver's group.
        subprocess.run(["pkill", "-KILL", "-u", uid, "-x", "torrplay-client"], check=False, timeout=3)
        wait_for_client_exit()

    environment = SimpleNamespace(
        binary=CLIENT, arguments=[], variables=variables or os.environ.copy(), kill_processes=clean_up_client,
    )
    smoke.ORIGIN = address
    driver = PackagedClientDriver(environment, isolate_process_group=True)
    try:
        yield driver
        driver._call("DELETE", driver.session, timeout=20)
        wait_for_client_exit()
    except BaseException as failure:
        try:
            driver.stop()
        except Exception as cleanup_error:
            failure.add_note(f"WebDriver cleanup failed: {cleanup_error}")
        raise
    else:
        driver.stop()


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


def fixture_player(result, url):
    try:
        request = urllib.request.Request(url, headers={"Range": "bytes=2-4"})
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        with opener.open(request, timeout=45) as reply:
            outcome = {
                "status": reply.status,
                "range": reply.headers.get("Content-Range"),
                "bytes": reply.read(4).hex(),
            }
        parsed = urllib.parse.urlsplit(url)
        outcome["relay"] = (
            parsed.scheme == "http" and parsed.hostname == "127.0.0.1"
            and parsed.path.startswith("/media/") and not parsed.query
        )
    except Exception as error:
        outcome = {"error": str(error)}
    pending = result.with_suffix(".tmp")
    pending.write_text(json.dumps(outcome), encoding="utf-8")
    pending.replace(result)


def fixture_player_environment(work, result):
    application_id = "org.torrplay.RangeFixture.desktop"
    data = work / "data"
    launcher = data / "applications" / application_id
    launcher.parent.mkdir(parents=True)
    launcher.write_text(
        "[Desktop Entry]\nType=Application\nName=TorrPlay Range Fixture\n"
        f'Exec="{sys.executable}" "{Path(__file__).resolve()}" --fixture-player "{result}" %u\n'
        "MimeType=video/webm;\n",
        encoding="utf-8",
    )
    config = work / "config"
    settings = config / "org.torrplay.client" / "player.json"
    settings.parent.mkdir(parents=True)
    settings.write_text(
        json.dumps({"format_version": 1, "player": "built_in", "application_id": application_id}),
        encoding="utf-8",
    )
    data_dirs = os.environ.get("XDG_DATA_DIRS") or "/usr/local/share:/usr/share"
    return {
        **os.environ,
        "XDG_DATA_DIRS": os.pathsep.join((str(data), data_dirs)),
        "XDG_CONFIG_HOME": str(config),
    }


def check_relay_range(driver, address, path, media, result):
    with urllib.request.urlopen(address + "/api/v1/profiles", timeout=10) as response:
        profile = next(item for item in json.load(response)["items"] if item["kind"] == "person")
    _, _, torrent, file = path.split("/")
    driver.script("""
        const target = { profile_id: arguments[0], torrent_id: arguments[1], file_id: arguments[2] };
        const button = document.createElement('button');
        button.id = 'relay-range';
        button.textContent = 'Test installed player';
        button.style.cssText = 'position: fixed; top: 0; right: 0; z-index: 99999;';
        button.onclick = async () => {
            try {
                const bridge = window.__TORRPLAY_PLAYER_CHOICE__;
                const launch = bridge.playbackAction();
                if (!launch) throw new Error('Missing user activation for relay test');
                const { generation } = await bridge({ action: 'options' });
                await launch({ action: 'launch', player: 'installed', generation,
                               stopped_installed: false, target }, async (_, preparation) => {
                    // This fixture uses a seeded file and exercises the relay handoff.
                    await preparation.begin();
                    await preparation.finish();
                });
            } catch (error) {
                button.dataset.error = String(error);
            }
        };
        document.body.append(button);
        button.focus();
    """, profile["id"], torrent, file)
    # WebKit's element click can dispatch onclick without transient user activation.
    driver.press_key("\ue007")  # Enter

    def received():
        error = driver.script("return document.getElementById('relay-range')?.dataset.error;")
        if error:
            raise AssertionError(f"installed-player launch failed: {error}")
        return result.is_file()

    smoke.wait_until(received, 65, "the installed player to request a range through the relay")
    media_bytes = media.read_bytes()
    expected = {
        "relay": True, "status": 206, "range": f"bytes 2-4/{len(media_bytes)}",
        "bytes": media_bytes[2:5].hex(),
    }
    actual = json.loads(result.read_text(encoding="utf-8"))
    if actual != expected:
        raise AssertionError(f"installed-player relay response {actual!r}, expected {expected!r}")


def play(driver, address, work, media, announce, *, relay_result=None):
    print(f"== play {media.name} from the installed service", flush=True)
    torrent_file = work / f"{media.name}.torrent"
    torrent_file.write_bytes(smoke.torrent_for(media, announce))
    # aria2 verifies the synthetic file already present in its download directory.
    (work / media.name).write_bytes(media.read_bytes())
    seeder = subprocess.Popen([
        "aria2c", f"--dir={work}", f"--listen-port={SEED_PORT}", "--check-integrity=true",
        "--seed-ratio=0.0", "--enable-dht=false", "--enable-dht6=false",
        "--enable-peer-exchange=false", "--bt-enable-lpd=false", "--summary-interval=0",
        "--console-log-level=warn", "--show-console-readout=false", str(torrent_file),
    ])
    try:
        path = watch_path(address, torrent_file)
        driver.go(path)

        def position():
            if seeder.poll() is not None:
                raise AssertionError(f"the local seeder stopped with status {seeder.returncode}")
            state = driver.script(
                "const media = document.querySelector('video');"
                "return media && {time: media.currentTime, width: media.videoWidth,"
                "  error: media.error?.message ?? null};"
            )
            if state and state["error"]:
                raise AssertionError(f"{media.name} failed to play: {state['error']}")
            return state["time"] if state and state["width"] else 0

        smoke.wait_until(lambda: position() >= 1, 120, f"decoded {media.name} to play")
        verify_audio(work, media)
        driver.go("/")
        if relay_result is not None:
            check_relay_range(driver, address, path, media, relay_result)
    finally:
        stop(seeder)


def check_help():
    import pyatspi

    desktop = pyatspi.Registry.getDesktop(0)
    viewers = set()

    def help_is_ready():
        for application in desktop:
            for window in application:
                if window.name == HELP_TITLE and pyatspi.findDescendant(
                    window, lambda item: item.name == "Find in Help"
                ):
                    pid = window.get_process_id()
                    if pid > 0:
                        viewers.add(pid)
        return bool(viewers)

    smoke.DISPLAY = os.environ["DISPLAY"]
    windows = smoke.Windows()
    original = set(windows.closable())

    def close_help():
        for window in set(windows.closable()) - original:
            windows.close(window)
        smoke.wait_until(
            lambda: set(windows.closable()) <= original and
            all(not Path(f"/proc/{pid}").exists() for pid in viewers),
            15, "Help to exit",
        )
        viewers.clear()

    try:
        print("== open offline Help from the applications-menu entry", flush=True)
        subprocess.run(["gtk-launch", "org.torrplay.client.help"], check=True, timeout=30)
        smoke.wait_until(help_is_ready, 60, "the dedicated Help viewer from the launcher")
        close_help()

        print("== open offline Help from the client's title-bar button", flush=True)
        button = smoke.wait_until(
            lambda: pyatspi.findDescendant(
                desktop, lambda item: item.getRole() == pyatspi.ROLE_PUSH_BUTTON and item.name == "Help"
            ),
            30, "the GTK Help button",
        )
        if not button.queryAction().doAction(0):
            raise AssertionError("the GTK Help button refused activation")
        smoke.wait_until(help_is_ready, 60, "the dedicated Help viewer from the title bar")
    finally:
        try:
            close_help()
        finally:
            windows.close_display()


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
        if mode == "connection":
            with packaged_client(address):
                return
        result = work / "relay-range.json"
        with audio_output(), packaged_client(
            address, variables=fixture_player_environment(work, result),
        ) as driver:
            players = driver.script(
                "return window.__TORRPLAY_PLAYER_CHOICE__({action: 'options'});"
            )
            if not players["torrplay"]:
                raise AssertionError("the installed client did not offer its bundled TorrPlayer")
            with smoke.local_tracker(SEED_PORT) as announce:
                play(driver, address, work, FIXTURES / "test-pattern.mp4", announce)
                play(driver, address, work, FIXTURES / "test-pattern.webm", announce, relay_result=result)
            check_help()


if __name__ == "__main__":
    if len(sys.argv) == 4 and sys.argv[1] == "--fixture-player":
        fixture_player(Path(sys.argv[2]), sys.argv[3])
    elif len(sys.argv) == 3:
        main(sys.argv[1], sys.argv[2])
    else:
        sys.exit(f"usage: {sys.argv[0]} SERVICE_ADDRESS desktop|connection")
