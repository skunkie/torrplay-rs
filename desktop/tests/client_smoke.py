#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Drives the service edition's client, built without the engine, on a virtual display.

Run it as `dbus-run-session -- python3 tests/client_smoke.py PATH_TO_CLIENT`. A small
HTTP server stands in for the service, so the test is of the client alone: that it
opens the service's page, says when the service does not answer, hands the page what
it is asked to open, and leaves the service running when it closes. It needs what
`smoke.py` needs.
"""

import http.server
import os
import subprocess
import sys
import tempfile
import threading
import time
import unittest

import smoke
from smoke import Windows, wait_until, write_torrent

# Keeps what it is handed as the client's page does, which reads it at once, so a
# reload does not lose it.
# The client's name to the system, which names its log directory.
IDENTIFIER = "org.torrplay.client"

PAGE = b"""<!doctype html><title>Invented service</title><p>Invented service</p>
<script>
function keep() {
  const names = JSON.parse(sessionStorage.getItem("opened") ?? "[]");
  for (const item of window.torrplayInbox?.splice(0) ?? []) names.push(item.name);
  sessionStorage.setItem("opened", JSON.stringify(names));
}
keep();
window.addEventListener("torrplay-inbox", keep);
</script>"""


class Service:
    """Something answering on the service's port, as the service would."""

    def __init__(self):
        self.pages = 0
        # What else the client asked of it, such as to stop, which it must not.
        self.other_requests = []
        service = self

        class Page(http.server.BaseHTTPRequestHandler):
            def refuse(self):
                service.other_requests.append(f"{self.command} {self.path}")
                self.send_response(405)
                self.send_header("Content-Length", "0")
                self.end_headers()

            do_POST = do_PUT = do_PATCH = do_DELETE = refuse

            def do_GET(self):
                service.pages += 1
                self.send_response(200)
                self.send_header("Content-Type", "text/html")
                self.send_header("Content-Length", str(len(PAGE)))
                self.end_headers()
                self.wfile.write(PAGE)

            def log_message(self, *_):
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", smoke.PORT), Page)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def stop(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(10)


class ClientEnvironment(smoke.Environment):
    """A private home, and the client under a name in it, which its processes alone
    carry on their command lines."""

    def __init__(self):
        super().__init__()
        self.binary = os.path.join(self.root, "bin", "torrplay-client")
        os.symlink(smoke.BINARY, self.binary)
        self.marker = self.binary
        # A settings file of its own, absent unless a test writes it, so a
        # service installed on this computer is not the one the client finds.
        self.settings = os.path.join(self.root, "torrplay.env")
        self.variables["TORRPLAY_SETTINGS_FILE"] = self.settings
        self.variables["TORRPLAY_LISTEN"] = f"127.0.0.1:{smoke.PORT}"
        self.arguments = []


class ClientDriver(smoke.Driver):
    """A WebDriver session on the client, which leaves the service alone on stopping."""

    def stop(self):
        self._stop_processes()

    def inbox(self):
        return self.script("return JSON.parse(sessionStorage.getItem('opened') ?? '[]')")


class ClientWindowTests(unittest.TestCase):
    """The client's window on the service's page, in one session."""

    @classmethod
    def setUpClass(cls):
        cls.service = Service()
        cls.environment = ClientEnvironment()
        if os.environ.get("TORRPLAY_SMOKE_SERVICE_PLAYER") == "1":
            player = os.path.join(cls.environment.root, "bin", "torrplayer")
            os.symlink("/bin/true", player)
            cls.environment.variables["TORRPLAY_GPUI_PLAYER"] = player
        cls.torrent = write_torrent(cls.environment.root, "Invented Named")
        cls.driver = ClientDriver(cls.environment, [cls.torrent])

    @classmethod
    def tearDownClass(cls):
        cls.driver.stop()
        cls.service.stop()
        cls.environment.remove()

    def test_client_dock_icon(self):
        windows = Windows()
        self.addCleanup(windows.close_display)
        window = wait_until(lambda: next(iter(windows.closable()), None), 10, "the client window")
        smoke.check_dock_icon(self.environment, window, IDENTIFIER, "icon.png")

    def test_local_page_synchronizes_the_native_language(self):
        path = os.path.join(self.environment.variables["XDG_DATA_HOME"], IDENTIFIER, "client-language")

        def saved(tag):
            if not os.path.isfile(path):
                return False
            with open(path, encoding="utf-8") as file:
                return file.read() == tag

        for tag in ("ru", "en-US"):
            self.driver.script("window.__TORRPLAY_SET_LANGUAGE__(arguments[0])", tag)
            wait_until(lambda: saved(tag), 5, "the desktop language to be saved")

    def test_opens_the_services_page(self):
        wait_until(
            lambda: self.driver.script("return document.title") == "Invented service",
            30,
            "the service's page",
        )
        self.assertEqual(self.driver.script("return location.origin"), smoke.ORIGIN)

    @unittest.skipUnless(os.environ.get("TORRPLAY_SMOKE_SERVICE_PLAYER") == "1", "native playback build")
    def test_exposes_native_player_choices_in_the_local_service_window(self):
        options = self.driver.script(
            "return window.__TORRPLAY_PLAYER_CHOICE__({action: 'options'});"
        )
        self.assertTrue(options["torrplay"])
        self.assertEqual(options["player"], "built_in")
        self.assertFalse(options["installed_configured"])
        self.assertTrue(self.driver.script("""
            const iframe = document.createElement('iframe');
            document.body.append(iframe);
            return typeof iframe.contentWindow.__TORRPLAY_PLAYER_CHOICE__ === 'undefined';
        """))

    def test_the_native_title_bar_is_32_pixels_and_follows_the_web_theme(self):
        import gi

        gi.require_version("Gdk", "3.0")
        gi.require_version("GdkX11", "3.0")
        from gi.repository import Gdk, GdkX11

        display = Gdk.Display.open(smoke.DISPLAY)
        self.assertIsNotNone(display)
        windows = Windows()

        def title_bar_is(tile, divider):
            for xid in windows.closable():
                window = GdkX11.X11Window.foreign_new_for_display(display, xid)
                if window is None or window.get_width() < 360:
                    continue
                # Sample away from the title and buttons. WebDriver only sees the
                # page, so read this column from the native window.
                height = min(window.get_height(), 100)
                image = Gdk.pixbuf_get_from_window(
                    window, window.get_width() // 4, 0, 1, height
                )
                if image is not None:
                    pixels = image.get_pixels()
                    stride = image.get_rowstride()
                    column = [pixels[y * stride : y * stride + 3] for y in range(height)]
                    if tile not in column:
                        continue
                    top = column.index(tile)
                    if column[top : top + 32] == [tile] * 31 + [divider]:
                        return True
            return False

        try:
            self.driver.go("/")
            for theme, tile, divider in [
                ("light", bytes.fromhex("eef2f7"), bytes.fromhex("cbd5e1")),
                ("dark", bytes.fromhex("1e293b"), bytes.fromhex("334155")),
            ]:
                self.driver.script("document.documentElement.dataset.theme = arguments[0]", theme)
                wait_until(lambda: title_bar_is(tile, divider), 10, f"the 32 px {theme} title bar")
        finally:
            display.close()

    def test_hands_the_page_what_its_command_line_names(self):
        wait_until(
            lambda: "Invented Named.torrent" in self.driver.inbox(),
            30,
            "the named file in the page's inbox",
        )

    def test_a_second_launch_hands_over_what_it_names(self):
        # Once the first file is in: before the page loads, only the newest waits.
        wait_until(
            lambda: "Invented Named.torrent" in self.driver.inbox(),
            30,
            "the named file in the page's inbox",
        )
        path = write_torrent(self.environment.root, "Invented Again")
        second = self.environment.start([path])
        self.assertEqual(second.wait(20), 0)
        wait_until(
            lambda: "Invented Again.torrent" in self.driver.inbox(),
            30,
            "the second launch's file in the page's inbox",
        )


class ClientLifecycleTests(unittest.TestCase):
    """Starting and ending the client, each time on its own, with no WebDriver."""

    def setUp(self):
        self.environment = ClientEnvironment()
        self.windows = Windows()

    def tearDown(self):
        self.environment.kill_processes()
        self.environment.remove()

    def close_until_ended(self, process):
        # Again until it ends: a helper window can come up before the dialog does.
        def ended():
            self.windows.close_all()
            return process.poll() is not None

        wait_until(ended, 20, "the client to end")
        return process.returncode

    def test_waiting_client_cannot_acknowledge_another_launch(self):
        import fcntl

        directory = os.path.join(self.environment.variables["XDG_DATA_HOME"], IDENTIFIER)
        os.makedirs(directory, exist_ok=True)
        # Model an owner on another bus. Neither local launch can accept
        # the other's request while the owner holds the data directory.
        with open(os.path.join(directory, "client.lock"), "a") as owner:
            fcntl.flock(owner, fcntl.LOCK_EX)
            torrent = write_torrent(self.environment.root, "Waiting")
            waiting = self.environment.start()
            self.addCleanup(waiting.wait, 5)
            forwarded = self.environment.start([torrent])
            self.addCleanup(forwarded.wait, 5)
            self.assertEqual([waiting.wait(15), forwarded.wait(15)], [1, 1])

    def test_another_data_directory_cannot_take_over_the_bus_name(self):
        service = Service()
        try:
            first = self.environment.start()
            self.addCleanup(first.wait, 5)
            wait_until(lambda: service.pages, smoke.READY_SECONDS, "the first client")
            other = os.path.join(self.environment.root, "other-data")
            second = subprocess.Popen(
                [self.environment.binary],
                env={**self.environment.variables, "XDG_DATA_HOME": other},
            )
            self.addCleanup(second.wait, 5)
            self.assertEqual(second.wait(15), 1)

            # Even when a different session owns the other directory,
            # this session's first window must not receive its launches.
            import fcntl

            with open(os.path.join(other, IDENTIFIER, "client.lock"), "a") as owner:
                fcntl.flock(owner, fcntl.LOCK_EX)
                third = subprocess.Popen(
                    [self.environment.binary],
                    env={**self.environment.variables, "XDG_DATA_HOME": other},
                )
                self.addCleanup(third.wait, 5)
                self.assertEqual(third.wait(15), 1)
            self.assertEqual(service.pages, 1)
            self.assertIsNone(first.poll())
            self.assertEqual(self.close_until_ended(first), 0)
        finally:
            service.stop()

    def test_separate_session_buses_cannot_share_client_data(self):
        service = Service()
        try:
            first = self.environment.start()
            self.addCleanup(first.wait, 5)
            wait_until(lambda: service.pages, smoke.READY_SECONDS, "the first client")
            with tempfile.TemporaryFile() as log:
                second = subprocess.Popen(
                    ["dbus-run-session", "--", self.environment.binary],
                    env=self.environment.variables, stderr=log,
                )
                try:
                    wait_until(lambda: second.poll() is not None or service.pages > 1,
                               15, "the second session to finish starting")
                    self.assertEqual(service.pages, 1, "the second session opened the same client data")
                    self.assertEqual(second.wait(5), 1)
                    log.seek(0)
                    self.assertIn(b"locking TorrPlay Client data", log.read())
                finally:
                    if second.poll() is None:
                        self.close_until_ended(second)
            self.assertIsNone(first.poll())
            self.assertEqual(self.close_until_ended(first), 0)
            replacement = self.environment.start()
            wait_until(lambda: service.pages > 1, smoke.READY_SECONDS, "the replacement client")
            self.assertEqual(self.close_until_ended(replacement), 0)
        finally:
            service.stop()

    def test_startup_dialog_uses_the_saved_language_before_the_page_loads(self):
        directory = os.path.join(self.environment.variables["XDG_DATA_HOME"], IDENTIFIER)
        os.makedirs(directory, exist_ok=True)
        with open(os.path.join(directory, "client-language"), "w", encoding="utf-8") as file:
            file.write("ru")
        self.environment.variables.update(
            LANGUAGE="en_US", LC_ALL="C.UTF-8", NO_AT_BRIDGE="0", GTK_MODULES="atk-bridge",
        )
        process = self.environment.start()
        wait_until(self.windows.closable, smoke.READY_SECONDS, "the dialog")
        subprocess.run(
            [sys.executable, "-c", smoke.NATIVE_BUTTON_ACTION, "Служба TorrPlay не отвечает"],
            env=self.environment.variables, check=True, timeout=20,
        )
        self.assertEqual(self.close_until_ended(process), 1)

    def test_says_when_the_service_does_not_answer(self):
        process = self.environment.start()
        wait_until(self.windows.closable, smoke.READY_SECONDS, "the dialog")
        time.sleep(2)
        self.assertIsNone(process.poll(), "the dialog waits for an answer")
        self.assertEqual(self.close_until_ended(process), 1)

    def test_closing_the_window_ends_the_client_and_asks_nothing_of_the_service(self):
        service = Service()
        try:
            process = self.environment.start()
            # The page, not a window's helper, which comes long before it.
            wait_until(lambda: service.pages, smoke.READY_SECONDS, "the page")
            self.assertEqual(self.close_until_ended(process), 0)
            self.assertEqual(service.other_requests, [])
        finally:
            service.stop()

    def test_finds_the_service_at_the_settings_files_address_first(self):
        # The client's own variable names a port nothing listens on; the
        # settings file, which comes first, names the service's.
        self.environment.variables["TORRPLAY_LISTEN"] = f"127.0.0.1:{smoke.PORT + 1}"
        with open(self.environment.settings, "w", encoding="utf-8") as file:
            file.write(f"# Invented settings\nTORRPLAY_LISTEN=127.0.0.1:{smoke.PORT}\n")
        service = Service()
        try:
            process = self.environment.start()
            wait_until(lambda: service.pages, smoke.READY_SECONDS, "the page")
            self.assertEqual(self.close_until_ended(process), 0)
        finally:
            service.stop()

    def test_says_when_the_listen_address_cannot_be_read(self):
        self.environment.variables["TORRPLAY_LISTEN"] = "every interface"
        process = self.environment.start()
        wait_until(self.windows.closable, smoke.READY_SECONDS, "the dialog")
        time.sleep(2)
        self.assertIsNone(process.poll(), "the dialog waits for an answer")
        self.assertEqual(self.close_until_ended(process), 1)

    def test_logs_where_it_found_the_service(self):
        service = Service()
        try:
            process = self.environment.start()
            log = os.path.join(
                self.environment.variables["XDG_DATA_HOME"],
                IDENTIFIER,
                "logs",
                "client.log",
            )

            def logged():
                if not os.path.exists(log):
                    return False
                with open(log, encoding="utf-8") as file:
                    return "opening the service's page" in file.read()

            wait_until(logged, smoke.READY_SECONDS, "the client's log")
            self.close_until_ended(process)
        finally:
            service.stop()

    def test_says_its_version_and_help_and_refuses_the_services_options(self):
        def run_it(*arguments):
            return subprocess.run(
                [self.environment.binary, *arguments],
                capture_output=True,
                text=True,
                timeout=20,
                check=False,
            )

        self.assertTrue(run_it("--version").stdout.startswith("torrplay-client "))
        help_output = run_it("--help")
        self.assertEqual(help_output.returncode, 0)
        self.assertTrue(help_output.stdout.startswith("Usage: torrplay-client"))
        self.assertRegex(help_output.stdout, r"--offline-help[^\n]+Use as the only argument\.")
        self.assertEqual(run_it("--data-dir", "/invented").returncode, 2)


if __name__ == "__main__":
    smoke.main()
