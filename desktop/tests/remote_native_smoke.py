#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Drive a Windows or macOS remote window on an interactive English desktop."""

import argparse
import contextlib
import http.server
import ipaddress
import json
import os
import plistlib
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from urllib.parse import parse_qs

from remote_playback_fixture import Fixture, LocalDrain, WATCH
from remote_video_probe import companion_pid, dominant, video_probe

HERE = Path(__file__).resolve().parent
WINDOWS = sys.platform == "win32"
CONNECT = "Connect to Server…"
CONFLICT_WARNING = "Another player updated the saved position."
PLAYBACK_WARNINGS = (
    CONFLICT_WARNING,
    "TorrPlayer could not confirm that progress was saved.",
    "Could not start or finish playback in TorrPlayer.",
)
PRIVATE_LAN_NETWORKS = tuple(ipaddress.IPv4Network(network) for network in (
    "10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16",
))

ENTRY = json.dumps({"links": {
    "self": "/api/v1", "api-catalog": "/.well-known/api-catalog",
    "service-desc": "/api/v1/openapi.yaml", "service-doc": "/api/v1/reference",
    "metrics": "/metrics",
    **{key.replace("-", "_"): f"/api/v1/{key}" for key in (
        "access-tokens", "backup", "cache-statistics", "log-records", "password",
        "playback-tokens", "profiles", "settings", "statistics", "system",
        "native-playback-grants", "native-playback-sessions",
        "torrent-previews", "torrents",
    )},
}}).encode()


def private_ipv4(value):
    try:
        address = ipaddress.IPv4Address(value)
    except ipaddress.AddressValueError as error:
        raise argparse.ArgumentTypeError(f"{value!r} is not an IPv4 address") from error
    if not any(address in network for network in PRIVATE_LAN_NETWORKS):
        raise argparse.ArgumentTypeError(f"{value} is not an RFC 1918 private IPv4 address")
    return str(address)


def private_address():
    try:
        # UDP connect selects an interface without sending a packet.
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
            sock.connect(("192.0.2.1", 9))
            return private_ipv4(sock.getsockname()[0])
    except (OSError, argparse.ArgumentTypeError) as error:
        raise RuntimeError(
            "the route did not supply a private IPv4 address. "
            "Pass --fixture-ipv4 with an address assigned to this computer."
        ) from error


def wait_until(check, detail, seconds=35):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if result := check():
            return result
        time.sleep(0.1)
    raise RuntimeError(f"timed out waiting for {detail}")


def disposable_account_settings():
    if WINDOWS:
        command = """
$session = (Get-Process -Id $PID).SessionId
$running = Get-Process -Name torrplay-client,torrplay-desktop -ErrorAction SilentlyContinue |
    Where-Object SessionId -eq $session
if ($running) { throw 'Close any running TorrPlay window before the smoke test.' }
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
[Environment]::GetFolderPath('ApplicationData')
"""
        directory = subprocess.check_output(
            ["powershell.exe", "-NoProfile", "-Command", command], encoding="utf-8", timeout=10,
        ).strip()
        if not directory:
            raise RuntimeError("Could not locate the disposable Windows account's config directory.")
        return Path(directory) / "org.torrplay.client" / "remote-servers.json"
    result = subprocess.run(
        ["pgrep", "-u", str(os.getuid()), "-x", "torrplay-desktop"],
        stdout=subprocess.DEVNULL, timeout=10,
    )
    if result.returncode == 0:
        raise RuntimeError("Close any running TorrPlay window before the smoke test.")
    if result.returncode != 1:
        raise RuntimeError("Could not check for running TorrPlay processes.")
    return Path.home() / "Library/Application Support/org.torrplay.desktop/remote-servers.json"


def stage(binary, root, bundled=None):
    if WINDOWS:
        executable = root / "torrplay-desktop.exe"
        # A regular file blocks WebView2's default directory even when this
        # fresh staging directory is writable and an old user profile exists.
        executable.with_name(executable.name + ".WebView2").touch(exist_ok=False)
        folder = root / "TorrPlayer"
        guide = "<!doctype html><title>Help fixture</title><h1>TorrPlay offline Help smoke guide</h1>"
        for path in (root / "help/index.html", root / "help/ru/index.html"):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(guide, encoding="utf-8")
        if bundled is not None:
            shutil.copytree(bundled, folder)
            shutil.copy2(binary, executable)
            return executable
        folder.mkdir()
        source = root / "companion.rs"
        source.write_text('''
fn main() -> std::io::Result<()> {
    let status = std::process::Command::new(std::env::var_os("TORRPLAY_FIXTURE_PYTHON").unwrap())
        .arg(std::env::var_os("TORRPLAY_FIXTURE_SCRIPT").unwrap())
        .arg(std::env::var_os("TORRPLAY_FIXTURE_ROOT").unwrap())
        .args(std::env::args_os().skip(1))
        .status()?;
    std::process::exit(status.code().unwrap_or(1))
}
''', encoding="utf-8")
        subprocess.run(["rustc", str(source), "-o", str(folder / "torrplayer.exe")], check=True, timeout=40)
        # These are part of the bundle discovery check. The fixture speaks the
        # installed companion's protocol and does not invoke the renderer.
        for name in ("torrplay-mpv-surface.exe", "libmpv-2.dll"):
            (folder / name).touch()
    else:
        bundled_contents = binary.parent.parent
        if bundled == bundled_contents / "Helpers/TorrPlayer.app":
            # Keep the packaged shell's signed resources and transport policy.
            subprocess.run(
                ["codesign", "--verify", "--deep", "--strict", str(bundled_contents.parent)],
                check=True, timeout=40,
            )
            return binary
        contents = root / "TorrPlay.app" / "Contents"
        executable = contents / "MacOS" / "torrplay-desktop"
        executable.parent.mkdir(parents=True)
        with (HERE.parent / "Info.plist").open("rb") as plist:
            info = plistlib.load(plist)
        info.update(CFBundleExecutable=executable.name, CFBundleName="TorrPlay",
                    CFBundleIdentifier="org.torrplay.desktop", CFBundlePackageType="APPL",
                    LSMinimumSystemVersion="15.0")
        with (contents / "Info.plist").open("wb") as plist:
            plistlib.dump(info, plist)
        if bundled is not None:
            target = contents / "Helpers/TorrPlayer.app"
            target.parent.mkdir()
            subprocess.run(["ditto", str(bundled), str(target)], check=True, timeout=40)
            subprocess.run(["codesign", "--verify", "--deep", "--strict", str(target)],
                           check=True, timeout=40)
            shutil.copy2(binary, executable)
            return executable
        player = contents / "Helpers/TorrPlayer.app/Contents"
        companion = player / "MacOS/torrplayer"
        companion.parent.mkdir(parents=True)
        companion.write_text(
            '#!/bin/sh\nexec "$TORRPLAY_FIXTURE_PYTHON" "$TORRPLAY_FIXTURE_SCRIPT" '
            '"$TORRPLAY_FIXTURE_ROOT" "$@" 2>"$TORRPLAY_FIXTURE_ROOT/player.stderr"\n',
            encoding="utf-8")
        companion.chmod(0o700)
        renderer = player / "Helpers/TorrPlayerRenderer.app/Contents/MacOS/torrplay-mpv-surface"
        renderer.parent.mkdir(parents=True)
        renderer.touch(mode=0o700)
    shutil.copy2(binary, executable)
    return executable


def http_title(name, warning="Unencrypted connection"):
    prefix = "⚠ " if WINDOWS else ""
    return f"{prefix}{name} ({warning})"


def windows_menu(pid, action, owner, origin):
    import ctypes
    from ctypes import wintypes

    user = ctypes.WinDLL("user32", use_last_error=True)
    user.GetWindowThreadProcessId.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.DWORD)]
    user.GetWindowTextW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
    user.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
    user.GetForegroundWindow.restype = wintypes.HWND
    user.IsWindowEnabled.argtypes = [wintypes.HWND]
    user.IsWindowVisible.argtypes = [wintypes.HWND]
    visit = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    user.EnumWindows.argtypes = [visit, wintypes.LPARAM]

    def native_window():
        matches = []

        @visit
        def find(hwnd, _context):
            process = wintypes.DWORD()
            user.GetWindowThreadProcessId(hwnd, ctypes.byref(process))
            if process.value == pid:
                title = ctypes.create_unicode_buffer(512)
                user.GetWindowTextW(hwnd, title, len(title))
                if (owner is not None and title.value == owner
                        or owner is None and title.value.startswith("⚠ http://")):
                    matches.append(hwnd)
            return True

        user.EnumWindows(find, 0)
        return matches[0] if matches else None

    if action == "window-exists":
        return "open" if native_window() is not None else ""
    if action == "window-focused":
        hwnd = native_window()
        return "focused" if hwnd and user.GetForegroundWindow() == hwnd else ""
    if action == "window-enabled":
        hwnd = wait_until(native_window, f"the Windows window {owner}")
        return "enabled" if user.IsWindowEnabled(hwnd) else "disabled"
    hwnd = wait_until(native_window, f"the Windows window {owner or '(remote)'}")
    if action in ("menu-english", "menu-russian"):
        user.GetMenu.argtypes = [wintypes.HWND]
        user.GetMenu.restype = wintypes.HMENU
        user.GetSubMenu.argtypes = [wintypes.HMENU, ctypes.c_int]
        user.GetSubMenu.restype = wintypes.HMENU
        user.GetMenuStringW.argtypes = [wintypes.HMENU, wintypes.UINT, wintypes.LPWSTR,
                                        ctypes.c_int, wintypes.UINT]

        def label(menu, index):
            text = ctypes.create_unicode_buffer(128)
            user.GetMenuStringW(menu, index, text, len(text), 0x0400)  # MF_BYPOSITION
            return text.value.replace("&", "")

        menu = user.GetMenu(hwnd)
        if not menu:
            return False
        file = user.GetSubMenu(menu, 0)
        russian = action == "menu-russian"
        labels = ("Файл", "Справка") if russian else ("File", "Help")
        if not file or (label(menu, 0), label(menu, 1)) != labels:
            return False
        if owner == "TorrPlay Client":
            return label(file, 0) == ("Подключиться к серверу…" if russian else CONNECT)
        actions = ("Открыть в браузере", "Подключиться заново") if russian else ("Open in browser", "Reconnect")
        return (label(file, 0), label(file, 1)) == actions and label(file, 3) == origin
    if action in ("system-caption-check", "system-caption-close"):
        dwm = ctypes.WinDLL("dwmapi")
        user.SetProcessDPIAware()
        user.GetWindowRect.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.RECT)]
        user.ClientToScreen.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.POINT)]
        user.SetForegroundWindow.argtypes = [wintypes.HWND]
        user.SetWindowPos.argtypes = [wintypes.HWND, wintypes.HWND, ctypes.c_int, ctypes.c_int,
                                      ctypes.c_int, ctypes.c_int, wintypes.UINT]
        user.ShowWindowAsync.argtypes = [wintypes.HWND, ctypes.c_int]
        user.IsIconic.argtypes = [wintypes.HWND]
        user.IsZoomed.argtypes = [wintypes.HWND]
        user.SetCursorPos.argtypes = [ctypes.c_int, ctypes.c_int]
        user.WindowFromPoint.argtypes = [wintypes.POINT]
        user.WindowFromPoint.restype = wintypes.HWND
        user.mouse_event.argtypes = [wintypes.DWORD, wintypes.DWORD, wintypes.DWORD,
                                     wintypes.DWORD, wintypes.WPARAM]
        dwm.DwmGetWindowAttribute.argtypes = [
            wintypes.HWND, wintypes.DWORD, ctypes.c_void_p, wintypes.DWORD,
        ]
        user.SendMessageTimeoutW.argtypes = [
            wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM,
            wintypes.UINT, wintypes.UINT, ctypes.POINTER(ctypes.c_size_t),
        ]
        user.SendMessageTimeoutW.restype = wintypes.LPARAM
        def click(index, expected):
            wait_until(lambda: user.IsWindowVisible(hwnd), f"{owner} to show its caption", seconds=10)
            # Both sessions can occupy the same rectangle on the test desktop.
            if not user.SetWindowPos(hwnd, None, 0, 0, 0, 0, 0x0013):  # HWND_TOP, no move/size/activate
                raise ctypes.WinError(ctypes.get_last_error())
            user.SetForegroundWindow(hwnd)
            def button_point():
                frame = wintypes.RECT()
                bounds = wintypes.RECT()
                if not user.GetWindowRect(hwnd, ctypes.byref(frame)) or dwm.DwmGetWindowAttribute(
                    hwnd, 5, ctypes.byref(bounds), ctypes.sizeof(bounds),
                ) != 0:
                    return None
                width = bounds.right - bounds.left
                if width <= 0 or bounds.bottom <= bounds.top:
                    return None
                x = frame.left + bounds.left + (2 * index + 1) * width // 6
                y = frame.top + (bounds.top + bounds.bottom) // 2
                if user.WindowFromPoint(wintypes.POINT(x, y)) == hwnd:
                    return x, y, frame, bounds
                return None

            x, y, frame, bounds = wait_until(button_point, f"{owner}'s system button {expected} to be unobstructed",
                                            seconds=10)
            # Both the caption and the menu must be outside the WebView client area.
            client = wintypes.POINT()
            assert user.ClientToScreen(hwnd, ctypes.byref(client))
            assert client.y > frame.top + bounds.bottom, (owner, client.y, frame.top, bounds.bottom)
            point = ((y & 0xffff) << 16) | (x & 0xffff)
            actual = ctypes.c_size_t()
            assert user.SendMessageTimeoutW(hwnd, 0x0084, 0, point, 2, 2000, ctypes.byref(actual))
            if actual.value != expected:
                print(f"Native hit at ({x}, {y}) returned {actual.value}, expected {expected}; "
                      f"window=({frame.left}, {frame.top}, {frame.right}, {frame.bottom}); "
                      f"DWM buttons=({bounds.left}, {bounds.top}, {bounds.right}, {bounds.bottom})",
                      file=sys.stderr)
            if not user.SetCursorPos(x, y):
                raise ctypes.WinError(ctypes.get_last_error())
            user.mouse_event(0x0002, 0, 0, 0, 0)  # MOUSEEVENTF_LEFTDOWN
            time.sleep(0.05)
            user.mouse_event(0x0004, 0, 0, 0, 0)  # MOUSEEVENTF_LEFTUP

        if action == "system-caption-close":
            click(2, 20)  # HTCLOSE
            wait_until(lambda: native_window() is None, f"{owner} closing through its native button")
            print(f"Verified native Close for {owner!a}.")
            return

        click(0, 8)  # HTMINBUTTON
        wait_until(lambda: user.IsIconic(hwnd), f"{owner} minimizing through its native button")
        assert user.ShowWindowAsync(hwnd, 9), "could not bring the minimized test window back"  # SW_RESTORE
        wait_until(lambda: not user.IsIconic(hwnd), f"{owner} returning from the taskbar")
        click(1, 9)  # HTMAXBUTTON
        wait_until(lambda: user.IsZoomed(hwnd), f"{owner} maximizing through its native button")
        click(1, 9)  # The same native button now restores the window.
        wait_until(lambda: not user.IsZoomed(hwnd) and not user.IsIconic(hwnd),
                   f"{owner} restoring through its native button")
        print(f"Verified native Minimize, Maximize, and Restore for {owner!a}.")
        return
    if not user.PostMessageW(hwnd, 0x0010, 0, 0):  # WM_CLOSE
        raise ctypes.WinError(ctypes.get_last_error())


def ui(pid, action, value="", *, owner=None):
    if WINDOWS and action in ("close", "menu-english", "menu-russian", "system-caption-check", "system-caption-close", "window-exists",
                              "window-focused", "window-enabled"):
        return windows_menu(pid, action, owner, value)
    if WINDOWS:
        command = ["powershell.exe", "-NoProfile", "-File", str(HERE / "remote_native_ui.ps1")]
    else:
        command = ["osascript", str(HERE / "remote_native_ui.applescript")]
    capture = action in ("find-warning", "find-load-error", "page-play-state", "window-exists", "window-focused",
                         "connect-address", "connect-exists")
    arguments = [str(pid), action, value]
    if owner is not None:
        arguments.append(owner)
    result = subprocess.run([*command, *arguments], check=True, timeout=35,
                            stdout=subprocess.PIPE if capture else None, text=True)
    return result.stdout.strip() if result.stdout is not None else None


def known_origins(preferences):
    try:
        saved = json.loads(preferences.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return set()
    return {saved.get("last_connected"), *saved.get("lan_http_approvals", ()),
            *(entry["origin"] for entry in saved.get("saved_servers", ()))}


def new_fixture_server(address, fixture, avoid):
    for _ in range(16):
        server = http.server.ThreadingHTTPServer((address, 0), fixture.handle())
        if f"http://{address}:{server.server_port}" not in avoid:
            return server
        server.server_close()
    raise RuntimeError("could not allocate a fixture origin without existing preferences")


@contextlib.contextmanager
def fixture_server(address, fixture, avoid=()):
    with new_fixture_server(address, fixture, avoid) as server:
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            yield f"http://{address}:{server.server_port}", fixture
        finally:
            server.shutdown()
            thread.join(5)
            assert not thread.is_alive(), "fixture server did not shut down"


def wait_for_play_control(fixture, detail):
    wait_until(lambda: fixture.play_control_ready.is_set() or fixture.errors, detail)
    assert not fixture.errors, fixture.errors


def check_later_navigation(pid, origin, fixture, preferences):
    owner = http_title(origin)
    message = "Could not load the server page."
    wait_for_play_control(fixture, "Play on the initial Watch page")
    fixture.navigate_to_rejected_watch = True
    wait_until(lambda: f"GET {WATCH[1]}" in fixture.requests, "the later Watch navigation")
    fixture.navigate_to_rejected_watch = False
    wait_until(lambda: ui(pid, "find-load-error", message, owner=owner), "the owned load error")
    assert ui(pid, "page-play-state", owner=owner) != "enabled", "Play stayed enabled on the rejected page"
    fixture.play_control_ready.clear()
    ui(pid, "retry-load", message, owner=owner)
    wait_until(lambda: fixture.requests.count("GET /api/v1") == 2, "the second API probe")
    wait_for_play_control(fixture, "Play after Retry")
    assert fixture.exchanges == 0, "the failed page started a playback handoff"

    # The last remote window can be replaced by the picker without a local window.
    rejected = fixture.requests.count(f"GET {WATCH[1]}")
    fixture.navigate_to_rejected_watch = True
    wait_until(lambda: fixture.requests.count(f"GET {WATCH[1]}") > rejected, "a second failed page")
    fixture.navigate_to_rejected_watch = False
    fixture.play_control_ready.clear()
    original = preferences.read_bytes()
    recent = "https://previous.example"
    try:
        preferences.write_text('{"format_version":2}', encoding="utf-8")
        ui(pid, "edit-load", message, owner=owner)
        error = "TorrPlay requires format version 1 for remote-servers.json."
        wait_until(lambda: ui(pid, "find-load-error", error, owner=owner), "the editable settings error")
    finally:
        preferences.write_bytes(original)
    settings = json.loads(original)
    settings["last_connected"] = recent
    preferences.write_text(json.dumps(settings), encoding="utf-8")
    ui(pid, "edit-load", error, owner=owner)
    wait_until(lambda: ui(pid, "connect-exists") and not ui(pid, "window-exists", owner=owner),
               "the picker replacing the failed window")
    wait_until(lambda: ui(pid, "connect-address") == origin, "the failed address in the editor")
    assert json.loads(preferences.read_bytes())["last_connected"] == recent
    assert fixture.requests.count("GET /api/v1") == 2
    ui(pid, "connect-enter")
    wait_for_play_control(fixture, "Play after editing the failed address")
    wait_until(lambda: json.loads(preferences.read_bytes())["last_connected"] == origin,
               "the successful reconnect replacing the previous address")


def check_connect_dialog(pid, owner, origin, preferences, fixture, alternate, alternate_fixture, renew):
    def settings():
        return json.loads(preferences.read_text(encoding="utf-8"))

    def servers(*expected):
        wanted = dict(expected)

        def match():
            saved = {entry["origin"]: entry["name"] for entry in settings()["saved_servers"]}
            return all(saved.get(address) == name for address, name in wanted.items())

        wait_until(match, "the expected saved server entries")

    def approval(expected):
        wait_until(
            lambda: (origin in settings()["lan_http_approvals"]) == expected,
            "the expected remembered LAN HTTP approval",
        )

    def save(address, name):
        ui(pid, "connect-click", "Save server")
        servers((address, name))
        if address == origin:
            wait_until(lambda: ui(pid, "window-exists", owner=http_title(name)),
                       "the saved name in the remote title bar")
            if WINDOWS:
                wait_until(lambda: ui(pid, "menu-english", origin, owner=http_title(name)),
                           "the full server address in the remote File menu")
        ui(pid, "connect-saved-state", f"{name} ({address})")

    def select_saved(address, name):
        label = f"{name} ({address})"
        ui(pid, "connect-select", label)
        ui(pid, "connect-saved-state", label)
        wait_until(lambda: ui(pid, "connect-address") == address, f"the address for {name}")

    def empty_form():
        wait_until(lambda: ui(pid, "connect-address") == "", "the server address field clearing")

    before = fixture.requests.count("GET /api/v1")
    ui(pid, "connect-open", owner=owner)
    if WINDOWS:
        # The default location is blocked by stage().
        profile = Path(os.environ["LOCALAPPDATA"]) / "org.torrplay.client" / "dialog-webview"
        assert profile.is_dir() and any(profile.iterdir()), profile
    assert settings()["last_connected"] == origin
    assert all(entry["origin"] != origin for entry in settings()["saved_servers"])
    # The picker preselects the most recent connection, even before it is saved.
    ui(pid, "connect-recent-state", f"Last connected ({origin})")
    wait_until(lambda: ui(pid, "connect-address") == origin, "the last connected address")
    ui(pid, "connect-edit-name", "Smoke server")
    save(origin, "Smoke server")
    ui(pid, "connect-edit-name", "Renamed smoke server")
    save(origin, "Renamed smoke server")

    ui(pid, "connect-click", "New server")
    empty_form()
    ui(pid, "connect-edit-address", alternate)
    ui(pid, "connect-unchecked-http")
    ui(pid, "connect-edit-name", "Other smoke server")
    save(alternate, "Other smoke server")
    servers((origin, "Renamed smoke server"), (alternate, "Other smoke server"))
    select_saved(origin, "Renamed smoke server")
    ui(pid, "connect-edit-name", "Selected smoke server")
    save(origin, "Selected smoke server")
    servers((origin, "Selected smoke server"), (alternate, "Other smoke server"))
    ui(pid, "connect-click", "Forget HTTP approval")
    approval(False)
    ui(pid, "connect-click", "Cancel")
    wait_until(lambda: not ui(pid, "connect-exists"), "the local picker closing")
    wait_until(lambda: ui(pid, "window-exists", owner=origin), "the remote approval prompt")
    assert fixture.requests.count("GET /api/v1") == before, fixture.requests
    fixture.play_control_ready.clear()
    renew()
    approval(True)
    wait_until(lambda: not ui(pid, "window-exists", owner=origin), "the stale prompt closing")
    wait_for_play_control(fixture, "Play after command-line approval")
    before += 1
    assert fixture.requests.count("GET /api/v1") == before, fixture.requests
    fixture.play_control_ready.clear()
    ui(pid, "connect-open", owner=owner)
    ui(pid, "connect-click", "Forget HTTP approval")
    approval(False)
    ui(pid, "connect-click", "Cancel")
    wait_until(lambda: not ui(pid, "connect-exists"), "the local picker closing")
    for cancel in (True, False):
        wait_until(lambda: ui(pid, "window-exists", owner=origin), "the remote approval prompt")
        ui(pid, "approval-edit", "Connect to Server…", owner=origin)
        wait_until(lambda: ui(pid, "connect-exists"), "the remote picker opening")
        if cancel:
            ui(pid, "connect-click", "Cancel")
            wait_until(lambda: not ui(pid, "connect-exists"), "the remote picker closing")
    assert fixture.requests.count("GET /api/v1") == before, fixture.requests

    ui(pid, "connect-check-http")
    ui(pid, "connect-checked-http")
    ui(pid, "connect-edit-address", origin + "/")
    ui(pid, "connect-edit-address", origin)
    ui(pid, "connect-unchecked-http")
    ui(pid, "connect-enter")
    ui(pid, "connect-approval-status")
    ui(pid, "connect-edit-address", "https://example.org")
    ui(pid, "connect-approval-cleared")
    ui(pid, "connect-edit-address", origin)
    ui(pid, "connect-unchecked-http")
    approval(False)
    ui(pid, "connect-check-http")
    ui(pid, "connect-enter")
    wait_until(lambda: not ui(pid, "connect-exists"), "the dialog closing after Enter")
    approval(True)
    wait_until(lambda: fixture.requests.count("GET /api/v1") == before + 1,
               "the new probe after renewing HTTP approval")

    ui(pid, "connect-open", owner=owner)
    select_saved(alternate, "Other smoke server")
    ui(pid, "connect-click", "Remove saved server")
    servers((origin, "Selected smoke server"), (alternate, None))
    empty_form()
    select_saved(origin, "Selected smoke server")
    ui(pid, "connect-click", "Remove saved server")
    servers((origin, None), (alternate, None))
    wait_until(lambda: ui(pid, "window-exists", owner=http_title(origin)),
               "the server address restored in the remote title bar")
    empty_form()
    approval(True)
    oversized = "https://example.org/" + "/" * 2800
    ui(pid, "connect-fill-address", oversized)
    ui(pid, "connect-enter")
    ui(pid, "storage-observation", "Enter an HTTPS origin or a private IP address with HTTP, without a path.",
       owner="Connect to Server…")
    assert ui(pid, "connect-address") == oversized
    ui(pid, "connect-click", "Cancel")
    wait_until(lambda: not ui(pid, "connect-exists"), "the dialog closing after Cancel")
    assert fixture.requests.count("GET /api/v1") == before + 1, fixture.requests
    assert not alternate_fixture.requests, alternate_fixture.requests
    print("The native Connect dialog saved, selected, edited, and removed servers and reset HTTP consent.")


def check_rendered_playback(probe, fixture):
    def frame(file, description):
        observed = None

        def seen():
            nonlocal observed
            observed = probe.pixel()
            return dominant(observed, 1 if file == 0 else 2) or fixture.errors

        try:
            wait_until(seen, description, seconds=22)
        except RuntimeError as error:
            raise RuntimeError(f"{error}; last pixel {observed}; saves {fixture.changes}") from error
        assert not fixture.errors, fixture.errors

    def switch(key, file, description):
        since = len(fixture.requests)
        probe.switch(key)
        try:
            frame(file, description)
        except RuntimeError as error:
            requests = fixture.requests[since:]
            raise RuntimeError(f"{error}; requests after {key!r}: {requests}") from error

    def save(file, since, start):
        saved = wait_until(
            lambda: next((entry for entry in fixture.changes[since:] if entry[0] == file), None)
            or fixture.errors,
            f"episode {file + 1} progress",
            seconds=25,
        )
        assert not fixture.errors, fixture.errors
        assert start <= saved[1] <= start + 22, (saved, start)
        # The first episode was already viewed. The second was not.
        assert saved[2] == (file == 0), saved
        return saved

    frame(0, "the first episode's green resume frames")
    save(0, 0, 17)
    wait_until(
        lambda: fixture.dropped_checkpoint_retried.is_set() or fixture.errors,
        "TorrPlayer retrying the lost save against the same revision",
        seconds=25,
    )
    assert not fixture.errors, fixture.errors
    assert probe.visible(), "TorrPlayer closed before it recovered the save"
    print("TorrPlayer retried the identical checkpoint after losing the reply.")
    switch("n", 1, "blue frames after switching to the next episode")
    save(1, 0, 41)
    previous = fixture.positions[0]["position_seconds"]
    since = len(fixture.changes)
    switch("p", 0, "green frames after switching back to the previous episode")
    returned = save(0, since, previous)
    time.sleep(2)
    return returned[1]


def check_ipc(fixture, root):
    wait_until(lambda: fixture.frame_browser, "the remote subframe's IPC probe")
    for page, bridge in ((fixture.browser, "true"), (fixture.frame_browser, "false")):
        transports = parse_qs(page)
        assert all(transports[key] == ["false"] for key in ("tauri", "wry", "webkit", "privileged")), transports
        assert transports["bridge"] == [bridge], transports
    if WINDOWS:
        for frame in ("top", "frame"):
            assert (root / f"remote-ipc-{frame}-observed").exists(), (
                f"missing {frame} receiver probe (build with remote-ipc-smoke)"
            )
        assert not (root / "remote-ipc-frame-received").exists()


def check_conflict_close(app, probe, fixture, origin):
    owner = http_title(origin)

    def check_no_warnings():
        for warning in PLAYBACK_WARNINGS:
            assert not ui(app.pid, "find-warning", warning, owner=owner), (
                f"shutdown showed a warning after the reported conflict: {warning}"
            )

    wait_until(probe.visible, "the bundled TorrPlayer window")
    wait_until(lambda: fixture.changes, "a progress save before introducing the conflict")
    saved = list(fixture.changes)
    fixture.conflict_requested = True
    wait_until(lambda: fixture.conflict_position is not None, "the service rejecting a stale progress revision")
    ui(app.pid, "dismiss-warning", CONFLICT_WARNING, owner=owner)
    wait_until(
        lambda: not ui(app.pid, "find-warning", CONFLICT_WARNING, owner=owner),
        "the conflict warning being dismissed",
    )
    assert probe.visible(), "TorrPlayer closed before the conflict notice was dismissed"
    probe.close()
    wait_until(lambda: not probe.visible(), "the bundled TorrPlayer window closing")
    wait_until(lambda: fixture.revoked, "the shell revoking TorrPlayer's credential")
    # The page makes its Play control available again only after the
    # native session releases its playback state.
    wait_until(fixture.play_control_released.is_set, "the shell finishing the previous TorrPlayer handoff")
    assert app.poll() is None, "the remote desktop window must remain open"
    check_no_warnings()
    assert fixture.positions[0]["position_seconds"] == fixture.conflict_position
    assert fixture.changes == saved, fixture.changes
    print("TorrPlayer kept the competing progress and closed without another warning.")


def check_storage_isolation(binary, address, preferences, *, remote_first):
    with tempfile.TemporaryDirectory(prefix="torrplay-storage-") as directory, contextlib.ExitStack() as service:
        root = Path(directory)
        executable = stage(binary, root)
        avoid = known_origins(preferences)
        if WINDOWS or remote_first:
            origin, _ = service.enter_context(fixture_server(address, Fixture(ENTRY), avoid))
            listen = origin.removeprefix("http://")
        else:
            with new_fixture_server(address, Fixture(ENTRY), avoid) as reserve:
                listen = f"{address}:{reserve.server_port}"
            origin = f"http://{listen}"
        env = dict(os.environ, TORRPLAY_LISTEN=listen, TORRPLAY_SMOKE_STORAGE_RUN=secrets.token_hex(16),
                   TORRPLAY_SETTINGS_FILE=str(root / "unused.env"))
        if WINDOWS:
            env["TORRPLAY_SMOKE_FIXTURE_PID"] = str(os.getpid())
            local_args = []
            local_title = "TorrPlay Client"
        else:
            local_args = ["--listen", listen, "--data-dir", str(root / "service"), "--no-dht",
                          "--peer-port", "0"]
            local_title = "TorrPlay"
        remote_args = ["--server", origin, "--allow-lan-http"]
        remote_title = http_title(origin)
        if remote_first and not WINDOWS:
            # Start in Russian, then let the local web client select English.
            language = preferences.with_name("client-language")
            language.parent.mkdir(parents=True, exist_ok=True)
            language.write_text("ru")
        app = subprocess.Popen([str(executable), *(remote_args if remote_first else local_args)], env=env)

        def launch(arguments):
            subprocess.run([str(executable), *arguments], env=env, check=True, timeout=20)

        def observe(title, view, previous):
            ui(app.pid, "storage-observation", f"TorrPlay storage {origin} {view} {previous} {previous}",
               owner=title)

        def close(title):
            ui(app.pid, "close", owner=title)
            wait_until(lambda: not ui(app.pid, "window-exists", owner=title), f"{title} closing")

        try:
            if remote_first:
                if WINDOWS:
                    observe(remote_title, "remote", "empty")
                else:
                    observe(f"{origin} (Соединение без шифрования)", "remote", "empty")
                    ui(app.pid, "russian-remote-menu")
                    # Replace the fixture listener with the embedded service
                    # on the same origin while keeping the remote window open.
                    service.close()
                launch(local_args)
                observe(local_title, "local", "empty")
                if not WINDOWS:
                    wait_until(lambda: ui(app.pid, "window-exists", owner=remote_title),
                               "the remote title following the local language")
                    wait_until(lambda: language.read_text() == "en-US", "the saved client language")
                ui(app.pid, "connect-open", owner=local_title)
                wait_until(lambda: ui(app.pid, "connect-exists"), "the local server picker opening")
                if WINDOWS:
                    assert ui(app.pid, "window-enabled", owner=local_title) == "disabled"
                    assert ui(app.pid, "window-enabled", owner=remote_title) == "enabled"
                if not WINDOWS:
                    wait_until(lambda: ui(app.pid, "window-focused", owner=CONNECT),
                               "the local server picker gaining focus")
                    launch(remote_args)
                    wait_until(lambda: ui(app.pid, "window-focused", owner=remote_title),
                               "the same-origin reconnect focusing the remote window")
                    launch([])
                    wait_until(lambda: ui(app.pid, "window-focused", owner=CONNECT),
                               "a local launch restoring focus to its server picker")
                    launch(remote_args)
                    wait_until(lambda: ui(app.pid, "window-focused", owner=remote_title),
                               "the existing remote window gaining focus again")
                    subprocess.run(["open", "-a", str(executable.parents[2])], check=True, timeout=10)
                    wait_until(lambda: ui(app.pid, "window-focused", owner=CONNECT),
                               "an app reopen restoring focus to its local server picker")
                ui(app.pid, "close", owner=CONNECT)
                wait_until(lambda: not ui(app.pid, "connect-exists"), "the server picker closing")
                if WINDOWS:
                    wait_until(lambda: ui(app.pid, "window-enabled", owner=local_title) == "enabled",
                               "the server picker releasing its owner")
            else:
                observe(local_title, "local", "empty")
                ui(app.pid, "connect-open", owner=local_title)
                ui(app.pid, "connect-edit-address", origin)
                ui(app.pid, "connect-unchecked-http")
                ui(app.pid, "connect-check-http")
                ui(app.pid, "connect-enter")
                wait_until(lambda: ui(app.pid, "window-focused", owner=remote_title),
                           "the new remote window coming forward")
                observe(remote_title, "remote", "empty")

            close(remote_title)
            launch(remote_args)
            observe(remote_title, "remote", "remote")
            close(local_title)
            launch(local_args)
            observe(local_title, "local", "local")
            close(remote_title)
            ui(app.pid, "close", owner=local_title)
            assert app.wait(timeout=35) == 0
        finally:
            if app.poll() is None:
                app.terminate()
                with contextlib.suppress(subprocess.TimeoutExpired):
                    app.wait(timeout=5)
            if app.poll() is None:
                app.kill()
                app.wait(timeout=5)
    opening = "remote" if remote_first else "local"
    print(f"Same-origin local and remote windows kept separate storage and cookies with {opening} first.")


def check_windows_local_save_drain(binary, address, preferences):
    local = LocalDrain(ENTRY)
    remote = Fixture(ENTRY)
    with (tempfile.TemporaryDirectory(prefix="torrplay-drain-") as directory,
          fixture_server("127.0.0.1", local) as (listen, _),
          fixture_server(address, remote, known_origins(preferences)) as (origin, _)):
        root = Path(directory)
        executable = stage(binary, root)
        (root / "local-drain").touch()
        env = dict(os.environ, TORRPLAY_LISTEN=listen.removeprefix("http://"),
                   TORRPLAY_SMOKE_FIXTURE_PID=str(os.getpid()),
                   TORRPLAY_SETTINGS_FILE=str(root / "unused.env"),
                   TORRPLAY_FIXTURE_PYTHON=sys.executable,
                   TORRPLAY_FIXTURE_SCRIPT=str(HERE / "remote_playback_fixture.py"),
                   TORRPLAY_FIXTURE_ROOT=str(root))
        app = subprocess.Popen([str(executable)], env=env)
        local_title = "TorrPlay Client"
        remote_title = http_title(origin)
        try:
            wait_until(lambda: local.ready.is_set() or local.launch_error, "the local player controls")
            assert not local.launch_error, local.launch_error
            subprocess.run([str(executable)], env=env, check=True, timeout=10)
            wait_until(lambda: ui(app.pid, "window-focused", owner=local_title), "the local window gaining focus")
            ui(app.pid, "local-player-play", owner=local_title)
            wait_until(lambda: local.started.is_set() or local.launch_error, "the local TorrPlayer")
            assert not local.launch_error, local.launch_error
            ui(app.pid, "close", owner=local_title)
            assert local.saving.wait(8), local.errors
            subprocess.run([str(executable), "--server", origin, "--allow-lan-http"],
                           env=env, check=True, timeout=5)
            assert not remote.probed.wait(1), "the connection probed while the final save was still blocked"
            local.release.set()
            wait_until(lambda: remote.browser, "the remote page after the local save")
            assert local.changes == [42], local.changes
            assert remote.requests.count("GET /api/v1") == 1, remote.requests
            ui(app.pid, "close", owner=remote_title)
            assert app.wait(timeout=15) == 0
        finally:
            local.release.set()
            if app.poll() is None:
                app.terminate()
                app.wait(timeout=5)


def main(binary, bundled=None, *, preferences, address, conflict=False, caption_only=False):
    with tempfile.TemporaryDirectory(prefix="torrplay-remote-") as directory, contextlib.ExitStack() as local_service:
        root = Path(directory)
        executable = stage(binary, root, bundled)
        media = [(HERE / f"fixtures/remote-episode-{index}.webm").read_bytes()
                 for index in (1, 2)] if bundled else None
        fixture = Fixture(ENTRY, media, late_navigation=bundled is None and not caption_only)
        fixture.drop_next_checkpoint = bundled is not None and not conflict
        probe = video_probe(root) if bundled else None
        try:
            server = new_fixture_server(address, fixture, known_origins(preferences))
        except OSError as error:
            raise RuntimeError(f"could not bind the fixture to local address {address}: {error}") from error
        with server:
            thread = threading.Thread(target=server.serve_forever)
            thread.start()
            try:
                origin = f"http://{address}:{server.server_port}"
                env = dict(os.environ, TORRPLAY_FIXTURE_PYTHON=sys.executable,
                           TORRPLAY_FIXTURE_SCRIPT=str(HERE / "remote_playback_fixture.py"),
                           TORRPLAY_FIXTURE_ROOT=str(root))
                if bundled is None:
                    if WINDOWS:
                        local_fixture = Fixture(ENTRY, language_switch=caption_only)
                        listen, _ = local_service.enter_context(fixture_server("127.0.0.1", local_fixture))
                        env.update(TORRPLAY_LISTEN=listen.removeprefix("http://"),
                                   TORRPLAY_SMOKE_FIXTURE_PID=str(os.getpid()),
                                   TORRPLAY_SETTINGS_FILE=str(root / "unused.env"))
                        local_args = []
                        local_title = "TorrPlay Client"
                    else:
                        local_args = ["--listen", "127.0.0.1:0", "--data-dir", str(root / "service"),
                                      "--no-dht", "--peer-port", "0"]
                        local_title = "TorrPlay"
                app = subprocess.Popen([str(executable), "--server", origin, "--allow-lan-http"], env=env)
                try:
                    wait_until(lambda: fixture.browser or app.poll() is not None, "the remote Watch route")
                    if app.poll() is not None:
                        raise RuntimeError(f"desktop exited with status {app.returncode}")
                    check_ipc(fixture, root)
                    owner = http_title(origin)
                    if caption_only:
                        def check_menu(title, language="english"):
                            wait_until(lambda: ui(app.pid, "menu-" + language, origin, owner=title),
                                       f"{language} menu on {title}")

                        def close_caption_case(title):
                            ui(app.pid, "system-caption-close", owner=title)
                            assert app.wait(timeout=20) == 0

                        # Let each window own the desktop while testing its native controls.
                        check_menu(owner)
                        ui(app.pid, "menu-help", owner=owner)
                        ui(app.pid, "system-caption-check", owner=owner)
                        close_caption_case(owner)
                        app = subprocess.Popen([str(executable), *local_args], env=env)
                        check_menu(local_title)
                        ui(app.pid, "menu-help", owner=local_title)
                        ui(app.pid, "system-caption-check", owner=local_title)
                        for language in ("russian", "english", "russian"):
                            ui(app.pid, "switch-language", owner=local_title)
                            check_menu(local_title, language)
                        close_caption_case(local_title)

                        app = subprocess.Popen(
                            [str(executable), "--server", origin, "--allow-lan-http"], env=env)
                        russian_title = http_title(origin, "Соединение без шифрования")
                        check_menu(russian_title, "russian")
                        close_caption_case(russian_title)

                        app = subprocess.Popen([str(executable), *local_args], env=env)
                        check_menu(local_title)
                        close_caption_case(local_title)
                        return
                    if WINDOWS and bundled:
                        wait_until(lambda: ui(app.pid, "menu-english", origin, owner=owner), "the remote File menu")
                    if not bundled:
                        check_later_navigation(app.pid, origin, fixture, preferences)
                        subprocess.run([str(executable), *local_args], env=env, check=True, timeout=20)
                        wait_until(lambda: ui(app.pid, "window-exists", owner=local_title),
                                   "the local window that owns the server picker")
                        with fixture_server(address, Fixture(ENTRY), known_origins(preferences)) as (alternate, alternate_fixture):
                            check_connect_dialog(app.pid, local_title, origin, preferences,
                                                 fixture, alternate, alternate_fixture,
                                                 lambda: subprocess.run(
                                                     [str(executable), "--server", origin, "--allow-lan-http"],
                                                     env=env, check=True, timeout=20))
                        ui(app.pid, "close", owner=local_title)
                        wait_until(lambda: not ui(app.pid, "window-exists", owner=local_title),
                                   "the local window closing before playback")
                    wait_for_play_control(fixture, "the in-page Play control")
                    ui(app.pid, "page-play", owner=owner)
                    wait_until(lambda: fixture.exchanges or fixture.errors, "the page's grant exchange")
                    assert not fixture.errors, fixture.errors
                    assert fixture.exchanges == 1
                    assert not fixture.signed_in and not fixture.requested_profiles
                    if WINDOWS:
                        assert (root / "remote-ipc-top-received").exists()
                    try:
                        if probe is not None:
                            probe.owner_pid = wait_until(
                                lambda: companion_pid(app.pid), "the companion started by this desktop",
                            )
                        if conflict:
                            check_conflict_close(app, probe, fixture, origin)
                        elif probe is not None:
                            before_close = check_rendered_playback(probe, fixture)
                            close_writes = len(fixture.changes)
                        else:
                            player_log = root / "player.stderr"
                            wait_until(lambda: (root / "companion-ready").exists()
                                       or fixture.errors or player_log.exists() and player_log.stat().st_size,
                                       "profile resume and both episode switches")
                            assert not player_log.exists() or not player_log.read_text(), player_log.read_text()
                        assert not fixture.errors, fixture.errors
                        # The bridge rejects outstanding options polls once close
                        # starts, before the final save and credential revocation.
                        fixture.window_closing = True
                        ui(app.pid, "close", owner=owner)
                        wait_until(lambda: fixture.revoked, "native credential revocation")
                        assert app.wait(timeout=20) == 0
                        check_ipc(fixture, root)
                        if not conflict and probe is None:
                            assert fixture.changes == [(0, 23, True), (1, 52, False), (0, 29, True)], fixture.changes
                        elif not conflict:
                            closing = fixture.changes[close_writes:]
                            assert closing and closing[-1][0] == 0 and closing[-1][2], closing
                            assert closing[-1][1] > before_close + 0.5, (closing, before_close)
                            print("TorrPlayer displayed both episodes and saved progress after resume, switches, and close.")
                    except (AssertionError, RuntimeError) as failure:
                        raise RuntimeError(
                            f"{failure}; service requests: {fixture.requests}; saves: {fixture.changes}"
                        ) from failure
                    assert not fixture.errors, fixture.errors
                finally:
                    if app.poll() is None:
                        app.terminate()
                        with contextlib.suppress(subprocess.TimeoutExpired):
                            app.wait(timeout=5)
                    if app.poll() is None:
                        app.kill()
                        app.wait(timeout=5)
            finally:
                server.shutdown()
                thread.join(5)


@contextlib.contextmanager
def smoke_language():
    directory = (Path(os.environ["LOCALAPPDATA"]) / "org.torrplay.client" if WINDOWS else
                 Path.home() / "Library/Application Support/org.torrplay.desktop")
    path = directory / "client-language"
    original = path.read_bytes() if path.exists() else None
    path.unlink(missing_ok=True)
    try:
        yield
    finally:
        if original is None:
            path.unlink(missing_ok=True)
        else:
            path.write_bytes(original)


if __name__ == "__main__":
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("desktop", type=Path)
    args.add_argument("--bundled", type=Path, help="Windows TorrPlayer runtime directory or macOS TorrPlayer.app")
    caption = args.add_mutually_exclusive_group()
    caption.add_argument("--caption-only", action="store_true", help="Run just the Windows caption checks")
    caption.add_argument("--skip-caption", action="store_true", help="Run Windows protocol checks without the caption checks")
    args.add_argument(
        "--fixture-ipv4", type=private_ipv4, metavar="ADDRESS",
        help="Bind the fixture to this local RFC 1918 IPv4 address instead of detecting one from the route.",
    )
    args.add_argument(
        "--disposable-account", action="store_true", required=True,
        help="Confirm this is a disposable OS account. The test uses its real TorrPlay preferences.",
    )
    options = args.parse_args()
    if sys.platform not in ("win32", "darwin"):
        args.error("This smoke test requires Windows or macOS.")
    if options.caption_only and (not WINDOWS or options.bundled):
        args.error("--caption-only requires Windows and runs without --bundled.")
    if options.skip_caption and (not WINDOWS or options.bundled):
        args.error("--skip-caption requires Windows and runs without --bundled.")
    settings_path = disposable_account_settings()
    binary = options.desktop.resolve()
    bundled = options.bundled.resolve() if options.bundled else None
    address = options.fixture_ipv4 or private_address()
    with smoke_language():
        if WINDOWS and not bundled and not options.skip_caption:
            main(binary, preferences=settings_path, address=address, caption_only=True)
        if not options.caption_only:
            main(binary, bundled, preferences=settings_path, address=address)
            if bundled:
                main(binary, bundled, preferences=settings_path, address=address, conflict=True)
            else:
                for remote_first in (False, True):
                    check_storage_isolation(binary, address, settings_path, remote_first=remote_first)
                if WINDOWS:
                    check_windows_local_save_drain(binary, address, settings_path)
