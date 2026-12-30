#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Drives a built desktop application on a virtual display.

Run it as `dbus-run-session -- python3 tests/smoke.py PATH_TO_BINARY`. It uses a
private home, a stand-in for `xdg-open`, and invented data, so nothing reaches the
desktop it runs on. It closes windows with the message a window manager sends, since
WebDriver ending its session kills the application instead of closing it. It needs
Xvfb, WebKitWebDriver, libX11, libxdo, and PyGObject with GTK 3, which drags a file
from a window of its own.
"""

import contextlib
import ctypes
import ctypes.util
import glob
import hashlib
import http.server
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request

BINARY = ""
DISPLAY = ":99"
PORT = 18642
ORIGIN = f"http://127.0.0.1:{PORT}"
DRIVER_PORT = 14444
WATCH = "/demo/watch/trr_aaaaaaaaaaaaaaaaaaaaaaaaa1/fil_aaaaaaaaaaaaaaaaaaaaaa1003"
TITLE_PLAYER_CHOOSER = "//section[@data-hero]//button[@popovertarget]"
WATCH_PLAYER_CHOOSER = "//main//button[@popovertarget and not(ancestor::media-error-dialog)]"
WATCH_PLAYER_MENU = WATCH_PLAYER_CHOOSER + "/following-sibling::ul[@popover]"
READY_SECONDS = 60
# Longer than the application's own limit on shutting down.
STOP_SECONDS = 50


class XEvent(ctypes.Structure):
    _fields_ = [
        ("type", ctypes.c_int),
        ("serial", ctypes.c_ulong),
        ("send_event", ctypes.c_int),
        ("display", ctypes.c_void_p),
        ("window", ctypes.c_ulong),
        ("message_type", ctypes.c_ulong),
        ("format", ctypes.c_int),
        ("data", ctypes.c_long * 5),
        ("padding", ctypes.c_long * 12),
    ]


class XWindowAttributes(ctypes.Structure):
    _fields_ = [
        ("x", ctypes.c_int),
        ("y", ctypes.c_int),
        ("width", ctypes.c_int),
        ("height", ctypes.c_int),
        ("border_width", ctypes.c_int),
        ("depth", ctypes.c_int),
        ("visual", ctypes.c_void_p),
        ("root", ctypes.c_ulong),
        ("window_class", ctypes.c_int),
        ("bit_gravity", ctypes.c_int),
        ("win_gravity", ctypes.c_int),
        ("backing_store", ctypes.c_int),
        ("backing_planes", ctypes.c_ulong),
        ("backing_pixel", ctypes.c_ulong),
        ("save_under", ctypes.c_int),
        ("colormap", ctypes.c_ulong),
        ("map_installed", ctypes.c_int),
        ("map_state", ctypes.c_int),
        ("all_event_masks", ctypes.c_long),
        ("your_event_mask", ctypes.c_long),
        ("do_not_propagate_mask", ctypes.c_long),
        ("override_redirect", ctypes.c_int),
        ("screen", ctypes.c_void_p),
    ]


def check_dock_icon(environment, window, desktop_id, artwork):
    import gi

    gi.require_version("GdkPixbuf", "2.0")
    from gi.repository import GdkPixbuf

    # Request the raw ARGB values instead of xprop's text rendering of the icon.
    properties = subprocess.check_output(
        ["xprop", "-id", str(window), "-len", "262144", "WM_CLASS", "32x", "_NET_WM_ICON"],
        env={**environment.variables, "LC_ALL": "C"}, text=True, timeout=5,
    )
    if f'WM_CLASS(STRING) = "{desktop_id}", "{desktop_id}"' not in properties:
        raise AssertionError(f"Wrong dock identity for {desktop_id}: {properties[:150]}")
    icon = GdkPixbuf.Pixbuf.new_from_file(str(Path(__file__).resolve().parents[1] / "icons" / artwork))
    if icon.get_width() > 128:
        icon = icon.scale_simple(128, 128, GdkPixbuf.InterpType.BILINEAR)
    expected = [128, 128]
    expected.extend(
        (a << 24) | (r << 16) | (g << 8) | b
        for r, g, b, a in struct.iter_unpack("4B", icon.get_pixels())
    )
    raw = properties.partition("_NET_WM_ICON(CARDINAL) = ")[2]
    if not raw or [int(value, 16) for value in raw.split(",")] != expected:
        raise AssertionError(f"{desktop_id} does not display the 128×128 {artwork} icon")


class Windows:
    """The top-level windows on the virtual display, through libX11."""

    CLIENT_MESSAGE = 33
    IS_VIEWABLE = 2

    def __init__(self):
        x11 = ctypes.CDLL(ctypes.util.find_library("X11"))
        x11.XOpenDisplay.restype = ctypes.c_void_p
        x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
        x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
        x11.XDefaultRootWindow.restype = ctypes.c_ulong
        x11.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
        x11.XInternAtom.restype = ctypes.c_ulong
        x11.XInternAtom.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int]
        window_list = ctypes.POINTER(ctypes.POINTER(ctypes.c_ulong))
        x11.XQueryTree.argtypes = [
            ctypes.c_void_p,
            ctypes.c_ulong,
            ctypes.POINTER(ctypes.c_ulong),
            ctypes.POINTER(ctypes.c_ulong),
            window_list,
            ctypes.POINTER(ctypes.c_uint),
        ]
        x11.XGetWMProtocols.argtypes = [
            ctypes.c_void_p,
            ctypes.c_ulong,
            window_list,
            ctypes.POINTER(ctypes.c_int),
        ]
        x11.XGetWindowAttributes.argtypes = [
            ctypes.c_void_p,
            ctypes.c_ulong,
            ctypes.POINTER(XWindowAttributes),
        ]
        x11.XSendEvent.argtypes = [
            ctypes.c_void_p,
            ctypes.c_ulong,
            ctypes.c_int,
            ctypes.c_long,
            ctypes.POINTER(XEvent),
        ]
        x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
        # A window can go between listing it and asking about it, and Xlib's own
        # handler then ends the process; such a window is simply not listed.
        handler = ctypes.CFUNCTYPE(ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p)
        x11.XSetErrorHandler.argtypes = [ctypes.c_void_p]
        x11.XSetErrorHandler.restype = ctypes.c_void_p
        self._ignore_errors = handler(lambda _display, _event: 0)
        self._previous_error_handler = x11.XSetErrorHandler(self._ignore_errors)
        self.x11 = x11
        self.display = x11.XOpenDisplay(DISPLAY.encode())
        self.protocols = x11.XInternAtom(self.display, b"WM_PROTOCOLS", 0)
        self.delete = x11.XInternAtom(self.display, b"WM_DELETE_WINDOW", 0)

    def close_display(self):
        self.x11.XCloseDisplay(self.display)
        self.x11.XSetErrorHandler(self._previous_error_handler)

    def _children(self, window):
        root = ctypes.c_ulong()
        parent = ctypes.c_ulong()
        children = ctypes.POINTER(ctypes.c_ulong)()
        count = ctypes.c_uint()
        if not self.x11.XQueryTree(
            self.display,
            window,
            ctypes.byref(root),
            ctypes.byref(parent),
            ctypes.byref(children),
            ctypes.byref(count),
        ):
            return []
        found = []
        for index in range(count.value):
            found.append(children[index])
            found.extend(self._children(children[index]))
        return found

    def closable(self):
        """The visible windows that take the close message."""
        self.x11.XSync(self.display, 0)
        found = []
        for window in self._children(self.x11.XDefaultRootWindow(self.display)):
            # GTK can advertise WM_DELETE_WINDOW before showing its title bar and window.
            attributes = XWindowAttributes()
            if (
                not self.x11.XGetWindowAttributes(self.display, window, ctypes.byref(attributes))
                or attributes.map_state != self.IS_VIEWABLE
            ):
                continue
            protocols = ctypes.POINTER(ctypes.c_ulong)()
            count = ctypes.c_int()
            if self.x11.XGetWMProtocols(
                self.display, window, ctypes.byref(protocols), ctypes.byref(count)
            ) and any(protocols[index] == self.delete for index in range(count.value)):
                found.append(window)
        return found

    def close_all(self):
        windows = self.closable()
        for window in windows:
            self.close(window)
        return len(windows)

    def process_id(self, window):
        library = ctypes.CDLL("libxdo.so.3")
        library.xdo_new.argtypes = [ctypes.c_char_p]
        library.xdo_new.restype = ctypes.c_void_p
        library.xdo_get_pid_window.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
        library.xdo_get_pid_window.restype = ctypes.c_int
        library.xdo_free.argtypes = [ctypes.c_void_p]
        xdo = library.xdo_new(DISPLAY.encode())
        if not xdo:
            raise AssertionError("could not open the virtual display to read the window PID")
        try:
            return library.xdo_get_pid_window(xdo, window)
        finally:
            library.xdo_free(xdo)

    def close(self, window):
        event = XEvent(
            type=self.CLIENT_MESSAGE,
            window=window,
            message_type=self.protocols,
            format=32,
        )
        event.data[0] = self.delete
        self.x11.XSendEvent(self.display, window, 0, 0, ctypes.byref(event))
        self.x11.XSync(self.display, 0)


# The other side of a real file drop: a small window that offers a file by dragging.
DRAG_SOURCE = """
import sys

import gi

gi.require_version("Gdk", "3.0")
gi.require_version("Gtk", "3.0")
from gi.repository import Gdk, Gtk

uri = sys.argv[1]
window = Gtk.Window(type=Gtk.WindowType.POPUP)
window.move(1000, 600)
window.set_default_size(200, 150)
box = Gtk.EventBox()
box.drag_source_set(
    Gdk.ModifierType.BUTTON1_MASK,
    [Gtk.TargetEntry.new("text/uri-list", 0, 0)],
    Gdk.DragAction.COPY,
)
box.connect("drag-data-get", lambda _w, _c, data, _i, _t: data.set_uris([uri]))
window.add(box)
window.show_all()
print("ready", flush=True)
Gtk.main()
"""

NATIVE_BUTTON_ACTION = """
import sys
import time

import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi, GLib

def find(node, predicate, depth):
    if node is None or not depth:
        return None
    if predicate(node):
        return node
    for index in range(node.get_child_count()):
        match = find(node.get_child_at_index(index), predicate, depth - 1)
        if match is not None:
            return match
    return None

Atspi.init()
desktop = Atspi.get_desktop(0)
for _ in range(30):
    for index in range(desktop.get_child_count()):
        app = desktop.get_child_at_index(index)
        try:
            for child in range(app.get_child_count()):
                window = app.get_child_at_index(child)
                if len(sys.argv) == 2:
                    if find(window, lambda item: (item.get_name() or "").startswith(sys.argv[1]), 6):
                        raise SystemExit(0)
                elif not sys.argv[1] or window.get_name() == sys.argv[1]:
                    button = find(window, lambda item: item.get_role() == Atspi.Role.PUSH_BUTTON
                                  and item.get_name() in sys.argv[2:], 6)
                    if button is not None and button.get_action_iface().do_action(0):
                        raise SystemExit(0)
        except GLib.Error:
            continue
    time.sleep(0.2)
raise SystemExit("could not find the requested native dialog text or activate the button")
"""


def bencode(value):
    if isinstance(value, int):
        return b"i%de" % value
    if isinstance(value, list):
        return b"l" + b"".join(map(bencode, value)) + b"e"
    if isinstance(value, str):
        value = value.encode()
    if isinstance(value, bytes):
        return b"%d:%s" % (len(value), value)
    return (
        b"d"
        + b"".join(bencode(key) + bencode(value[key]) for key in sorted(value))
        + b"e"
    )


def write_torrent(directory, name):
    """Writes a torrent file of a file called `name`, and returns its path."""
    info = {
        "name": name,
        "length": 16384,
        "piece length": 16384,
        "pieces": hashlib.sha1(name.encode()).digest(),
    }
    path = os.path.join(directory, f"{name}.torrent")
    with open(path, "wb") as file:
        file.write(bencode({"announce": "http://127.0.0.1:1/announce", "info": info}))
    return path


@contextlib.contextmanager
def local_tracker(seeder_port):
    """Announce the single local seeder in compact BitTorrent form."""
    class Tracker(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path.partition("?")[0] != "/announce":
                self.send_error(404)
                return
            peer = socket.inet_aton("127.0.0.1") + struct.pack(">H", seeder_port)
            body = bencode({"interval": 10, "peers": peer})
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_):
            pass

    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Tracker) as server:
        worker = threading.Thread(target=server.serve_forever)
        worker.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}/announce"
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
    return bencode({
        "announce": announce,
        "info": {
            "name": media.name,
            "length": len(payload),
            "piece length": piece_length,
            "pieces": pieces,
            "private": 1,
        },
    })


def upload_metainfo(metainfo, credential=None):
    boundary = "torrplay-player-test"
    form = (
        f"--{boundary}\r\nContent-Disposition: form-data; name=\"metainfo\"; "
        "filename=\"sample.torrent\"\r\nContent-Type: application/x-bittorrent\r\n\r\n"
    ).encode() + metainfo + f"\r\n--{boundary}--\r\n".encode()
    headers = {"Content-Type": f"multipart/form-data; boundary={boundary}"}
    if credential:
        headers["Authorization"] = f"Bearer {credential}"
    request = urllib.request.Request(ORIGIN + "/api/v1/torrents", data=form, headers=headers)
    with urllib.request.urlopen(request, timeout=10) as response:
        return json.load(response)


def drag(start, end):
    """Presses the mouse at `start`, moves in steps, and lets go at `end`."""
    xdo_library = ctypes.CDLL("libxdo.so.3")
    xdo_library.xdo_new.restype = ctypes.c_void_p
    xdo_library.xdo_new.argtypes = [ctypes.c_char_p]
    xdo_library.xdo_move_mouse.argtypes = [
        ctypes.c_void_p,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_int,
    ]
    xdo_library.xdo_mouse_down.argtypes = [
        ctypes.c_void_p,
        ctypes.c_ulong,
        ctypes.c_int,
    ]
    xdo_library.xdo_mouse_up.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int]
    xdo = xdo_library.xdo_new(DISPLAY.encode())
    xdo_library.xdo_move_mouse(xdo, *start, 0)
    time.sleep(0.3)
    xdo_library.xdo_mouse_down(xdo, 0, 1)
    time.sleep(0.2)
    steps = 20
    for step in range(1, steps + 1):
        xdo_library.xdo_move_mouse(
            xdo,
            start[0] + (end[0] - start[0]) * step // steps,
            start[1] + (end[1] - start[1]) * step // steps,
            0,
        )
        time.sleep(0.05)
    time.sleep(0.5)
    xdo_library.xdo_mouse_up(xdo, 0, 1)


def press_native_key(window, key):
    """Sends a key to a native window outside WebDriver's web view."""
    library = ctypes.CDLL("libxdo.so.3")
    library.xdo_new.argtypes = [ctypes.c_char_p]
    library.xdo_new.restype = ctypes.c_void_p
    library.xdo_focus_window.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
    library.xdo_send_keysequence_window.argtypes = [
        ctypes.c_void_p, ctypes.c_ulong, ctypes.c_char_p, ctypes.c_int,
    ]
    library.xdo_free.argtypes = [ctypes.c_void_p]
    xdo = library.xdo_new(DISPLAY.encode())
    if not xdo:
        raise AssertionError("could not open the virtual display for keyboard input")
    try:
        if library.xdo_focus_window(xdo, window) != 0:
            raise AssertionError("could not focus the native dialog")
        if library.xdo_send_keysequence_window(xdo, 0, key.encode(), 10000) != 0:
            raise AssertionError(f"could not send {key} to the native dialog")
    finally:
        library.xdo_free(xdo)


def wait_until(check, seconds, what, *, interval=0.2):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(interval)
    raise AssertionError(f"timed out waiting for {what}")


def listening():
    with socket.socket() as probe:
        return probe.connect_ex(("127.0.0.1", PORT)) == 0


class Environment:
    """A private home and data directory, and the environment to run in them."""

    def __init__(self):
        self.root = tempfile.mkdtemp(prefix="torrplay-desktop-smoke-")
        self.binary = BINARY
        self.home = os.path.join(self.root, "home")
        self.data = os.path.join(self.root, "data")
        # What only this environment's processes carry on their command lines.
        self.marker = self.data
        self.opened = os.path.join(self.root, "opened.log")
        stubs = os.path.join(self.root, "bin")
        os.makedirs(self.home)
        os.makedirs(stubs)
        stub = os.path.join(stubs, "xdg-open")
        with open(stub, "w", encoding="utf-8") as file:
            file.write(f'#!/bin/sh\necho "$@" >> "{self.opened}"\n')
        os.chmod(stub, stat.S_IRWXU)
        self.variables = {
            **os.environ,
            "DISPLAY": DISPLAY,
            "GDK_BACKEND": "x11",
            # WebKit GPU workers can still write to the temporary home after exit.
            "MESA_SHADER_CACHE_DISABLE": "true",
            "HOME": self.home,
            "XDG_CONFIG_HOME": os.path.join(self.home, ".config"),
            "XDG_DATA_HOME": os.path.join(self.home, ".local", "share"),
            "XDG_CACHE_HOME": os.path.join(self.home, ".cache"),
            "PATH": stubs + os.pathsep + os.environ["PATH"],
        }
        self.variables.pop("WAYLAND_DISPLAY", None)
        self.arguments = [
            "--data-dir",
            self.data,
            "--download-dir",
            os.path.join(self.data, "downloads"),
            "--listen",
            f"127.0.0.1:{PORT}",
            "--peer-port",
            "27913",
            "--no-dht",
        ]

    def start(self, extra_arguments=()):
        return subprocess.Popen(
            [self.binary, *self.arguments, *extra_arguments],
            env=self.variables,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

    def log_messages(self):
        path = os.path.join(self.data, "logs", "torrplay.jsonl")
        with open(path, encoding="utf-8") as file:
            return [json.loads(line)["message"] for line in file]

    def opened_links(self):
        if not os.path.exists(self.opened):
            return []
        with open(self.opened, encoding="utf-8") as file:
            return file.read().splitlines()

    def downloads(self):
        return sorted(
            os.path.basename(path)
            for path in glob.glob(os.path.join(self.home, "Downloads", "*"))
        )

    def kill_processes(self):
        """Ends what this environment started, and no other copy of the application:
        only its processes carry its marker on their command lines. Waits until
        they are gone, not just the port, since one that still runs would take the next
        launch for a second one. Outright, since these tests' data does not matter."""
        pattern = re.escape(self.marker)
        subprocess.run(["pkill", "-KILL", "-f", pattern], check=False)
        wait_until(
            lambda: subprocess.run(
                ["pgrep", "-f", pattern], capture_output=True, check=False
            ).returncode
            != 0,
            20,
            "the application to end",
        )

    def remove(self):
        shutil.rmtree(self.root, ignore_errors=True)


class Driver:
    """A WebDriver session on the application in its window."""

    def __init__(self, environment, extra_arguments=(), *, isolate_process_group=False, help_viewer=False):
        self.environment = environment
        self.isolate_process_group = isolate_process_group
        self.help_viewer = help_viewer
        self.process = subprocess.Popen(
            ["WebKitWebDriver", f"--port={DRIVER_PORT}"],
            env={
                **environment.variables,
                "TAURI_AUTOMATION": "true",
                "TAURI_WEBVIEW_AUTOMATION": "true",
            },
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=isolate_process_group,
        )
        try:
            self._start_session(extra_arguments)
        except BaseException as startup_error:
            try:
                self.stop()
            except Exception as cleanup_error:
                startup_error.add_note(f"WebDriver cleanup failed: {cleanup_error}")
            raise

    def _start_session(self, extra_arguments):
        wait_until(self._driver_up, 20, "WebKitWebDriver")
        arguments = ["--offline-help"] if self.help_viewer else [*self.environment.arguments, *extra_arguments]
        created = self._call(
            "POST",
            "/session",
            {
                "capabilities": {
                    "alwaysMatch": {
                        "browserName": "wry",
                        "webkitgtk:browserOptions": {
                            "binary": os.path.abspath(self.environment.binary),
                            "args": arguments,
                        },
                    }
                }
            },
            READY_SECONDS,
        )
        self.session = f"/session/{created['sessionId']}"
        # WebDriver can attach to the blank document while the window starts.
        # Wait for the initial app page before a test tries to navigate away from it.
        ready_script = (
            "return document.querySelector('.help-tools')?.hidden === false"
            if self.help_viewer else
            "return location.origin === arguments[0] && document.readyState === 'complete'"
        )
        wait_until(
            lambda: self.script(
                ready_script,
                ORIGIN,
            ),
            READY_SECONDS,
            "the application page",
        )

    def _driver_up(self):
        with socket.socket() as probe:
            return probe.connect_ex(("127.0.0.1", DRIVER_PORT)) == 0

    def _call(self, method, path, body=None, timeout=30):
        request = urllib.request.Request(
            f"http://127.0.0.1:{DRIVER_PORT}{path}",
            method=method,
            data=None if body is None else json.dumps(body).encode(),
            headers={"Content-Type": "application/json"},
        )
        try:
            with urllib.request.urlopen(request, timeout=timeout) as response:
                return json.load(response)["value"]
        except urllib.error.HTTPError as error:
            raise AssertionError(f"{path}: {error.read().decode()[:300]}") from error

    def script(self, code, *arguments):
        return self._call(
            "POST",
            f"{self.session}/execute/sync",
            {"script": code, "args": list(arguments)},
        )

    def wait_for_add_page(self, text):
        wait_until(
            lambda: self.script(
                "return location.pathname === '/add'"
                " && document.body.innerText.includes(arguments[0])",
                text,
            ),
            30,
            f"the Add page to show {text}",
        )

    def go(self, path):
        self._call("POST", f"{self.session}/url", {"url": ORIGIN + path})

    def sign_in(self, password):
        self.go("/sign-in")
        wait_until(
            lambda: self.script("return !!document.querySelector('input[type=password]')"),
            20,
            "the sign-in form",
        )
        self.script(
            "const input = document.querySelector('input[type=password]');"
            "input.value = arguments[0];"
            "input.dispatchEvent(new Event('input', {bubbles:true}));",
            password,
        )
        self.click("//button[normalize-space()='Sign in']")
        wait_until(
            lambda: self.script("return location.pathname !== '/sign-in'"),
            20,
            "the signed-in desktop",
        )

    def click(self, xpath):
        element = wait_until(
            lambda: self._find(xpath), 20, f"an element at {xpath}"
        )
        self._call("POST", f"{self.session}/element/{element}/click", {})

    def press_key(self, key):
        self._call("POST", f"{self.session}/actions", {
            "actions": [{
                "type": "key",
                "id": "keyboard",
                "actions": [
                    {"type": "keyDown", "value": key},
                    {"type": "keyUp", "value": key},
                ],
            }],
        })

    def _find(self, xpath):
        found = self._call(
            "POST",
            f"{self.session}/elements",
            {"using": "xpath", "value": xpath},
        )
        return next(iter(found[0].values())) if found else None

    def _stop_processes(self):
        try:
            if self.isolate_process_group:
                # The companion and renderer receive their inputs over pipes,
                # so they lack the data-directory marker used below.
                with contextlib.suppress(ProcessLookupError):
                    os.killpg(self.process.pid, signal.SIGKILL)
                self.process.wait(10)
            else:
                self.process.terminate()
                try:
                    self.process.wait(10)
                except subprocess.TimeoutExpired:
                    self.process.kill()
                    self.process.wait(10)
        finally:
            self.environment.kill_processes()

    def stop(self):
        self._stop_processes()
        wait_until(lambda: not listening(), STOP_SECONDS, "the port to be free")


class WindowTests(unittest.TestCase):
    """What the page does in the window, in one session, since starting one is slow."""

    @classmethod
    def setUpClass(cls):
        cls.environment = Environment()
        cls.driver = Driver(cls.environment)

    @classmethod
    def tearDownClass(cls):
        cls.driver.stop()
        cls.environment.remove()

    def test_opens_on_its_own_address(self):
        self.driver.go("/")
        self.assertEqual(self.driver.script("return location.origin"), ORIGIN)
        self.assertEqual(self.driver.script("return document.title"), "TorrPlay")

    def test_enter_can_reopen_the_torrent_picker_after_escape(self):
        driver = self.driver
        driver.go("/add")
        trigger = "//button[normalize-space()='Choose a file']"
        wait_until(lambda: driver._find(trigger), 20, "the torrent picker button")
        driver.script(
            "document.evaluate(arguments[0], document, null, XPathResult.FIRST_ORDERED_NODE_TYPE)"
            ".singleNodeValue.focus();",
            trigger,
        )
        windows = Windows()
        self.addCleanup(windows.close_display)
        before = set(windows.closable())

        def picker_windows():
            return set(windows.closable()) - before

        def open_picker():
            driver.press_key("\ue007")  # Enter in the WebDriver key table.
            opened = wait_until(picker_windows, 12, "the native torrent picker to open")
            self.assertEqual(len(opened), 1)
            return opened.pop()

        def cancel_picker(window):
            press_native_key(window, "Escape")
            wait_until(lambda: not picker_windows(), 12, "the native torrent picker to close")
            wait_until(
                lambda: driver._find(trigger + "[not(@disabled) and not(@aria-disabled='true')]"),
                12,
                "the picker button to become available again",
            )

        try:
            cancel_picker(open_picker())
            self.assertTrue(driver.script(
                "return document.activeElement === document.evaluate(arguments[0], document, null,"
                " XPathResult.FIRST_ORDERED_NODE_TYPE).singleNodeValue;",
                trigger,
            ), "Escape should return focus to the torrent picker button")
            cancel_picker(open_picker())
        finally:
            for window in picker_windows():
                press_native_key(window, "Escape")

    def test_plays_a_video(self):
        self.driver.go(WATCH)
        playing = wait_until(
            lambda: self.driver.script(
                "const video = document.querySelector('video');"
                "return video && !video.error && video.currentTime > 0"
                " ? video.currentTime : null"
            ),
            READY_SECONDS,
            "the video to play",
        )
        wait_until(
            lambda: self.driver.script(
                "return document.querySelector('video').currentTime"
            )
            > playing,
            20,
            "the video to move on",
        )

    def test_saves_downloads_under_new_names(self):
        self.driver.go("/settings/backup")
        for count in (1, 2):
            self.driver.click("//button[normalize-space()='Download']")
            wait_until(
                lambda: len(self.environment.downloads()) == count,
                20,
                f"download {count}",
            )
        names = self.environment.downloads()
        self.assertTrue(all(name.endswith(".zip") for name in names), names)
        self.assertEqual(len(set(names)), 2)

    def test_hands_other_addresses_to_the_system_and_refuses_the_rest(self):
        self.driver.go("/settings/stremio")
        self.driver.click("//a[starts-with(@href,'stremio:')]")
        for href in ("https://example.invalid/page", "file:///etc/hostname"):
            self.driver.script(
                "document.querySelector('#link')?.remove();"
                "const link = document.createElement('a');"
                "link.id = 'link'; link.href = arguments[0]; link.textContent = 'link';"
                "link.style = 'position:fixed;top:300px;left:300px;z-index:9999;"
                "font-size:40px';"
                "document.body.append(link);",
                href,
            )
            self.driver.click("//a[@id='link']")
            time.sleep(1)
            self.assertTrue(
                self.driver.script("return location.origin === arguments[0]", ORIGIN),
                href,
            )
        links = wait_until(
            lambda: len(self.environment.opened_links()) >= 2
            and self.environment.opened_links(),
            10,
            "the links to open",
        )
        self.assertEqual(links[0].split(":")[0], "stremio")
        self.assertEqual(links[1], "https://example.invalid/page")
        self.assertEqual(len(links), 2, "file: must not be opened")

    def drop(self, path):
        source = subprocess.Popen(
            [sys.executable, "-c", DRAG_SOURCE, f"file://{path}"],
            env=self.environment.variables,
            stdout=subprocess.PIPE,
            text=True,
        )
        try:
            self.assertEqual(source.stdout.readline().strip(), "ready")
            time.sleep(1)
            drag((1100, 675), (640, 400))
            time.sleep(1)
        finally:
            source.terminate()
            source.wait(10)
            source.stdout.close()

    def test_opens_a_dropped_torrent_file(self):
        path = write_torrent(self.environment.root, "Invented Dropped")
        self.driver.go("/library")
        time.sleep(1)
        self.drop(path)
        self.driver.wait_for_add_page("Invented Dropped")

    def test_ignores_any_other_dropped_file(self):
        path = os.path.join(self.environment.root, "invented.mkv")
        with open(path, "wb") as file:
            file.write(b"invented")
        self.driver.go("/library")
        time.sleep(1)
        self.drop(path)
        # As long as a torrent file is given to open, and the page must still be here.
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            self.assertEqual(self.driver.script("return location.pathname"), "/library")
            time.sleep(0.5)

    def test_says_why_another_dropped_file_cannot_be_added(self):
        path = os.path.join(self.environment.root, "invented.mkv")
        with open(path, "wb") as file:
            file.write(b"invented")
        self.driver.go("/add")
        time.sleep(1)
        self.drop(path)
        self.driver.wait_for_add_page("This torrent file could not be read.")

    def test_a_second_launch_opens_what_it_names(self):
        self.driver.go("/library")
        time.sleep(1)
        path = write_torrent(self.environment.root, "Invented Second")
        subprocess.run(
            [BINARY, *self.environment.arguments, path],
            env=self.environment.variables,
            timeout=20,
            check=True,
        )
        self.driver.wait_for_add_page("Invented Second")
        self.driver.go("/library")
        time.sleep(1)
        subprocess.run(
            [
                BINARY,
                *self.environment.arguments,
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Invented+Magnet",
            ],
            env=self.environment.variables,
            timeout=20,
            check=True,
        )
        self.driver.wait_for_add_page("Invented Magnet")

    def test_a_second_launch_leaves_the_first_running(self):
        second = subprocess.run(
            [BINARY, *self.environment.arguments],
            env=self.environment.variables,
            capture_output=True,
            timeout=20,
            check=False,
        )
        self.assertEqual(second.returncode, 0)
        self.assertEqual(self.driver.script("return 1"), 1)


class CommandLineTests(unittest.TestCase):
    """What needs no window."""

    def run_it(self, *arguments):
        return subprocess.run(
            [BINARY, *arguments], capture_output=True, text=True, timeout=20, check=False
        )

    def test_says_its_version_and_help(self):
        self.assertTrue(self.run_it("--version").stdout.startswith("torrplay-desktop "))
        shown = self.run_it("--help")
        self.assertEqual(shown.returncode, 0)
        self.assertTrue(shown.stdout.startswith("torrplay-desktop takes the options"))
        self.assertRegex(shown.stdout, r"--offline-help[^\n]+Use as the only argument\.")

    def test_refuses_other_commands(self):
        self.assertEqual(self.run_it("password", "remove").returncode, 2)
        self.assertEqual(self.run_it("--invented").returncode, 2)


def select_built_in_for_recovery(driver):
    action = (
        WATCH_PLAYER_CHOOSER
        + "/parent::div/parent::div/button[normalize-space()='Play' or normalize-space()='Resume']"
    )
    wait_until(
        lambda: driver._find(WATCH_PLAYER_CHOOSER + "[normalize-space()='TorrPlayer']"),
        15,
        "the watch chooser to show the active TorrPlayer",
    )
    direct = "//button[normalize-space()='Play in built-in player']"
    if driver._find(action) or driver._find(direct):
        raise AssertionError("playback was offered before a choice was made")
    driver.click(WATCH_PLAYER_CHOOSER)
    driver.click(WATCH_PLAYER_MENU + "//button[normalize-space()='Built-in player']")
    wait_until(lambda: driver._find(action), 15, "the selected built-in playback action")
    if driver._find(direct):
        raise AssertionError("the retired playback shortcut was shown alongside the selected action")
    return action


class PlayerTests(unittest.TestCase):
    """The standalone player chooser through the application's real IPC."""

    def setUp(self):
        self.environment = Environment()
        self.addCleanup(self.environment.remove)
        player = os.path.join(self.environment.root, "test-player")
        self.focus_requested = os.path.join(self.environment.root, "focus-requested")
        self.player_started = os.path.join(self.environment.root, "player-started")
        with open(player, "w", encoding="utf-8") as output:
            output.write(
                "#!/bin/sh\n"
                "IFS= read -r url\n"
                f'printf "%s" "${{TORRPLAY_BUFFER_PRESET-}}" > "{self.player_started}"\n'
                "printf '%s\\n' '{\"event\":\"position\",\"position\":1,\"duration\":100}'\n"
                "printf '%s\\n' '{\"event\":\"completed\",\"position\":100,\"duration\":100}'\n"
                f'if [ "$(head -c 1)" = f ]; then : > "{self.focus_requested}"; fi\n'
                "cat >/dev/null\n"
                "printf '%s\\n' '{\"event\":\"closed\",\"position\":1,\"duration\":100}'\n"
            )
        os.chmod(player, stat.S_IRWXU)
        self.environment.variables["TORRPLAY_GPUI_PLAYER"] = player

    def skip_external_preload(self, driver):
        # These synthetic torrents have metadata and no seeders.
        driver.click(
            "//dialog[@aria-labelledby='external-preloading']//button[normalize-space()='Play now']"
        )

    def upload_video(self, credential=None, episode_names=None):
        def ready():
            try:
                with urllib.request.urlopen(ORIGIN + "/readyz", timeout=5) as response:
                    return response.status == 200
            except urllib.error.HTTPError as error:
                if error.code != 503:
                    raise
                return False

        wait_until(ready, READY_SECONDS, "the standalone server to be ready")
        if episode_names:
            metainfo = bencode({
                "announce": "http://127.0.0.1:1/announce",
                "info": {
                    "name": "Invented Series",
                    "files": [{"length": 16384, "path": [name]} for name in episode_names],
                    "piece length": 16384,
                    "pieces": b"".join(hashlib.sha1(name.encode()).digest() for name in episode_names),
                },
            })
        else:
            path = write_torrent(self.environment.root, "Invented Player.mkv")
            with open(path, "rb") as source:
                metainfo = source.read()
        return upload_metainfo(metainfo, credential)

    def test_player_chooser_opens_over_the_title_card_and_restores_focus(self):
        driver = Driver(self.environment)
        try:
            torrent = self.upload_video(episode_names=["S01E01.mkv", "S01E02.mkv", "S01E03.mkv"])
            driver.go(f"/titles/{torrent['id']}")
            driver.click(TITLE_PLAYER_CHOOSER)
            wait_until(
                lambda: driver.script("return document.activeElement.textContent.trim() === 'Built-in player'"),
                10,
                "focus to enter the player chooser",
            )
            layout = driver.script("""
                const first = document.activeElement;
                const card = first.closest("section[data-hero]");
                const popup = first.closest("ul");
                const trigger = card.querySelector("button[aria-expanded='true']");
                const play = card.querySelector("[data-playback]");
                const rootSize = parseFloat(getComputedStyle(document.documentElement).fontSize);
                const options = Array.from(popup.querySelectorAll("button")).map(option => {
                    const { x, y, width, height } = option.getBoundingClientRect();
                    const centerY = y + height / 2;
                    return {
                        visible: option.contains(document.elementFromPoint(x + width / 2, centerY)),
                        beyondCard: centerY > card.getBoundingClientRect().bottom,
                        height: height / rootSize,
                    };
                });
                return {
                    options,
                    menuWidth: popup.getBoundingClientRect().width / rootSize,
                    leftOffset: popup.getBoundingClientRect().left - trigger.getBoundingClientRect().left,
                    sameActionHeight: trigger.offsetHeight === play.offsetHeight,
                };
            """)
            hits = layout["options"]
            self.assertTrue(any(hit["beyondCard"] for hit in hits), hits)
            self.assertTrue(all(hit["visible"] for hit in hits), hits)
            self.assertTrue(all(hit["height"] >= 2.75 for hit in hits), hits)
            self.assertAlmostEqual(layout["menuWidth"], 18.75, places=1)
            self.assertAlmostEqual(layout["leftOffset"], 0, delta=1)
            self.assertTrue(layout["sameActionHeight"], layout)
            driver._call("POST", f"{driver.session}/actions", {
                "actions": [{
                    "type": "key",
                    "id": "keyboard",
                    "actions": [
                        {"type": "keyDown", "value": "\ue00c"},
                        {"type": "keyUp", "value": "\ue00c"},
                    ],
                }],
            })
            wait_until(
                lambda: driver.script(
                    "return document.activeElement.matches('[data-hero] button[popovertarget]')"
                ),
                10,
                "Escape to return focus to the chooser trigger",
            )
            driver.click(TITLE_PLAYER_CHOOSER)
            driver.click("//ul[@popover]//button[normalize-space()='TorrPlayer']")
            driver.click("//a[@data-playback-choice]")
            self.skip_external_preload(driver)
            wait_until(
                lambda: os.path.isfile(self.player_started),
                10,
                "the chosen player to start",
            )
            self.assertFalse(driver.script(
                "return document.body.innerText.includes('The selected player could not start.')"
            ))
        finally:
            driver.stop()

    def test_escape_cancels_external_preload_without_leaving_watch(self):
        driver = Driver(self.environment)
        try:
            torrent = self.upload_video()
            driver.go("/titles/" + torrent["id"])
            watch = wait_until(
                lambda: driver.script(
                    "return document.querySelector('a[data-playback][data-focus-start]')?.pathname"
                ),
                15,
                "the Watch link",
            )
            driver.go(watch)
            driver.click("//*[@id='preloading']/../button[normalize-space()='Play now']")
            wait_until(
                lambda: driver.script("return !!document.querySelector('video')"),
                10,
                "the built-in video element",
            )
            chooser = wait_until(
                lambda: driver._find(WATCH_PLAYER_CHOOSER),
                10,
                "the Watch player chooser",
            )
            driver._call("POST", f"{driver.session}/element/{chooser}/value", {"text": "\ue007"})
            driver.click(WATCH_PLAYER_MENU + "//button[normalize-space()='TorrPlayer']")
            driver.click(
                WATCH_PLAYER_CHOOSER
                + "/parent::div/parent::div/button[normalize-space()='Play' or normalize-space()='Resume']"
            )

            dialog = "dialog[aria-labelledby='external-preloading']"
            wait_until(
                lambda: driver.script(
                    "return document.querySelector(arguments[0])?.contains(document.activeElement)",
                    dialog,
                ),
                10,
                "keyboard focus within the external preload screen",
            )
            driver._call("POST", f"{driver.session}/actions", {
                "actions": [{
                    "type": "key",
                    "id": "keyboard",
                    "actions": [
                        {"type": "keyDown", "value": "\ue00c"},
                        {"type": "keyUp", "value": "\ue00c"},
                    ],
                }],
            })
            wait_until(
                lambda: not driver.script("return !!document.querySelector(arguments[0])", dialog),
                10,
                "Escape to close the preload screen",
            )
            self.assertEqual(driver.script("return location.pathname"), watch)
            wait_until(
                lambda: driver.script(
                    "return window.__TORRPLAY_PLAYER_CHOICE__({action:'options'})"
                    ".then(options => !options.launch_pending);"
                ),
                10,
                "Escape to release the native launch reservation",
            )
            wait_until(
                lambda: driver.script(
                    "return document.activeElement.matches('main button[popovertarget]')"
                ),
                10,
                "Escape to restore focus to the Watch player chooser",
            )
            self.assertFalse(os.path.exists(self.player_started))
        finally:
            driver.stop()

    def test_window_close_saves_the_last_built_in_position(self):
        driver = Driver(self.environment)
        try:
            torrent = self.upload_video()
            with urllib.request.urlopen(ORIGIN + "/api/v1/profiles", timeout=10) as response:
                profile = next(item for item in json.load(response)["items"] if item["kind"] == "person")
            files = f"/api/v1/torrents/{torrent['id']}/files"
            with urllib.request.urlopen(ORIGIN + files, timeout=10) as response:
                file_id = json.load(response)["items"][0]["id"]
            target = dict(profile_id=profile["id"], torrent_id=torrent["id"], file_id=file_id)

            def bridge(action, **fields):
                return driver.script(
                    "return window.__TORRPLAY_PLAYER_CHOICE__(arguments[0]);",
                    dict(action=action, target=target, **fields),
                )

            writer = bridge("resume_built_in")["writer"]
            self.assertIsNotNone(writer)
            windows = Windows()
            self.addCleanup(windows.close_display)
            [main] = windows.closable()
            driver.script("""
                const [target, writer] = arguments;
                window.addEventListener("torrplay-close", () => {
                    window.__TORRPLAY_PLAYER_CHOICE__({
                        action: "save_built_in", target, writer, sequence: 1, terminal: true,
                        sample: {position_seconds: 42, duration_seconds: 100, viewed: false}
                    });
                }, {once: true});
            """, target, writer)
            windows.close(main)
            wait_until(lambda: not listening(), STOP_SECONDS, "the window to close")
        finally:
            driver.stop()

        reopened = Driver(self.environment)
        try:
            progress = f"/api/v1/profiles/{profile['id']}/torrents/{torrent['id']}/progress/{file_id}"
            with urllib.request.urlopen(ORIGIN + progress, timeout=10) as response:
                self.assertEqual(json.load(response)["position_seconds"], 42)
        finally:
            reopened.stop()

    def test_replay_close_delivered_before_completion_keeps_the_viewed_mark(self):
        driver = Driver(self.environment)
        try:
            torrent = self.upload_video()
            with urllib.request.urlopen(ORIGIN + "/api/v1/profiles", timeout=10) as response:
                profile = next(item for item in json.load(response)["items"] if item["kind"] == "person")
            files = f"/api/v1/torrents/{torrent['id']}/files"
            with urllib.request.urlopen(ORIGIN + files, timeout=10) as response:
                file_id = json.load(response)["items"][0]["id"]
            target = dict(profile_id=profile["id"], torrent_id=torrent["id"], file_id=file_id)

            def bridge(action, **fields):
                return driver.script(
                    "return window.__TORRPLAY_PLAYER_CHOICE__(arguments[0]);",
                    dict(action=action, target=target, **fields),
                )

            writer = bridge("resume_built_in")["writer"]
            self.assertIsNotNone(writer)
            preceding = dict(sequence=1, position_seconds=100, duration_seconds=100)
            sample = dict(position_seconds=5, duration_seconds=100, viewed=False)
            bridge("save_built_in", writer=writer, sequence=2, terminal=True, preceding=preceding, sample=sample)
            bridge("save_built_in", writer=writer, sequence=1, terminal=True,
                   sample=dict(sample, position_seconds=100))
            resumed = bridge("resume_built_in")["progress"]
            self.assertTrue(resumed["viewed"])
            self.assertEqual(resumed["position_seconds"], 5)
        finally:
            driver.stop()

    def test_built_in_writer_stops_after_a_competing_save(self):
        driver = Driver(self.environment)
        try:
            torrent = self.upload_video()
            with urllib.request.urlopen(ORIGIN + "/api/v1/profiles", timeout=10) as response:
                profile = next(item for item in json.load(response)["items"] if item["kind"] == "person")
            files = f"/api/v1/torrents/{torrent['id']}/files"
            with urllib.request.urlopen(ORIGIN + files, timeout=10) as response:
                file_id = json.load(response)["items"][0]["id"]
            target = dict(profile_id=profile["id"], torrent_id=torrent["id"], file_id=file_id)

            def bridge(action, **fields):
                return driver.script(
                    "return window.__TORRPLAY_PLAYER_CHOICE__(arguments[0]);",
                    dict(action=action, target=target, **fields),
                )

            writer = bridge("resume_built_in")["writer"]
            self.assertIsNotNone(writer)
            sample = dict(position_seconds=12, duration_seconds=100, viewed=False)
            # Simulate IPC delivering the final sample before an older periodic one.
            bridge("save_built_in", writer=writer, sequence=2, terminal=True, sample=sample)
            bridge("save_built_in", writer=writer, sequence=1, terminal=False,
                   sample=dict(sample, position_seconds=8))
            progress = f"/api/v1/profiles/{profile['id']}/torrents/{torrent['id']}/progress/{file_id}"
            with urllib.request.urlopen(ORIGIN + progress, timeout=10) as response:
                self.assertEqual(json.load(response)["position_seconds"], 12)
            update = urllib.request.Request(
                ORIGIN + progress, method="PUT", headers={"Content-Type": "application/json"},
                data=json.dumps(dict(sample, position_seconds=54)).encode(),
            )
            with urllib.request.urlopen(update, timeout=10):
                pass
            stale = bridge("save_built_in", writer=writer, sequence=3, terminal=True, sample=sample)
            self.assertIsNone(stale["writer"])
            resumed = bridge("resume_built_in")
            self.assertNotEqual(resumed["writer"], writer)
            self.assertEqual(resumed["progress"]["position_seconds"], 54)
        finally:
            driver.stop()

    def test_reloading_while_the_handoff_is_paused_keeps_playback_reserved(self):
        driver = Driver(self.environment)
        try:
            torrent = self.upload_video()
            with urllib.request.urlopen(ORIGIN + "/api/v1/profiles", timeout=10) as response:
                profile = next(item for item in json.load(response)["items"] if item["kind"] == "person")
            driver.go("/titles/" + torrent["id"])
            watch = wait_until(
                lambda: driver.script(
                    "return document.querySelector('a[data-playback][data-focus-start]')?.pathname"
                ),
                20,
                "the primary playback action",
            )
            driver.go(watch)
            wait_until(
                lambda: driver.script("return !!document.getElementById('preloading')"),
                15,
                "the original built-in preload",
            )
            driver.script("""
                const target = { profile_id: arguments[0], torrent_id: arguments[1], file_id: arguments[2] };
                const bridge = window.__TORRPLAY_PLAYER_CHOICE__;
                const button = document.createElement('button');
                button.id = 'pause-test-handoff';
                button.textContent = 'Pause test handoff';
                button.style = 'position:fixed; top:4px; left:4px; z-index:10000';
                button.onclick = async () => {
                    const launch = bridge.playbackAction();
                    const options = await bridge({ action: 'options' });
                    await launch({
                        action: 'launch', player: 'torrplay', generation: options.generation,
                        target, stopped_installed: false,
                    }, () => {
                        sessionStorage.setItem('test-handoff-paused', 'yes');
                        return new Promise(() => {});
                    });
                };
                document.body.append(button);
            """, profile["id"], torrent["id"], watch.rsplit("/", 1)[-1])
            driver.click("//button[@id='pause-test-handoff']")
            wait_until(
                lambda: driver.script("return sessionStorage.getItem('test-handoff-paused') === 'yes'"),
                10,
                "the launch to wait for the outgoing handoff",
            )
            self.assertFalse(os.path.exists(self.player_started))

            driver.go(watch)
            self.assertTrue(driver.script(
                "return window.__TORRPLAY_PLAYER_CHOICE__({action:'options'})"
                ".then(options => options.external && options.launch_pending);"
            ))
            wait_until(
                lambda: driver.script(
                    "return document.body.innerText.includes('Opening player…');"
                ),
                10,
                "the pending launch status on the reloaded watch page",
            )
            self.assertFalse(driver.script(
                "return Array.from(document.querySelectorAll('button:not(:disabled)')).some(button => "
                "['Play in built-in player', 'Play', 'Resume'].includes(button.textContent.trim()));"
            ), "the reloaded page must not offer a competing playback action")
            self.assertFalse(driver.script(
                "return !!document.querySelector('video, #preloading');"
            ), "reloading during the handoff must not start video or preload")
            self.assertTrue(driver.script(
                "return window.__TORRPLAY_PLAYER_CHOICE__({action:'stop', stopped_installed:false})"
                ".then(() => false, () => true);"
            ), "built-in playback must wait for the reserved launch")
            self.assertFalse(os.path.exists(self.player_started))

            self.assertFalse(driver.script(
                "return window.__TORRPLAY_PLAYER_CHOICE__({action:'invalidate'})"
                ".then(options => options.external || options.launch_pending);"
            ), "invalidating an abandoned reservation releases it")
            driver.go("/titles/" + torrent["id"])
            driver.click(TITLE_PLAYER_CHOOSER)
            driver.click("//ul[@popover]//button[normalize-space()='TorrPlayer']")
            driver.click("//a[@data-playback-choice]")
            self.skip_external_preload(driver)
            wait_until(
                lambda: os.path.exists(self.player_started),
                10,
                "a fresh external launch after clearing the abandoned reservation",
            )
        finally:
            driver.stop()

    def test_switching_episodes_saves_and_resumes_each_file(self):
        root = self.environment.root
        player = self.environment.variables["TORRPLAY_GPUI_PLAYER"]
        with open(player, "w", encoding="utf-8") as output:
            # The fixture uses the system Python even when the desktop was
            # started with the AppImage's private libraries.
            output.write(
                "#!/bin/sh\n"
                "unset LD_LIBRARY_PATH LD_PRELOAD\n"
                'exec /usr/bin/python3 -I "$0.py" 2>"$0.stderr"\n'
            )
        with open(player + ".py", "w", encoding="utf-8") as output:
            output.write(f"""
import json
import os
import sys
import time
from pathlib import Path

root = Path({root!r})
pipe = sys.stdin.buffer

def event(kind, sequence, position, **fields):
    print(json.dumps(dict(event=kind, sequence=sequence, position=position,
                          duration=100, **fields)), flush=True)

def read(command):
    actual = pipe.read(1)
    if actual != command:
        raise ValueError(f"expected {{command!r}}, received {{actual!r}}")
    if command in (b'b', b'l'):
        return json.loads(pipe.readline())

def record(name, load):
    load["url"], separator, query = load["url"].partition("?")
    assert separator and query.startswith("token=")
    (root / name).write_text(json.dumps(load))

pipe.readline()
event('position', 0, 1)
assert read(b'b') == dict(previous=False, next=True, season=1, number=2)
event('switch', 0, 11, direction='previous')
read(b'r')
event('switch', 0, 12, direction='next')
incoming = read(b'l')
record('incoming.json', incoming)
# A stale completion and a duplicate switch must never apply to the new file.
event('completed', 0, 100)
event('switch', 0, 95, direction='next')
event('position', 1, 22)
while not (root / 'go-back').exists():
    time.sleep(0.05)
event('switch', 1, 25, direction='previous')
previous = read(b'l')
(root / 'switching-player').write_text(str(os.getpid()))
record('previous.json', previous)
# The returning episode only reports completion after sign-out closes stdin.
pipe.read()
event('completed', 2, 100)
""")

        credential = None

        def request(path, payload=None, method="GET"):
            headers = {"Content-Type": "application/json"}
            if credential:
                headers["Authorization"] = f"Bearer {credential}"
            req = urllib.request.Request(
                ORIGIN + path,
                data=None if payload is None else json.dumps(payload).encode(),
                method=method,
                headers=headers,
            )
            with urllib.request.urlopen(req, timeout=10) as response:
                return json.load(response)

        driver = Driver(self.environment)
        try:
            password = "a synthetic episode test password"
            request("/api/v1/password", {"password": password, "revoke_access_tokens": True}, "PUT")
            credential = request(
                "/api/v1/access-tokens",
                {"password": password, "name": "episode observer", "scope": "api"},
                "POST",
            )["secret"]
            driver.sign_in(password)
            torrent = self.upload_video(
                credential, episode_names=["S02E01.mkv", "Trailer.mkv", "S01E02.mkv"]
            )
            files = f"/api/v1/torrents/{torrent['id']}/files"
            by_name = {item["path"][-1]: item["id"] for item in request(files)["items"]}
            first, second = by_name["S01E02.mkv"], by_name["S02E01.mkv"]
            profile = next(
                profile for profile in request("/api/v1/profiles")["items"]
                if profile["kind"] == "person"
            )
            progress = f"/api/v1/profiles/{profile['id']}/torrents/{torrent['id']}/progress/"
            request(progress + second, dict(position_seconds=22, duration_seconds=100, viewed=False), "PUT")
            driver.go("/settings/playback")
            driver.click("//*[@id='default-player']")
            driver.click("//*[@role='option' and normalize-space()='TorrPlayer']")
            wait_until(
                lambda: driver.script("return document.querySelector('#default-player')?.value === 'torrplay'"),
                15,
                "the saved player choice",
            )
            driver.go(f"/titles/{torrent['id']}")
            driver.click("//button[@id='season-tab-1']")
            driver.click(f"//li/a[@href='/watch/{torrent['id']}/{first}']")
            self.skip_external_preload(driver)

            def command(name):
                try:
                    with open(os.path.join(root, name), encoding="utf-8") as held:
                        return json.load(held)
                except (FileNotFoundError, json.JSONDecodeError):
                    return None

            try:
                incoming = wait_until(lambda: command("incoming.json"), 20, "the next episode command")
            except AssertionError as error:
                try:
                    with open(player + ".stderr", encoding="utf-8") as held:
                        diagnostic = held.read().strip()
                except FileNotFoundError:
                    diagnostic = "The fixture did not start."
                raise AssertionError(f"{error}\n{diagnostic}") from error
            self.assertTrue(incoming["url"].endswith(f"/{second}/content"))
            self.assertEqual(incoming["start_at"], 22)
            self.assertEqual(
                incoming["buttons"], {"previous": True, "next": False, "season": 2, "number": 1}
            )
            self.assertEqual(request(progress + first)["position_seconds"], 12)
            with open(os.path.join(root, "go-back"), "w", encoding="utf-8"):
                pass
            previous = wait_until(lambda: command("previous.json"), 20, "the previous episode command")
            self.assertTrue(previous["url"].endswith(f"/{first}/content"))
            self.assertEqual(previous["start_at"], 12)
            self.assertEqual(
                previous["buttons"], {"previous": False, "next": True, "season": 1, "number": 2}
            )
            saved = request(progress + second)
            self.assertFalse(saved["viewed"])
            self.assertEqual(saved["position_seconds"], 25)

            with open(os.path.join(root, "switching-player"), encoding="utf-8") as held:
                player_pid = int(held.read())
            driver.click("//button[@popovertarget='app-menu']")
            driver.click("//button[normalize-space()='Sign out']")
            wait_until(
                lambda: driver.script("return location.pathname === '/sign-in'"),
                10,
                "sign-out after canceling the switch",
            )
            self.assertFalse(os.path.exists(f"/proc/{player_pid}"))
            saved = request(progress + first)
            self.assertFalse(saved["viewed"])
            self.assertEqual(saved["position_seconds"], 12)
        finally:
            driver.stop()

    def test_a_reloaded_title_can_repeat_a_pending_one_time_torrplayer_choice(self):
        self.exercise_player_handoff("repeat")

    def test_sign_out_reaps_a_player_that_has_not_reported_ready(self):
        self.exercise_player_handoff("sign-out")

    def test_profile_change_reaps_an_active_player(self):
        self.exercise_player_handoff("profile")

    def test_credential_rotation_reaps_an_active_player(self):
        self.exercise_player_handoff("rotate")

    def test_missing_watch_target_offers_add(self):
        driver = Driver(self.environment)
        try:
            driver.go(f"/watch/trr_{'a' * 26}/fil_{'a' * 26}")
            driver.click("//a[normalize-space()='Add a torrent']")
            self.assertEqual(driver.script("return location.pathname"), "/add")
        finally:
            driver.stop()

    def exercise_player_handoff(self, change):
        environment = self.environment
        started = os.path.join(environment.root, "player-started")
        player = environment.variables["TORRPLAY_GPUI_PLAYER"]
        position = "printf '%s\\n' '{\"event\":\"position\",\"position\":1,\"duration\":100}'\n"
        ready_signal = os.path.join(environment.root, "report-ready")
        position_before_close = "" if change == "sign-out" else position
        if change == "repeat":
            position_before_close = (
                f'while [ ! -f "{ready_signal}" ]; do sleep 0.1; done\n'
                + position
                + f'if [ "$(head -c 1)" = f ]; then : > "{self.focus_requested}"; fi\n'
            )
        with open(player, "w", encoding="utf-8") as output:
            output.write(
                "#!/bin/sh\n"
                "IFS= read -r url\n"
                f'printf "%s" "$$" > "{started}"\n'
                + position_before_close
                + "cat >/dev/null\n"
                + (position if change == "sign-out" else "")
                + "printf '%s\\n' '{\"event\":\"completed\",\"position\":100,\"duration\":100}'\n"
            )
        password = "a synthetic test password"

        def send(path, payload=None, method="GET", credential=None):
            headers = {"Content-Type": "application/json"}
            if credential is not None:
                headers["Authorization"] = f"Bearer {credential}"
            request = urllib.request.Request(
                ORIGIN + path,
                data=json.dumps(payload).encode() if payload is not None else None,
                method=method,
                headers=headers,
            )
            with urllib.request.urlopen(request, timeout=10) as response:
                return json.load(response)

        driver = Driver(environment)
        try:
            send("/api/v1/password", {"password": password, "revoke_access_tokens": True}, "PUT")
            token = send(
                "/api/v1/access-tokens",
                {"password": password, "name": "player test", "scope": "api"},
                "POST",
            )
            driver.go("/sign-in")
            wait_until(
                lambda: driver.script("return !!document.querySelector('input[type=password]')"),
                20,
                "the sign-in form",
            )
            driver.script(
                "const input = document.querySelector('input[type=password]');"
                "input.value = arguments[0];"
                "input.dispatchEvent(new Event('input', {bubbles: true}));",
                password,
            )
            driver.click("//button[normalize-space()='Sign in']")
            wait_until(
                lambda: driver.script("return location.pathname !== '/sign-in'"),
                20,
                "the signed-in desktop",
            )
            torrent = self.upload_video(token["secret"])
            profile = next(
                profile for profile in send("/api/v1/profiles", credential=token["secret"])["items"]
                if profile["kind"] == "person"
            )
            if change == "profile":
                send("/api/v1/profiles", {"name": "Other viewer"}, "POST", token["secret"])
            driver.go(f"/titles/{torrent['id']}")
            driver.click(TITLE_PLAYER_CHOOSER)
            driver.click("//ul[@popover]//button[normalize-space()='TorrPlayer']")
            driver.click("//a[@data-playback-choice]")
            self.skip_external_preload(driver)
            wait_until(lambda: os.path.exists(started), 10, "the starting companion")
            with open(started, encoding="utf-8") as source:
                pid = int(source.read())
            if change in ("sign-out", "repeat"):
                watch = driver.script(
                    "return document.querySelector('a[data-playback][data-focus-start]')?.pathname"
                )
                self.assertTrue(watch, "the title offers a watch URL")
                driver.go(watch)
                wait_until(
                    lambda: driver.script(
                        "return document.body.innerText.includes('Opening player…');"
                    ),
                    7,
                    "the reloaded watch to show TorrPlayer startup",
                )
                wait_until(
                    lambda: driver._find(WATCH_PLAYER_CHOOSER + "[normalize-space()='TorrPlayer']"),
                    7,
                    "the watch chooser to show the starting TorrPlayer",
                )
                driver.click(WATCH_PLAYER_CHOOSER)
                self.assertIsNotNone(driver._find(
                    WATCH_PLAYER_MENU + "//button[@disabled and normalize-space()='Built-in player']"
                ))
                self.assertTrue(driver.script(
                    "return window.__TORRPLAY_PLAYER_CHOICE__({action:'stop', stopped_installed:false})"
                    ".then(() => false, () => true);"
                ), "a reloaded page cannot switch players while the launch is starting")
                self.assertTrue(os.path.exists(f"/proc/{pid}"))
                driver.go(f"/titles/{torrent['id']}")
                if change == "repeat":
                    driver.click(TITLE_PLAYER_CHOOSER)
                    self.assertIsNotNone(driver._find(
                        "//ul[@popover]//button[@disabled and normalize-space()='Built-in player']"
                    ))
                    driver.click("//ul[@popover]//button[normalize-space()='TorrPlayer']")
                    driver.click("//a[@data-playback-choice]")
                    open(ready_signal, "w", encoding="utf-8").close()
                    wait_until(
                        lambda: os.path.exists(self.focus_requested),
                        7,
                        "a repeated one-time chooser action to reach the starting companion",
                    )
                    with open(started, encoding="utf-8") as source:
                        self.assertEqual(int(source.read()), pid)
                    return
            else:
                wait_until(
                    lambda: driver.script("return !document.body.innerText.includes('Opening player…')"),
                    7,
                    "the companion to report ready",
                )
            if change == "rotate":
                rotated = "a replacement test password"
                old_id = driver.script("return JSON.parse(localStorage.getItem('torrplay.access-token'))?.id")
                driver.go("/settings/security")
                driver.click("//button[normalize-space()='Change password']")
                driver.script(
                    "const fields = document.querySelectorAll('form input[type=password]');"
                    "for (const [index, field] of fields.entries()) {"
                    "  field.value = arguments[index === 0 ? 0 : 1];"
                    "  field.dispatchEvent(new Event('input', {bubbles: true}));"
                    "}",
                    password,
                    rotated,
                )
                driver.click("//label[contains(., 'Sign out every device')]/input")
                driver.click("//button[@type='submit' and normalize-space()='Change password']")
                wait_until(
                    lambda: driver.script(
                        "const current = JSON.parse(localStorage.getItem('torrplay.access-token'))?.id;"
                        "return current && current !== arguments[0]",
                        old_id,
                    ),
                    15,
                    "the replacement sign-in",
                )
                token = send("/api/v1/access-tokens",
                             {"password": rotated, "name": "player observer", "scope": "api"}, "POST")
            else:
                driver.click("//button[@popovertarget='app-menu']")
                if change == "sign-out":
                    driver.click("//button[normalize-space()='Sign out']")
                    wait_until(
                        lambda: driver.script("return location.pathname === '/sign-in'"),
                        10,
                        "the signed-out desktop",
                    )
                else:
                    driver.click("//button[@id='app-menu-profile']")
                    driver.click("//*[@role='listbox' and @aria-label='Profile']"
                                 "//*[@role='option' and normalize-space()='Other viewer']")
                    wait_until(
                        lambda: driver.script(
                            "return document.querySelector('[popovertarget=app-menu]')"
                            "?.getAttribute('aria-label')?.includes('Other viewer')"
                        ),
                        10,
                        "the new profile",
                    )
            wait_until(lambda: not os.path.exists(f"/proc/{pid}"), 10, "the companion to be reaped")
            progress = send(
                f"/api/v1/profiles/{profile['id']}/torrents/{torrent['id']}/progress",
                credential=token["secret"],
            )
            self.assertEqual(progress["items"], [], "the old session cannot start a progress save")
        finally:
            if change == "repeat":
                open(ready_signal, "w", encoding="utf-8").close()
            driver.stop()

    def test_player_choice_is_local_and_updates_progress(self):
        driver = Driver(self.environment)
        try:
            driver.go("/settings/playback")
            driver.click("//button[@id='default-player']")
            driver.click("//*[@role='option' and normalize-space()='TorrPlayer']")
            wait_until(
                lambda: driver.script(
                    "return document.querySelector('#default-player')?.value === 'torrplay'"
                ),
                15,
                "the saved player choice",
            )
            driver.click("//summary[normalize-space()='Advanced']")
            driver.click("//button[@id='torrplayer-buffer']")
            driver.click("//*[@role='option' and starts-with(normalize-space(), 'Largest (')]")
            wait_until(
                lambda: driver.script(
                    "return document.querySelector('#torrplayer-buffer')?.value === 'largest'"
                ),
                15,
                "the saved buffer preset",
            )
            driver.go("/demo/settings/playback")
            wait_until(
                lambda: driver.script("return document.querySelector('#settings-form') !== null"),
                15,
                "the browser demo settings",
            )
            self.assertFalse(
                driver.script("return document.querySelector('#default-player') !== null")
            )
            driver.go("/settings/playback")
            wait_until(
                lambda: driver.script(
                    "return document.querySelector('#default-player')?.value === 'torrplay'"
                ),
                15,
                "the saved choice after reloading",
            )
            torrent = self.upload_video()
            driver.go("/titles/" + torrent["id"])
            play = "//a[@data-playback and @data-focus-start]"
            watch = wait_until(
                lambda: driver.script(
                    "return document.querySelector('a[data-playback][data-focus-start]')?.pathname"
                ),
                20,
                "the primary playback action",
            )
            driver.click(play)
            self.skip_external_preload(driver)
            with urllib.request.urlopen(ORIGIN + "/api/v1/profiles", timeout=10) as response:
                profile = next(
                    profile for profile in json.load(response)["items"]
                    if profile["kind"] == "person"
                )
            progress_url = (
                f"{ORIGIN}/api/v1/profiles/{profile['id']}/torrents/{torrent['id']}/progress"
            )
            def saved_progress():
                with urllib.request.urlopen(progress_url, timeout=10) as response:
                    return next(iter(json.load(response)["items"]), None)

            saved = wait_until(saved_progress, 20, "the companion's completion save")
            self.assertTrue(saved["viewed"])
            self.assertEqual(saved["position_seconds"], 0)
            self.assertEqual(Path(self.player_started).read_text(encoding="utf-8"), "largest")
            wait_until(
                lambda: driver.script("return !document.body.innerText.includes('Opening player…')"),
                10,
                "the first launch to settle",
            )
            driver.click(play)
            wait_until(
                lambda: os.path.exists(self.focus_requested),
                10,
                "the repeated playback action to focus the existing companion",
            )
            driver.go(watch)
            button = select_built_in_for_recovery(driver)
            self.assertFalse(driver.script("return !!document.querySelector('video')"))
            driver.click(button)
            wait_until(lambda: not driver._find(button), 15, "the companion to finish")
            self.assertEqual(saved_progress()["position_seconds"], 0)
        finally:
            driver.stop()

    def test_sigterm_reaps_the_companion_and_saves_its_last_position(self):
        player = self.environment.variables["TORRPLAY_GPUI_PLAYER"]
        with open(player, "w", encoding="utf-8") as output:
            output.write(
                "#!/bin/sh\n"
                "IFS= read -r url\n"
                f'printf "%s %s\\n" "$PPID" "$$" > "{self.player_started}"\n'
                "printf '%s\\n' '{\"event\":\"position\",\"position\":1,\"duration\":100}'\n"
                "cat >/dev/null\n"
                "printf '%s\\n' '{\"event\":\"closed\",\"position\":42,\"duration\":100}'\n"
            )
        driver = Driver(self.environment)
        try:
            torrent = self.upload_video()
            with urllib.request.urlopen(ORIGIN + "/api/v1/profiles", timeout=10) as response:
                profile = next(item for item in json.load(response)["items"] if item["kind"] == "person")
            driver.go(f"/titles/{torrent['id']}")
            driver.click(TITLE_PLAYER_CHOOSER)
            driver.click("//ul[@popover]//button[normalize-space()='TorrPlayer']")
            driver.click("//a[@data-playback-choice]")
            self.skip_external_preload(driver)

            def started_pids():
                if not os.path.isfile(self.player_started):
                    return None
                with open(self.player_started, encoding="utf-8") as source:
                    parts = source.read().split()
                return tuple(map(int, parts)) if len(parts) == 2 else None

            desktop_pid, player_pid = wait_until(started_pids, 10, "the companion process")
            wait_until(
                lambda: driver.script("return !document.body.innerText.includes('Opening player…')"),
                10,
                "the companion to report ready",
            )
            os.kill(desktop_pid, signal.SIGTERM)
            wait_until(lambda: not listening(), STOP_SECONDS, "the server to stop")
            self.assertFalse(os.path.exists(f"/proc/{player_pid}"), "shutdown reaped the companion")
            # Let SIGTERM finish releasing the instance and database locks before WebDriver cleanup.
            wait_until(
                lambda: not os.path.exists(f"/proc/{desktop_pid}/exe"),
                STOP_SECONDS,
                "the desktop to exit after SIGTERM",
            )
        finally:
            driver.stop()

        next_run = self.environment.start()
        try:
            def restarted():
                status = next_run.poll()
                if status is not None:
                    self.fail(f"restarted desktop exited before listening (status {status})")
                return listening()

            wait_until(restarted, READY_SECONDS, "the restarted server to listen")
            url = f"{ORIGIN}/api/v1/profiles/{profile['id']}/torrents/{torrent['id']}/progress"

            def saved_position():
                try:
                    with urllib.request.urlopen(url, timeout=5) as response:
                        return next(iter(json.load(response)["items"]), None)
                except urllib.error.HTTPError as error:
                    if error.code in (404, 503):
                        return None
                    raise

            saved = wait_until(saved_position, 10, "the close sample in the restarted server")
            self.assertEqual(saved["position_seconds"], 42)
        finally:
            next_run.send_signal(signal.SIGTERM)
            next_run.wait(STOP_SECONDS)

    def test_a_one_launch_choice_uses_the_saved_installed_app(self):
        self.exercise_installed_app_launch(switch_to="TorrPlayer")

    def test_a_one_launch_choice_uses_an_app_picked_after_startup(self):
        self.exercise_installed_app_launch(pick=True, switch_to="Built-in player")

    def test_repeated_installed_launches_join_the_pending_handoff(self):
        self.exercise_installed_app_launch(repeat=True)

    def exercise_installed_app_launch(self, repeat=False, pick=False, switch_to=None):
        environment = self.environment
        appdir = os.environ.get("TORRPLAY_SMOKE_APPDIR")
        if appdir and (image := os.environ.get("TORRPLAY_SMOKE_APPIMAGE")):
            # The unpacked wrapper sets APPDIR. The mounted runtime also sets APPIMAGE.
            environment.variables["APPIMAGE"] = str(Path(image).resolve())
        application_id = "org.torrplay.TestPlayer.desktop"
        applications = os.path.join(environment.variables["XDG_DATA_HOME"], "applications")
        os.makedirs(applications)
        helper = Path(environment.root) / "capture-player"
        capture_path = helper.with_suffix(".json")
        helper.write_text(
            """#!/usr/bin/python3 -I
import json, os, sys
from pathlib import Path

result = Path(__file__).with_suffix(".json")
pending = result.with_suffix(".tmp")
keys = ("APPDIR", "APPIMAGE", "PATH", "LD_LIBRARY_PATH", "XDG_DATA_DIRS")
env = {key: os.environ[key] for key in keys if key in os.environ}
pending.write_text(json.dumps({"uri": sys.argv[1], "env": env}))
pending.replace(result)
""",
            encoding="utf-8",
        )
        helper.chmod(stat.S_IRWXU)
        with open(os.path.join(applications, application_id), "w", encoding="utf-8") as entry:
            entry.write(
                "[Desktop Entry]\nType=Application\nName=Sample Media App\n"
                f'Exec="{helper}" %u\nMimeType=video/mp4;\n'
            )
        config = Path(environment.variables["XDG_CONFIG_HOME"])
        if pick:
            environment.variables.update(LANGUAGE="en_US", LC_ALL="C.UTF-8")
            config.mkdir()
            (config / "mimeapps.list").write_text(
                f"[Default Applications]\nvideo/mp4={application_id};\n"
                f"[Added Associations]\nvideo/mp4={application_id};\n",
                encoding="utf-8",
            )
        else:
            settings = config / "org.torrplay.desktop" / "player.json"
            settings.parent.mkdir(parents=True)
            settings.write_text(
                json.dumps({"format_version": 1, "player": "built_in", "application_id": application_id}),
                encoding="utf-8",
            )

        driver = Driver(environment)
        try:
            if pick:
                driver.go("/settings/playback")
                driver.click("//button[normalize-space()='Choose application']")
                subprocess.run(
                    [sys.executable, "-c", NATIVE_BUTTON_ACTION, "Select Application", "Select"],
                    env=environment.variables,
                    check=True,
                    timeout=10,
                )
                wait_until(
                    lambda: driver.script("return document.body.innerText.includes('Sample Media App')"),
                    10,
                    "the picked application to appear in playback settings",
                )
            torrent = self.upload_video()
            if pick:
                driver.click("//header/a[@href='/']")
                driver.click(f"//a[@href='/titles/{torrent['id']}']")
            else:
                driver.go("/titles/" + torrent["id"])
            watch = wait_until(
                lambda: driver.script(
                    "return document.querySelector('a[data-playback-choice]')?.pathname;"
                ),
                15,
                "the title playback link",
            )
            if repeat:
                with urllib.request.urlopen(ORIGIN + "/api/v1/profiles", timeout=10) as response:
                    profile = next(item for item in json.load(response)["items"] if item["kind"] == "person")
                driver.script("""
                    const target = { profile_id: arguments[0], torrent_id: arguments[1], file_id: arguments[2] };
                    const bridge = window.__TORRPLAY_PLAYER_CHOICE__;
                    const button = document.createElement('button');
                    button.id = 'test-repeat-installed';
                    button.textContent = 'Test repeated launch';
                    button.style = 'position:fixed; top:4px; left:4px; z-index:10000';
                    button.onclick = async () => {
                        const send = bridge.playbackAction();
                        const repeat = bridge.playbackAction();
                        const other = bridge.playbackAction();
                        try {
                            const { generation } = await bridge({ action: 'options' });
                            const request = { action: 'launch', player: 'installed', generation,
                                              stopped_installed: false, target };
                            let joined;
                            const leader = send(request, async (_, preparation) => {
                                await preparation.begin();
                                let ready;
                                const acknowledged = new Promise(resolve => { ready = resolve; });
                                joined = repeat(request, isJoined => {
                                    ready();
                                    if (!isJoined) throw new Error('the second launch did not join');
                                }).then(result => ({ result }), error => {
                                    ready();
                                    return { error };
                                });
                                await acknowledged;
                                const busy = await other({
                                    ...request,
                                    target: { ...target, file_id: 'fil_' + 'a'.repeat(26) },
                                }, () => { throw new Error('a different file should stay blocked'); });
                                if (busy !== null) throw new Error('expected a busy launch response');
                                await preparation.finish();
                            });
                            const original = await leader;
                            const { result, error } = await joined;
                            if (error) throw error;
                            if (original.launch_pending || result.launch_pending) {
                                throw new Error('a completed launch was still pending');
                            }
                            document.body.dataset.repeatInstalled =
                                result.installed_active ? 'finished' : 'inactive';
                        } catch (error) {
                            document.body.dataset.repeatInstalled = String(error);
                        }
                    };
                    document.body.append(button);
                """, profile["id"], torrent["id"], watch.rsplit("/", 1)[-1])
                driver.click("//button[@id='test-repeat-installed']")
                outcome = wait_until(
                    lambda: driver.script("return document.body.dataset.repeatInstalled;"),
                    15,
                    "both requests to finish",
                )
                self.assertEqual(outcome, "finished")
            else:
                driver.click(TITLE_PLAYER_CHOOSER)
                driver.click("//ul[@popover]//button[normalize-space()='Sample Media App']")
                driver.click("//a[@data-playback-choice]")
                self.skip_external_preload(driver)
            wait_until(capture_path.exists, 15, "the installed app to receive the media URI")
            invocation = json.loads(capture_path.read_text(encoding="utf-8"))
            url = invocation["uri"]
            self.assertTrue(url.startswith(f"{ORIGIN}/api/v1/torrents/{torrent['id']}/files/"))
            self.assertTrue(url.endswith("/content"))
            if appdir:
                child = invocation["env"]
                self.assertNotIn("APPDIR", child)
                self.assertNotIn("APPIMAGE", child)
                bundle = str(Path(appdir).resolve())
                for name in ("PATH", "LD_LIBRARY_PATH", "XDG_DATA_DIRS"):
                    self.assertNotIn(bundle, child.get(name, ""), name)
            driver.go(watch)
            wait_until(
                lambda: driver.script(
                    "return window.__TORRPLAY_PLAYER_CHOICE__({action:'options'})"
                    ".then(options => options.installed_active && !options.launch_pending"
                    " && !options.installed_starting);"
                ),
                15,
                "the installed launch to settle with stop confirmation outstanding",
            )
            wait_until(
                lambda: driver._find(WATCH_PLAYER_CHOOSER + "[normalize-space()='Choose player']"),
                15,
                "a neutral recovery chooser after the installed app exits",
            )
            driver.click(WATCH_PLAYER_CHOOSER)
            wait_until(
                lambda: driver._find(WATCH_PLAYER_MENU + "//button[normalize-space()='Built-in player']"),
                15,
                "the built-in option in the open recovery menu",
            )
            self.assertIsNone(driver._find(WATCH_PLAYER_MENU + "//button[@aria-current]"))
            self.assertEqual(
                driver.script(
                    "return window.__TORRPLAY_PLAYER_CHOICE__({action:'stop', stopped_installed:false})"
                    ".then(() => null, error => String(error));"
                ),
                "close the installed player before starting playback",
            )
            if switch_to:
                # Match a webview that does not implement JavaScript confirmation dialogs.
                driver.script("window.confirm = () => false")
                driver.click(WATCH_PLAYER_MENU + f"//button[normalize-space()='{switch_to}']")
                play = (
                    WATCH_PLAYER_CHOOSER
                    + "/parent::div/parent::div/button[normalize-space()='Play' or normalize-space()='Resume']"
                )
                prompt = (
                    "//dialog[@open][.//h2[normalize-space()='Have you stopped playback in the installed player?']]"
                )
                driver.click(play)
                driver.click(prompt + "//button[normalize-space()='Cancel']")
                self.assertTrue(driver.script(
                    "return window.__TORRPLAY_PLAYER_CHOICE__({action:'options'})"
                    ".then(options => options.installed_active && !options.launch_pending);"
                ))
                driver.click(play)
                driver.click(prompt + "//button[normalize-space()='Play']")
                if switch_to == "TorrPlayer":
                    self.skip_external_preload(driver)
                    wait_until(lambda: os.path.isfile(self.player_started), 10, "TorrPlayer to start")
                else:
                    driver.click("//*[@id='preloading']/../button[normalize-space()='Play now']")
                    wait_until(lambda: driver.script("return !!document.querySelector('video')"),
                               10, "the built-in video element")
                wait_until(
                    lambda: driver.script(
                        "return window.__TORRPLAY_PLAYER_CHOICE__({action:'options'})"
                        ".then(options => !options.installed_active && !options.launch_pending);"
                    ),
                    15,
                    "the installed handoff to be cleared after switching",
                )
                self.assertFalse(driver.script(
                    "return document.body.innerText.includes('The selected player could not start.')"
                ))
            driver.go("/settings/playback")
            wait_until(
                lambda: driver.script(
                    "return document.querySelector('#default-player')?.value === 'built_in'"
                ),
                15,
                "the saved default after the one-launch choice",
            )
        finally:
            driver.stop()


@unittest.skipUnless(
    os.environ.get("TORRPLAY_SMOKE_PACKAGED_PLAYER") == "1", "requires a standalone Linux package",
)
class PackagedPlayerTests(unittest.TestCase):
    @staticmethod
    def process_executable(pid):
        try:
            return Path(f"/proc/{pid}/exe").readlink()
        except (FileNotFoundError, ProcessLookupError):
            return None

    def child(self, parent, executable):
        result = subprocess.run(
            ["pgrep", "-P", str(parent)], capture_output=True, text=True, timeout=5,
        )
        if result.returncode > 1:
            result.check_returncode()
        for child in result.stdout.split():
            if self.process_executable(child) == executable:
                return int(child)
        return None

    @staticmethod
    def libmpv_mappings(pid):
        try:
            lines = Path(f"/proc/{pid}/maps").read_text().splitlines()
        except FileNotFoundError:
            return set()
        mappings = set()
        for line in lines:
            fields = line.split(maxsplit=5)
            if len(fields) == 6:
                path = Path(fields[5])
                if path.name.startswith("libmpv.so."):
                    mappings.add(path.resolve())
        return mappings

    def test_plays_authenticated_torrent_in_packaged_torrplayer(self):
        environment = Environment()
        self.addCleanup(environment.remove)
        environment.variables.pop("TORRPLAY_GPUI_PLAYER", None)
        environment.variables["LIBGL_ALWAYS_SOFTWARE"] = "1"
        environment.variables["VK_LOADER_DRIVERS_SELECT"] = "lvp_icd*"
        appdir = os.environ.get("TORRPLAY_SMOKE_APPDIR")
        installed_bin = Path(appdir).resolve() / "usr/bin" if appdir else Path("/usr/bin")
        player_binary = (installed_bin / "torrplayer").resolve(strict=True)
        renderer_binary = (installed_bin / "torrplay-mpv-surface").resolve(strict=True)
        credential = None

        def request(path, payload=None, method="GET"):
            headers = {"Content-Type": "application/json"}
            if credential:
                headers["Authorization"] = f"Bearer {credential}"
            req = urllib.request.Request(
                ORIGIN + path, headers=headers, method=method,
                data=None if payload is None else json.dumps(payload).encode(),
            )
            with urllib.request.urlopen(req, timeout=10) as response:
                return json.load(response)

        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            seeder_port = probe.getsockname()[1]
        with contextlib.ExitStack() as cleanup:
            announce = cleanup.enter_context(local_tracker(seeder_port))
            media = Path(environment.root) / "TorrPlayer Fixture.webm"
            fixture = Path(__file__).resolve().parents[2] / "client/e2e/fixtures/test-pattern.webm"
            # Use video only and leave time for the handoff after a periodic progress save.
            subprocess.run(
                ["ffmpeg", "-v", "error", "-stream_loop", "2", "-i", fixture,
                 "-map", "0:v:0", "-c", "copy", media],
                check=True, timeout=15,
            )
            metainfo = torrent_for(media, announce)
            torrent_file = media.with_suffix(".torrent")
            torrent_file.write_bytes(metainfo)
            seeder = subprocess.Popen([
                "aria2c", "--no-conf=true", f"--dir={media.parent}", f"--listen-port={seeder_port}",
                "--interface=lo", "--disable-ipv6=true", "--check-integrity=true",
                "--seed-ratio=0.0", "--enable-dht=false", "--enable-dht6=false",
                "--enable-peer-exchange=false", "--bt-enable-lpd=false",
                "--summary-interval=0", "--console-log-level=warn", "--show-console-readout=false",
                str(torrent_file),
            ])

            def stop_seeder():
                seeder.terminate()
                try:
                    seeder.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    seeder.kill()
                    seeder.wait(timeout=10)

            cleanup.callback(stop_seeder)

            def seeder_listening():
                if seeder.poll() is not None:
                    self.fail(f"the local seeder exited with status {seeder.returncode}")
                with socket.socket() as connection:
                    return connection.connect_ex(("127.0.0.1", seeder_port)) == 0

            wait_until(seeder_listening, 10, "the local seeder to listen")
            driver = Driver(environment, isolate_process_group=True)
            cleanup.callback(driver.stop)
            password = "a synthetic packaged player test password"
            request("/api/v1/password", {"password": password, "revoke_access_tokens": True}, "PUT")
            credential = request(
                "/api/v1/access-tokens",
                {"password": password, "name": "packaged player observer", "scope": "api"},
                "POST",
            )["secret"]
            driver.sign_in(password)
            torrent = upload_metainfo(metainfo, credential)
            media_file, = request(torrent["links"]["files"])["items"]
            content = ORIGIN + media_file["links"]["content"]
            with self.assertRaises(urllib.error.HTTPError) as denied:
                with urllib.request.urlopen(content, timeout=10):
                    pass
            self.assertEqual(denied.exception.code, 401)
            denied.exception.close()
            profile = next(p for p in request("/api/v1/profiles")["items"] if p["kind"] == "person")
            progress = f"/api/v1/profiles/{profile['id']}/torrents/{torrent['id']}/progress/{media_file['id']}"

            desktop = wait_until(
                lambda: self.child(driver.process.pid, (installed_bin / "torrplay-desktop").resolve()),
                10, "the packaged desktop process",
            )
            driver.go(f"/titles/{torrent['id']}")
            driver.click(TITLE_PLAYER_CHOOSER)
            driver.click("//ul[@popover]//button[normalize-space()='TorrPlayer']")
            driver.click("//a[@data-playback-choice]")
            player = wait_until(
                lambda: self.child(desktop, player_binary), 10, "the packaged TorrPlayer process",
            )
            renderer = wait_until(
                lambda: self.child(player, renderer_binary), 10, "the packaged libmpv renderer",
            )
            processes = ((player, player_binary), (renderer, renderer_binary))
            libraries = wait_until(
                lambda: self.libmpv_mappings(renderer), 10, "the renderer to load libmpv",
            )
            windows = Windows()
            cleanup.callback(windows.close_display)
            player_window = wait_until(
                lambda: next((window for window in windows.closable()
                              if windows.process_id(window) == player), None),
                10, "the packaged TorrPlayer window",
            )
            check_dock_icon(environment, player_window, "org.torrplay.desktop.player", "torrplayer.png")
            self.assertEqual(len(libraries), 1)
            library = libraries.pop()
            if appdir:
                self.assertTrue(library.is_relative_to(Path(appdir).resolve() / "usr/lib"), library)
            else:
                installed = subprocess.check_output(
                    ["dpkg-query", "--listfiles", "libmpv2"], text=True, timeout=5,
                ).splitlines()
                self.assertIn(library, {Path(path).resolve() for path in installed})

            def player_running():
                return all(self.process_executable(pid) == binary for pid, binary in processes)

            def saved_position():
                if seeder.poll() is not None:
                    self.fail(f"the local seeder exited with status {seeder.returncode}")
                if not player_running():
                    self.fail("TorrPlayer or its renderer exited before saving playback progress")
                try:
                    return request(progress)["position_seconds"]
                except urllib.error.HTTPError as error:
                    if error.code != 404:
                        raise
                    error.close()
                    return 0

            def resume_checkpoint():
                position = saved_position()
                return position if position >= 3 else None

            checkpoint = wait_until(
                resume_checkpoint, 30, "TorrPlayer to save a position of at least three seconds",
            )
            driver.go(f"/watch/{torrent['id']}/{media_file['id']}")
            switch = select_built_in_for_recovery(driver)
            self.assertTrue(
                player_running(),
                "TorrPlayer and its renderer must still be running before the switch",
            )

            def built_in_position():
                return driver.script(
                    "const video = document.querySelector('video');"
                    "return video && video.videoWidth && !video.paused && !video.seeking"
                    " ? video.currentTime : 0;"
                )

            # The video mounts after TorrPlayer's final save. Read the row at
            # insertion, before the browser can dispatch a playback progress event.
            driver.script(
                """
                const [path, token] = arguments;
                const probe = window.resumeProbe = {};
                const observer = new MutationObserver(() => {
                    const video = document.querySelector('video');
                    if (!video) return;
                    observer.disconnect();
                    try {
                        const read = new XMLHttpRequest();
                        read.open('GET', path, false);
                        read.setRequestHeader('Authorization', 'Bearer ' + token);
                        read.send();
                        if (read.status !== 200) {
                            probe.error = 'progress read returned HTTP ' + read.status;
                            return;
                        }
                        probe.saved = JSON.parse(read.responseText).position_seconds;
                    } catch {
                        probe.error = 'could not read saved progress before playback';
                        return;
                    }
                    const capture = () => {
                        if (!video.videoWidth || video.paused || video.seeking
                            || video.readyState < HTMLMediaElement.HAVE_CURRENT_DATA) return;
                        probe.start = video.currentTime;
                        video.removeEventListener('timeupdate', capture);
                        video.removeEventListener('playing', capture);
                    };
                    video.addEventListener('timeupdate', capture);
                    video.addEventListener('playing', capture);
                });
                observer.observe(document.body, {childList: true, subtree: true});
                """,
                progress, credential,
            )
            driver.click(switch)

            def resume_sample():
                probe = driver.script("return window.resumeProbe;")
                if "error" in probe:
                    self.fail(probe["error"])
                return probe if "start" in probe else None

            sample = wait_until(resume_sample, 20, "the first decoded built-in playback sample")
            position, saved = sample["start"], sample["saved"]
            self.assertGreaterEqual(saved, checkpoint, "the switch must preserve saved progress")
            self.assertAlmostEqual(position, saved, delta=1, msg="built-in playback must resume")
            wait_until(
                lambda: all(not Path(f"/proc/{pid}").exists() for pid, _ in processes),
                15, "TorrPlayer and the renderer to exit after switching back",
            )
            wait_until(
                lambda: built_in_position() > position, 10, "built-in playback to advance",
            )


class ApplicationTestCase(unittest.TestCase):
    """Starting and stopping, each with a fresh application and no WebDriver."""

    def setUp(self):
        self.environment = Environment()
        self.windows = Windows()
        self.addCleanup(self.windows.close_display)
        self.running = []
        self.driver = None

    def tearDown(self):
        if self.driver is not None:
            self.driver.stop()
        for process in self.running:
            if process.poll() is None:
                process.kill()
                process.wait(10)
        self.environment.kill_processes()
        wait_until(lambda: not listening(), 20, "the port to be free")
        self.environment.remove()

    def start(self, extra_arguments=()):
        process = self.environment.start(extra_arguments)
        self.running.append(process)
        return process

    def start_and_open(self):
        process = self.start()
        wait_until(listening, READY_SECONDS, "the server")
        wait_until(self.windows.closable, READY_SECONDS, "the window")
        wait_until(
            lambda: "the engine is ready, with the stored torrents"
            in self.environment.log_messages(),
            READY_SECONDS,
            "the engine",
        )
        return process

    def assert_stopped_cleanly(self):
        messages = self.environment.log_messages()
        self.assertIn("recording the clean shutdown", messages)
        self.assertEqual(messages[-1], "stopped")


class AppImageHelpTests(ApplicationTestCase):
    @unittest.skipUnless(os.environ.get("TORRPLAY_SMOKE_APPDIR"), "requires packaged Help")
    def test_offline_viewer_paints_the_system_theme_on_its_first_title_bar_frame(self):
        import gi

        gi.require_version("Gdk", "3.0")
        gi.require_version("GdkX11", "3.0")
        from gi.repository import Gdk, GdkX11

        display = GdkX11.X11Display.open(DISPLAY)
        self.assertIsNotNone(display, "could not open the virtual display for pixel capture")
        self.addCleanup(display.close)

        # Background colors from desktop/src/linux-title-bar.css.
        for theme, expected in (
            ("Adwaita:light", (238, 242, 247)),
            ("Adwaita:dark", (30, 41, 59)),
        ):
            for launch in range(1, 4):
                with self.subTest(theme=theme, launch=launch):
                    # The AppRun hook uses its override or the desktop preference.
                    viewer = subprocess.Popen(
                        ["dbus-run-session", "--", self.environment.binary, "--offline-help"],
                        start_new_session=True,
                        env={**self.environment.variables, "APPIMAGE_GTK_THEME": theme},
                    )
                    self.running.append(viewer)

                    def first_title_bar_pixel():
                        self.assertIsNone(viewer.poll(), "Help exited before its title bar was painted")
                        windows = self.windows.closable()
                        if not windows:
                            return None
                        [window] = windows
                        native = GdkX11.X11Window.foreign_new_for_display(display, window)
                        # Sample the empty left side of the header before driving the WebView.
                        pixel = Gdk.pixbuf_get_from_window(native, 40, 15, 1, 1)
                        if pixel is None:
                            return None
                        rgb = tuple(pixel.get_pixels()[:3])
                        # Xvfb can expose an all-black buffer before GTK's first paint.
                        return (window, rgb) if rgb != (0, 0, 0) else None

                    try:
                        window, actual = wait_until(
                            first_title_bar_pixel, 15, "the first painted Help title bar", interval=0.003
                        )
                        self.windows.close(window)
                        self.assertEqual(viewer.wait(STOP_SECONDS), 0, "closing Help should exit cleanly")
                    finally:
                        with contextlib.suppress(ProcessLookupError):
                            os.killpg(viewer.pid, signal.SIGKILL)
                        viewer.wait(10)
                    self.assertEqual(actual, expected, "the first painted Help title bar should match GTK's theme")

    @unittest.skipUnless(os.environ.get("TORRPLAY_SMOKE_APPDIR"), "requires packaged Help")
    def test_offline_viewer_keeps_find_visible_and_preserves_settings_anchors(self):
        self.driver = driver = Driver(self.environment, help_viewer=True, isolate_process_group=True)
        self.assertFalse(listening(), "opening just Help must not start the server")
        window = wait_until(lambda: next(iter(self.windows.closable()), None), 10, "the Help window")
        check_dock_icon(self.environment, window, "org.torrplay.desktop.help", "help.png")
        self.assertTrue(driver.script("""
            const input = document.querySelector('.help-find input');
            document.dispatchEvent(new Event('torrplay-find-help'));
            if (input !== document.activeElement) return false;
            input.blur();
            document.dispatchEvent(new KeyboardEvent('keydown', { key: 'а', code: 'KeyF', ctrlKey: true }));
            input.value = 'Address other devices';
            return input === document.activeElement;
        """))
        driver.click("//button[@aria-label='Find']")
        self.assertTrue(driver.script("""
            const tools = document.querySelector('.help-tools');
            const box = tools.getBoundingClientRect();
            return window.scrollY > 0 && box.top >= -1 && box.bottom < window.innerHeight &&
                tools.querySelector('[role=status]').textContent === '1 / 1';
        """))
        driver.script("location.hash = 'download-directory';")
        driver.click("//a[@hreflang='ru']")
        wait_until(
            lambda: driver.script(
                "return document.documentElement.lang === 'ru' && location.hash === '#download-directory'"
            ),
            15,
            "the same Russian settings anchor",
        )

    @unittest.skipUnless(os.environ.get("TORRPLAY_SMOKE_APPDIR"), "requires packaged Help")
    def test_help_with_a_missing_guide_shows_manual_recovery_after_browser_failure(self):
        appdir = Path(os.environ["TORRPLAY_SMOKE_APPDIR"]).resolve()
        damaged = Path(self.environment.root) / "damaged"
        executable = damaged / "usr/bin/torrplay-desktop"
        english = damaged / "usr/share/doc/torrplay/help/index.html"
        executable.parent.mkdir(parents=True)
        english.parent.mkdir(parents=True)
        shutil.copy2(appdir / "usr/bin/torrplay-desktop", executable)
        shutil.copy2(appdir / "usr/share/doc/torrplay/help/index.html", english)
        attempted = Path(self.environment.root) / "help-attempted"
        for opener in ("xdg-open", "gio", "gnome-open", "kde-open6", "kde-open5", "kde-open"):
            stub = Path(self.environment.root) / "bin" / opener
            stub.write_text(
                '#!/bin/sh\nfor path; do :; done\nprintf "%s" "$path" > "$HELP_ATTEMPTED"\nexit 3\n',
                encoding="utf-8",
            )
            stub.chmod(stat.S_IRWXU)
        environment = {
            **self.environment.variables,
            "LD_LIBRARY_PATH": str(appdir / "usr/lib"),
            "HELP_ATTEMPTED": str(attempted),
            "GTK_MODULES": "atk-bridge",
            "NO_AT_BRIDGE": "0",
        }
        viewer = subprocess.Popen(
            [str(executable), "--offline-help"],
            env=environment,
        )
        self.running.append(viewer)
        try:
            [dialog] = wait_until(self.windows.closable, 15, "the Help recovery dialog")
            self.assertIsNone(viewer.poll())
            self.assertFalse(listening())
            self.assertFalse(attempted.exists())
            subprocess.run(
                [sys.executable, "-c", NATIVE_BUTTON_ACTION, "", "Open in browser"],
                env=self.environment.variables,
                check=True,
                timeout=20,
            )
            [manual] = wait_until(
                lambda: [window for window in self.windows.closable() if window != dialog],
                15,
                "the manual Help recovery dialog",
            )
            self.assertEqual(attempted.read_text(encoding="utf-8"), str(english))
            self.windows.close(manual)
            self.assertEqual(viewer.wait(STOP_SECONDS), 1)
        finally:
            self.windows.close_all()

    @unittest.skipUnless(os.environ.get("TORRPLAY_SMOKE_APPDIR"), "requires packaged Help")
    def test_appimage_help_reentry_keeps_a_single_window_after_app_closes(self):
        appdir = Path(os.environ["TORRPLAY_SMOKE_APPDIR"]).resolve()
        outer = Path(self.environment.root) / "outer.AppImage"
        launches = outer.with_suffix(".log")
        # Simulate the extract-and-run runtime. Its executable is the actual
        # parent of AppRun, and re-entry must execute the pinned image.
        source = f"""
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

int main(int argc, char **argv) {{
    if (argc > 1 && strcmp(argv[1], "--offline-help") == 0) {{
        FILE *log = fopen({json.dumps(str(launches))}, "a");
        const char *scratch = getenv("TMPDIR");
        if (!log || !scratch || !getenv("APPIMAGE_EXTRACT_AND_RUN") ||
            fprintf(log, "%s\\n", scratch) < 0 || fclose(log)) return 1;
        // Model a runtime that leaves an extracted tree behind after it exits.
        char *leftover;
        if (asprintf(&leftover, "%s/appimage_extracted", scratch) < 0) return 1;
        int created = mkdir(leftover, 0700);
        free(leftover);
        if (created < 0) return 1;
    }}
    if (setenv("APPDIR", {json.dumps(str(appdir))}, 1) ||
        setenv("APPIMAGE", argv[0], 1)) return 1;
    pid_t child = fork();
    if (child == 0) {{
        execv({json.dumps(self.environment.binary)}, argv);
        _exit(1);
    }}
    int status;
    return child > 0 && waitpid(child, &status, 0) == child && WIFEXITED(status)
        ? WEXITSTATUS(status) : 1;
}}
"""
        subprocess.run(
            ["cc", "-D_GNU_SOURCE", "-x", "c", "-", "-o", str(outer)],
            input=source,
            text=True,
            check=True,
            timeout=20,
        )
        with outer.open("r+b") as runtime:
            runtime.seek(8)
            runtime.write(b"AI\x02")
        self.environment.binary = str(outer)
        self.environment.variables.update(
            NO_AT_BRIDGE="0", GTK_MODULES="atk-bridge",
        )
        process = self.start_and_open()
        [main_window] = self.windows.closable()

        def request_help():
            subprocess.run(
                [sys.executable, "-c", NATIVE_BUTTON_ACTION, "TorrPlay", "Help", "Справка"],
                env=self.environment.variables,
                check=True,
                timeout=20,
            )

        try:
            request_help()
            wait_until(lambda: len(self.windows.closable()) == 2, 10, "the separate Help window")
            original = set(self.windows.closable())
            request_help()
            # The broker's private directory is removed as soon as the viewer acknowledges launch.
            wait_until(
                lambda: len(launches.read_text().splitlines()) == 2
                    and not any(path.is_dir() for path in outer.parent.glob(".tmp*")),
                12, "completion of the Help launch handshake",
            )
            extraction, forwarded_extraction = map(Path, launches.read_text().splitlines())
            self.assertNotEqual(extraction, forwarded_extraction)
            wait_until(lambda: not forwarded_extraction.exists(), 5, "forwarded launch cleanup")
            self.assertTrue(extraction.is_dir())
            self.assertEqual(set(self.windows.closable()), original)
            self.assertEqual(self.environment.opened_links(), [])
            self.windows.close(main_window)
            self.assertEqual(process.wait(STOP_SECONDS), 0)
            [viewer] = original - {main_window}
            self.assertEqual(self.windows.closable(), [viewer])
            self.assertTrue(extraction.is_dir())
            self.windows.close(viewer)
            wait_until(lambda: not extraction.exists(), 5, "standalone viewer cleanup")
            self.assert_stopped_cleanly()
        finally:
            self.windows.close_all()

    def exercise_mounted_appimage_help(self, capture_mount, after_main, after_help):
        process = self.start_and_open()
        [main_window] = self.windows.closable()
        try:
            mount = capture_mount(process)
            subprocess.run(
                [sys.executable, "-c", NATIVE_BUTTON_ACTION, "TorrPlay", "Help", "Справка"],
                env=self.environment.variables, check=True, timeout=20,
            )
            windows = wait_until(
                lambda: set(self.windows.closable()) - {main_window}, 10, "the AppImage Help window",
            )
            [viewer] = windows
            self.assertEqual(self.environment.opened_links(), [])
            viewer_pid = self.windows.process_id(viewer)
            self.assertGreater(viewer_pid, 0, "the Help window should report its PID")
            web_processes = wait_until(
                lambda: self.webkit_web_processes(viewer_pid), 10, "the Help WebKit subprocess",
            )
            for executable in web_processes:
                self.assertTrue(
                    executable.is_relative_to(mount), f"Help ran WebKit outside the AppImage: {executable}",
                )
            self.windows.close(main_window)
            self.assertEqual(process.wait(STOP_SECONDS), 0)
            self.assertIn(viewer, self.windows.closable())
            after_main(process)
            self.windows.close(viewer)
            after_help()
            self.assert_stopped_cleanly()
        finally:
            self.windows.close_all()

    @staticmethod
    def webkit_web_processes(viewer_pid):
        processes = subprocess.check_output(["ps", "-eo", "pid=,ppid="], text=True, timeout=5)
        children = {}
        for line in processes.splitlines():
            pid, parent = map(int, line.split())
            children.setdefault(parent, []).append(pid)

        executables = []
        pending = children.get(viewer_pid, [])
        while pending:
            pid = pending.pop()
            pending.extend(children.get(pid, ()))
            try:
                executable = Path(f"/proc/{pid}/exe").readlink()
            except (FileNotFoundError, ProcessLookupError):
                continue
            if executable.name == "WebKitWebProcess":
                executables.append(executable)
        return executables

    def simulate_mounted_appimage(self, appdir, outer):
        mount_closed = outer.with_suffix(".unmounted")
        runtime = outer.with_suffix(".py")
        runtime.write_text(
            f"""#!{sys.executable}
import os
from pathlib import Path
import sys

reader, writer = os.pipe()
os.set_inheritable(reader, True)
mount = os.open({str(appdir)!r}, os.O_RDONLY | os.O_DIRECTORY)
os.dup2(mount, 1023, inheritable=True)
os.close(mount)
if os.fork() == 0:
    os.close(reader)
    os.close(1023)
    try:
        while True:
            os.write(writer, b"x")
    except BrokenPipeError:
        Path({str(mount_closed)!r}).touch()
    os._exit(0)
os.close(writer)
os.environ["APPDIR"] = {str(appdir)!r}
os.environ["APPIMAGE"] = {str(outer)!r}
os.execv({self.environment.binary!r}, [{self.environment.binary!r}, *sys.argv[1:]])
""",
            encoding="utf-8",
        )
        runtime.chmod(stat.S_IRWXU)
        self.environment.binary = str(runtime)
        self.environment.variables.update(
            NO_AT_BRIDGE="0", GTK_MODULES="atk-bridge",
        )
        return mount_closed

    @unittest.skipUnless(os.environ.get("TORRPLAY_SMOKE_APPDIR"), "requires packaged Help")
    def test_appimage_help_inherits_the_mount_keepalive(self):
        appdir = Path(os.environ["TORRPLAY_SMOKE_APPDIR"]).resolve()
        outer = Path(self.environment.root) / "mounted.AppImage"
        outer.write_bytes(b"\x7fELF\x02\x01\x01\0AI\x02")
        mount_closed = self.simulate_mounted_appimage(appdir, outer)

        def inspect_after_main(_process):
            self.assertFalse(mount_closed.exists(), "Help should hold the runtime keepalive")

        self.exercise_mounted_appimage_help(
            lambda _process: appdir,
            inspect_after_main,
            lambda: wait_until(mount_closed.exists, 15, "the runtime keepalive to close"),
        )

    @unittest.skipUnless(
        os.environ.get("TORRPLAY_SMOKE_APPIMAGE") and os.access("/dev/fuse", os.R_OK | os.W_OK),
        "requires the packaged AppImage and FUSE",
    )
    def test_fuse_appimage_help_keeps_its_mount_after_app_closes(self):
        self.environment.binary = str(Path(os.environ["TORRPLAY_SMOKE_APPIMAGE"]).resolve())
        self.environment.variables.update(
            NO_AT_BRIDGE="0", GTK_MODULES="atk-bridge",
        )
        self.environment.variables.pop("APPIMAGE_EXTRACT_AND_RUN", None)
        mount = None

        def capture_mount(process):
            nonlocal mount
            mount = Path(os.readlink(f"/proc/{process.pid}/exe")).parents[2]
            return mount

        def inspect_after_main(_process):
            self.assertTrue((mount / "usr/share/doc/torrplay/help/index.html").is_file())

        self.exercise_mounted_appimage_help(
            capture_mount,
            inspect_after_main,
            lambda: wait_until(lambda: not mount.exists(), 15, "the AppImage to unmount"),
        )

    @unittest.skipUnless(os.environ.get("TORRPLAY_SMOKE_APPDIR"), "requires the unpacked AppImage")
    def test_appimage_help_opens_a_copy_with_host_settings(self):
        appdir = Path(os.environ["TORRPLAY_SMOKE_APPDIR"]).resolve()
        packaged = appdir / "usr/share/doc/torrplay/help"
        expected = (packaged / "index.html").read_bytes()
        expected_russian = (packaged / "ru/index.html").read_bytes()
        opened = Path(self.environment.root) / "help-opened.json"
        # An executable at APPIMAGE alone is insufficient to prove it is the
        # runtime that mounted this app. It must never be re-entered.
        candidate = Path(self.environment.root) / "replacement.AppImage"
        executed = candidate.with_suffix(".executed")
        candidate.write_text(f'#!/bin/sh\ntouch "{executed}"\n', encoding="utf-8")
        candidate.chmod(stat.S_IRWXU)
        mount_closed = self.simulate_mounted_appimage(appdir, candidate)
        browser_exit = opened.with_suffix(".exit")
        browser_finished = opened.with_suffix(".finished")
        preference = Path(self.environment.home) / ".config/org.torrplay.help/language"
        preference.parent.mkdir(parents=True)
        preference.write_text("en-US", encoding="utf-8")
        self.environment.variables["TORRPLAY_SMOKE_HELP_OPENED"] = str(opened)
        self.environment.variables.pop("XDG_DATA_DIRS", None)
        qt_plugins = Path(self.environment.home) / "qt-plugins"
        qt_plugins.mkdir()
        self.environment.variables["QT_PLUGIN_PATH"] = str(qt_plugins)
        stub = Path(self.environment.root) / "bin/xdg-open"
        stub.write_text(
            """#!/usr/bin/env python3
import json, os, sys, time
from pathlib import Path

result = Path(os.environ["TORRPLAY_SMOKE_HELP_OPENED"])
pending = result.with_suffix(".tmp")
settings = {"APPDIR", "APPIMAGE", "PATH", "LD_LIBRARY_PATH", "XDG_DATA_DIRS",
            "GI_TYPELIB_PATH", "GIO_MODULE_DIR", "GSETTINGS_SCHEMA_DIR",
            "PYTHONHOME", "PYTHONPATH", "PYTHONDONTWRITEBYTECODE", "PERLLIB", "QT_PLUGIN_PATH"}
environment = {
    name: value for name, value in os.environ.items()
    if name in settings or name.startswith(("GTK_", "GDK_", "GST_"))
}
pending.write_text(json.dumps({"guide": sys.argv[1], "env": environment, "cwd": os.getcwd()}))
pending.replace(result)
deadline = time.monotonic() + 45
while not result.with_suffix(".exit").exists() and time.monotonic() < deadline:
    time.sleep(0.05)
result.with_suffix(".finished").touch()
""",
            encoding="utf-8",
        )
        process = self.start_and_open()
        # WebDriver cannot click GTK controls, so ask the native accessible button.
        subprocess.run(
            [sys.executable, "-c", NATIVE_BUTTON_ACTION, "TorrPlay", "Help", "Справка"],
            env=self.environment.variables,
            check=True,
            timeout=20,
        )
        wait_until(lambda: len(self.windows.closable()) == 2, 10, "the browser recovery prompt")
        self.assertFalse(opened.exists())
        try:
            subprocess.run(
                [sys.executable, "-c", NATIVE_BUTTON_ACTION, "", "Open in browser"],
                env=self.environment.variables,
                check=True,
                timeout=20,
            )
            wait_until(opened.is_file, 10, "the host Help opener")
            self.windows.close_all()
            self.assertEqual(process.wait(STOP_SECONDS), 0)
            self.assert_stopped_cleanly()
            wait_until(
                mount_closed.exists, 15, "the mount keepalive to close while the browser is open"
            )
            self.assertFalse(browser_finished.exists())
        finally:
            browser_exit.touch()
            if opened.exists():
                wait_until(browser_finished.exists, 5, "the test browser to close")
        self.assertFalse(executed.exists())
        invocation = json.loads(opened.read_text(encoding="utf-8"))
        guide = Path(invocation["guide"])
        self.assertEqual(guide.parent.parent, Path(self.environment.home) / "TorrPlay Help")
        self.assertEqual(invocation["cwd"], "/")
        self.assertEqual(invocation["env"].get("QT_PLUGIN_PATH"), str(qt_plugins))
        for name, value in invocation["env"].items():
            self.assertNotIn(str(appdir), value, name)
        for setting in (
            "APPDIR", "APPIMAGE", "GTK_THEME", "GST_REGISTRY_REUSE_PLUGIN_SCANNER",
            "PYTHONHOME", "PYTHONDONTWRITEBYTECODE", "XDG_DATA_DIRS",
            "GST_PLUGIN_SYSTEM_PATH", "GST_PLUGIN_SYSTEM_PATH_1_0",
        ):
            self.assertNotIn(setting, invocation["env"])
        self.assertEqual(guide.read_bytes(), expected)
        self.assertEqual((guide.parent / "ru/index.html").read_bytes(), expected_russian)

    @unittest.skipUnless(os.environ.get("TORRPLAY_SMOKE_APPDIR"), "requires the unpacked AppImage")
    def test_appimage_failed_browser_keeps_the_saved_help_language(self):
        appdir = Path(os.environ["TORRPLAY_SMOKE_APPDIR"]).resolve()
        self.environment.variables.update(
            APPDIR=str(appdir), APPIMAGE=str(Path(self.environment.root) / "missing.AppImage"),
            LANGUAGE="en_US", LC_ALL="C.UTF-8", NO_AT_BRIDGE="0", GTK_MODULES="atk-bridge",
        )
        preference = Path(self.environment.home) / ".config/org.torrplay.help/language"
        preference.parent.mkdir(parents=True)
        preference.write_text("ru", encoding="utf-8")
        stub = Path(self.environment.root) / "bin/xdg-open"
        stub.write_text(
            '#!/bin/sh\nprintf "%s\\n" "$1" > "$HOME/help-attempted"\nexit 3\n',
            encoding="utf-8",
        )
        process = self.start_and_open()
        try:
            [main] = self.windows.closable()
            subprocess.run(
                [sys.executable, "-c", NATIVE_BUTTON_ACTION, "TorrPlay", "Help"],
                env=self.environment.variables, check=True, timeout=20,
            )
            [prompt] = wait_until(
                lambda: [window for window in self.windows.closable() if window != main],
                10, "the browser recovery prompt",
            )
            subprocess.run(
                [sys.executable, "-c", NATIVE_BUTTON_ACTION, "", "Открыть в браузере"],
                env=self.environment.variables, check=True, timeout=20,
            )
            [manual] = wait_until(
                lambda: [window for window in self.windows.closable() if window not in (main, prompt)],
                10, "the recovery dialog after the browser fails",
            )
            subprocess.run(
                [sys.executable, "-c", NATIVE_BUTTON_ACTION, "Не удалось открыть справку TorrPlay."],
                env=self.environment.variables, check=True, timeout=20,
            )
            attempted = Path((Path(self.environment.home) / "help-attempted").read_text().strip())
            self.assertEqual(attempted.parent.name, "ru")
            self.assertEqual(attempted.parent.parent.parent, Path(self.environment.home) / "TorrPlay Help")
            self.windows.close(manual)
            self.windows.close(main)
            self.assertEqual(process.wait(STOP_SECONDS), 0)
        finally:
            self.windows.close_all()


class LifecycleTests(ApplicationTestCase):
    def test_closing_the_window_stops_cleanly(self):
        process = self.start_and_open()
        window = wait_until(lambda: next(iter(self.windows.closable()), None), 10, "the main window")
        check_dock_icon(self.environment, window, "org.torrplay.desktop", "icon.png")
        # GTK may advertise the protocol on a window it is still realizing.
        # Keep sending the window-manager request until the window closes.
        try:
            wait_until(lambda: not self.windows.close_all(), 10, "the window to close")
            self.assertEqual(process.wait(STOP_SECONDS), 0)
        except (AssertionError, subprocess.TimeoutExpired) as error:
            error.add_note(f"Recent application log messages: {self.environment.log_messages()[-8:]}")
            raise
        self.assert_stopped_cleanly()

    def test_a_termination_signal_stops_cleanly_and_the_next_run_trusts_it(self):
        process = self.start_and_open()
        process.send_signal(signal.SIGTERM)
        self.assertEqual(process.wait(STOP_SECONDS), 0)
        self.assert_stopped_cleanly()
        next_run = self.start_and_open()
        self.assertNotIn(
            "the last run did not shut down cleanly; disk torrents check their data in full",
            self.environment.log_messages(),
        )
        next_run.send_signal(signal.SIGTERM)
        next_run.wait(STOP_SECONDS)

    def test_a_taken_port_shows_a_dialog_and_exits_with_an_error(self):
        with socket.socket() as holder:
            holder.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            holder.bind(("127.0.0.1", PORT))
            holder.listen(1)
            process = self.start()
            wait_until(self.windows.closable, READY_SECONDS, "the dialog")
            time.sleep(2)
            self.assertIsNone(process.poll(), "the dialog waits for an answer")

            # Keep answering until the process has finished handling the dialog.
            def answered():
                self.windows.close_all()
                return process.poll() is not None

            wait_until(answered, 20, "the dialog to close")
            self.assertEqual(process.returncode, 1)

    def test_launching_while_stopping_starts_a_new_run_without_a_dialog(self):
        process = self.start_and_open()
        # A connection that does not finish, so stopping takes a while.
        with socket.create_connection(("127.0.0.1", PORT)) as stuck:
            stuck.send(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n")
            time.sleep(0.3)
            self.windows.close_all()
            # Give the server time to start shutting down.
            time.sleep(1)
            # Either the first takes this as a second launch and starts a new run when it
            # has stopped, or it has already stopped and this is the new run.
            self.start()
            # The first ends with no dialog to wait on.
            process.wait(STOP_SECONDS)
        wait_until(listening, READY_SECONDS, "a new run")
        wait_until(self.windows.closable, READY_SECONDS, "a new window")

    def test_a_taken_peer_port_shows_a_dialog_and_exits_with_an_error(self):
        with socket.socket() as holder:
            holder.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            holder.bind(("0.0.0.0", 27913))
            holder.listen(1)
            process = self.start()
            wait_until(
                lambda: "torrplay failed" in self.log_messages_if_any(),
                READY_SECONDS,
                "the failure",
            )
            self.assertIsNone(process.poll(), "the dialog waits for an answer")

            def answered():
                self.windows.close_all()
                return process.poll() is not None

            wait_until(answered, 20, "the dialog to close")
            self.assertEqual(process.returncode, 1)

    def log_messages_if_any(self):
        try:
            return self.environment.log_messages()
        except FileNotFoundError:
            return []

    def test_launching_during_a_termination_signal_starts_a_new_run(self):
        process = self.start_and_open()
        with socket.create_connection(("127.0.0.1", PORT)) as stuck:
            stuck.send(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n")
            time.sleep(0.3)
            process.send_signal(signal.SIGTERM)
            time.sleep(0.5)
            self.start()
            process.wait(STOP_SECONDS)
        wait_until(listening, READY_SECONDS, "a new run")

    def test_a_second_launch_says_when_a_file_cannot_be_read(self):
        self.start_and_open()
        time.sleep(1)
        before = len(self.windows.closable())
        second = subprocess.run(
            [BINARY, *self.environment.arguments, "/invented/missing.torrent"],
            env=self.environment.variables,
            timeout=20,
            check=False,
        )
        self.assertEqual(second.returncode, 0)
        wait_until(lambda: len(self.windows.closable()) > before, 20, "the notice")

    def test_a_launch_while_stopping_opens_its_file_in_the_new_run(self):
        process = self.start_and_open()
        path = write_torrent(self.environment.root, "Invented Later")
        with socket.create_connection(("127.0.0.1", PORT)) as stuck:
            stuck.send(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n")
            time.sleep(0.3)
            self.windows.close_all()
            time.sleep(0.5)
            second = self.start([path])
            second.wait(20)
            process.wait(STOP_SECONDS)

        def new_run_names_the_file():
            listed = subprocess.run(
                ["pgrep", "-a", "-f", re.escape(self.environment.data)],
                capture_output=True,
                text=True,
                check=False,
            ).stdout
            return path in listed

        # A launch that came after the first had stopped is a new run itself, which has
        # no file to open; this one must have come while it was stopping.
        if second.returncode == 0 and not listening():
            wait_until(new_run_names_the_file, READY_SECONDS, "a new run with the file")
        wait_until(listening, READY_SECONDS, "a new run")

    def test_opens_what_its_command_line_names(self):
        path = write_torrent(self.environment.root, "Invented Launched")
        driver = Driver(self.environment, [path])
        try:
            driver.wait_for_add_page("Invented Launched")
        finally:
            driver.stop()

    def test_a_failed_initial_page_check_stops_webdriver_and_the_application(self):
        failure = RuntimeError("invented initial page failure")
        register_cleanup = self.addCleanup

        class FailingDriver(Driver):
            def script(self, *_):
                register_cleanup(self.stop)
                raise failure

        with self.assertRaises(RuntimeError) as caught:
            FailingDriver(self.environment)
        self.assertIs(caught.exception, failure)
        self.assertFalse(listening())
        with socket.socket() as probe:
            self.assertNotEqual(probe.connect_ex(("127.0.0.1", DRIVER_PORT)), 0)

    def test_a_failed_download_is_reported(self):
        os.makedirs(os.path.join(self.environment.home, "Downloads"), mode=0o500)
        environment = self.environment
        driver = Driver(environment)
        try:
            driver.go("/settings/backup")
            before = len(self.windows.closable())
            driver.click("//button[normalize-space()='Download']")
            wait_until(
                lambda: len(self.windows.closable()) > before, 20, "the notice"
            )
            self.assertEqual(environment.downloads(), [])
        finally:
            driver.stop()
            os.chmod(os.path.join(environment.home, "Downloads"), stat.S_IRWXU)


def main():
    global BINARY
    if len(sys.argv) < 2:
        sys.exit(f"usage: {sys.argv[0]} PATH_TO_BINARY [unittest arguments]")
    BINARY = os.path.abspath(sys.argv[1])
    for port in (PORT, DRIVER_PORT):
        with socket.socket() as probe:
            if probe.connect_ex(("127.0.0.1", port)) == 0:
                sys.exit(f"port {port} is in use, perhaps by what an earlier run left")
    display = subprocess.Popen(
        ["Xvfb", DISPLAY, "-screen", "0", "1280x800x24"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        wait_until(
            lambda: os.path.exists(f"/tmp/.X11-unix/X{DISPLAY[1:]}"), 10, "Xvfb"
        )
        program = unittest.main(argv=[sys.argv[0], *sys.argv[2:]], exit=False)
    finally:
        display.terminate()
        display.wait(10)
    sys.exit(not program.result.wasSuccessful())


if __name__ == "__main__":
    main()
