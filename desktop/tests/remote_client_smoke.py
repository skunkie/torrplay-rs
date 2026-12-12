#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Exercise the Linux service client's isolated remote window on X11.

Run with dbus-run-session and a development or installed client binary on a
test host with a private IPv4 interface. All traffic goes to the fixture.
"""

import fcntl
import http.server
import ipaddress
import os
import json
from pathlib import Path
import shlex
import shutil
import socket
import ssl
import struct
import subprocess
import sys
import threading
import unittest
from urllib.parse import parse_qs, quote, urlsplit

import smoke
from remote_playback_fixture import CURRENT_SESSION, Fixture, LocalDrain, WATCH


def private_address():
    ranges = tuple(
        ipaddress.ip_network(network)
        for network in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16")
    )
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        for _, name in socket.if_nameindex():
            try:
                record = fcntl.ioctl(sock.fileno(), 0x8915, struct.pack("256s", name.encode()))
            except OSError:
                continue
            address = ipaddress.ip_address(record[20:24])
            if any(address in network for network in ranges):
                return str(address)
    raise AssertionError("the test host has no private IPv4 address")


def find_window(windows, environment, title):
    for item in windows.closable():
        properties = subprocess.run(
            ["xprop", "-id", str(item), "WM_NAME"],
            capture_output=True, text=True, check=False, env=environment.variables,
        ).stdout
        if (f'"{title}"' in properties
                or title.startswith(("http://", "https://")) and f'"{title} (' in properties):
            return item
    return None


ENTRY_POINT = json.dumps({
    "links": {
        "self": "/api/v1", "api-catalog": "/.well-known/api-catalog",
        "service-desc": "/api/v1/openapi.yaml", "service-doc": "/api/v1/reference",
        "metrics": "/metrics",
        **{
            key.replace("-", "_"): f"/api/v1/{key}"
            for key in (
                "access-tokens", "backup", "cache-statistics", "log-records",
                "password", "playback-tokens", "profiles", "settings", "statistics",
                "native-playback-grants", "native-playback-sessions",
                "system", "torrent-previews", "torrents",
            )
        },
    },
}).encode()


def openssl(*arguments):
    subprocess.run(["openssl", *arguments], stdout=subprocess.DEVNULL,
                   stderr=subprocess.PIPE, check=True, timeout=20)


def certificate_context(certificate, key):
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(certificate, key)
    return context


def untrusted_tls_context(root):
    certificate = root / "untrusted.pem"
    key = root / "untrusted.key"
    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
            "-subj", "/CN=127.0.0.1", "-addext", "subjectAltName=IP:127.0.0.1",
            "-keyout", key, "-out", certificate)
    return certificate_context(certificate, key)


def tls_context(environment):
    root = Path(environment.root)
    ca = root / "fixture-ca.pem"
    ca_key = root / "fixture-ca.key"
    certificate = root / "fixture.pem"
    key = root / "fixture.key"
    request = root / "fixture.csr"
    extensions = root / "fixture.ext"
    extensions.write_text("subjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth\n")

    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
            "-subj", "/CN=TorrPlay temporary fixture CA",
            "-addext", "basicConstraints=critical,CA:true",
            "-addext", "keyUsage=critical,keyCertSign", "-keyout", ca_key, "-out", ca)
    openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=127.0.0.1",
            "-keyout", key, "-out", request)
    openssl("x509", "-req", "-in", request, "-CA", ca, "-CAkey", ca_key, "-CAcreateserial",
            "-extfile", extensions, "-days", "1", "-out", certificate)
    environment.variables["SSL_CERT_FILE"] = str(ca)
    trust_library = root / "remote-tls-trust.so"
    flags = subprocess.check_output(["pkg-config", "--cflags", "--libs", "gio-2.0"],
                                    text=True, timeout=10)
    subprocess.run(["cc", "-shared", "-fPIC", "-o", trust_library,
                    Path(__file__).with_name("remote_tls_trust.c").resolve(), *shlex.split(flags)],
                   check=True, timeout=20)
    wrapper = root / "trusted-desktop"
    wrapper.write_text(
        '#!/bin/sh\nLD_PRELOAD="$TORRPLAY_SMOKE_TLS" exec "$TORRPLAY_SMOKE_DESKTOP" "$@"\n',
    )
    wrapper.chmod(0o700)
    environment.variables["TORRPLAY_SMOKE_CA"] = str(ca)
    environment.variables["TORRPLAY_SMOKE_TLS"] = str(trust_library)
    environment.variables["TORRPLAY_SMOKE_DESKTOP"] = environment.binary
    environment.binary = str(wrapper)
    return certificate_context(certificate, key)


class TlsFixtureServer(http.server.ThreadingHTTPServer):
    daemon_threads = False

    def __init__(self, address, handler, context):
        self.context = context
        super().__init__(address, handler)

    def process_request_thread(self, request, client_address):
        # A WebKit preconnection can wait before sending its TLS greeting.
        # Keep that handshake out of the accept loop so it cannot block Retry.
        try:
            request.settimeout(10)
            request = self.context.wrap_socket(request, server_side=True)
        except OSError:
            request.close()  # Includes a client rejecting the fixture CA.
            return
        super().process_request_thread(request, client_address)


PAGE = b"""<!doctype html><title>Isolated fixture</title>
<script>
const view = window.__TAURI_INTERNALS__ ? "local" : "remote";
const previous = localStorage.getItem("fixture-view") || "empty";
localStorage.setItem("fixture-view", view);
fetch("/observed/" + view + "/" + previous);
const cookieName = "fixture-view=";
const previousCookie = document.cookie.split("; ")
    .find((cookie) => cookie.startsWith(cookieName))?.slice(cookieName.length) || "empty";
document.cookie = cookieName + view + "; Max-Age=3600; Path=/; SameSite=Lax";
fetch("/observed-cookie/" + view + "/" + previousCookie);
window.addEventListener("torrplay-inbox", () => {
    const item = window.torrplayInbox.at(-1);
    if (item.kind === "magnet") {
        fetch("/observed/" + view + "/magnet/" + encodeURIComponent(item.uri));
    }
});
</script>
<p>TorrPlay test service</p>"""


# Dismiss the transient progress warning through GTK's accessible controls.
NATIVE_PROGRESS_WARNING = smoke.NATIVE_BUTTON_ACTION.split("Atspi.init()")[0] + r"""
Atspi.init()
desktop = Atspi.get_desktop(0)
for _ in range(60):
    for app_index in range(desktop.get_child_count()):
        app = desktop.get_child_at_index(app_index)
        try:
            for index in range(app.get_child_count()):
                window = app.get_child_at_index(index)
                warning = find(window, lambda item: item.get_name() in (
                    "TorrPlayer could not confirm that progress was saved.",
                    "TorrPlayer не удалось подтвердить сохранение позиции."), 7)
                if warning is not None:
                    button = find(window, lambda item: item.get_role() == Atspi.Role.PUSH_BUTTON
                                  and item.get_name() in ("OK", "ОК"), 7)
                    if button is not None and button.get_action_iface().do_action(0):
                        raise SystemExit(0)
        except GLib.Error:
            continue
    time.sleep(0.15)
raise SystemExit("could not dismiss the playback warning")
"""


NATIVE_PAGE_STATE = smoke.NATIVE_BUTTON_ACTION.split("Atspi.init()")[0] + r"""
Atspi.init()
desktop = Atspi.get_desktop(0)
deadline = time.monotonic() + (14 if sys.argv[2] == "certificate" else 6)
while time.monotonic() < deadline:
    for app_index in range(desktop.get_child_count()):
        app = desktop.get_child_at_index(app_index)
        try:
            for index in range(app.get_child_count()):
                window = app.get_child_at_index(index)
                title = window.get_name() or ""
                if title != sys.argv[1] and not title.startswith(sys.argv[1] + " ("):
                    continue
                if sys.argv[2] == "remote-menu":
                    browser = find(window, lambda item: item.get_name() in (
                        "Open in browser", "Открыть в браузере")
                        and item.get_state_set().contains(Atspi.StateType.SHOWING), 12)
                    if browser is not None:
                        connect = find(window, lambda item: item.get_name() in (
                            "Connect to Server…", "Подключиться к серверу…"), 12)
                        if connect is not None:
                            raise SystemExit("the remote Menu offered to connect to a server")
                        raise SystemExit(0)
                    continue
                if sys.argv[2] == "approval":
                    approval = find(window, lambda item: item.get_name() in (
                        "Allow the unencrypted connection to use this address.",
                        "Разрешите соединение без шифрования для этого адреса.")
                        and item.get_state_set().contains(Atspi.StateType.SHOWING), 7)
                    if approval is not None:
                        raise SystemExit(0)
                    continue
                if sys.argv[2] in ("certificate", "error", "rejected"):
                    messages = (
                        ("The server's certificate could not be verified.",
                         "Не удалось проверить сертификат сервера.") if sys.argv[2] == "certificate"
                        else ("Could not load the server page.", "Не удалось открыть страницу сервера.")
                    )
                    failure = find(window, lambda item: item.get_name() in messages
                        and item.get_state_set().contains(Atspi.StateType.SHOWING), 7)
                    if failure is None:
                        continue
                    if sys.argv[2] in ("certificate", "error"):
                        raise SystemExit(0)
                play = find(window, lambda item: item.get_role() == Atspi.Role.PUSH_BUTTON
                            and item.get_name() in (
                                "Play in TorrPlayer", "Воспроизвести в TorrPlayer")
                            and item.get_state_set().contains(Atspi.StateType.SHOWING), 18)
                enabled = play is not None and play.get_state_set().contains(Atspi.StateType.SENSITIVE)
                if sys.argv[2] == "rejected":
                    if enabled:
                        raise SystemExit("remote Play is enabled on the rejected page")
                    raise SystemExit(0)
                if not enabled:
                    continue
                if sys.argv[2] == "ready":
                    raise SystemExit(0)
                if sys.argv[2] == "play":
                    if play.get_action_iface().do_action(0):
                        raise SystemExit(0)
                    continue
                link = find(window, lambda item: item.get_role() == Atspi.Role.LINK
                            and item.get_name() == "Unavailable page", 14)
                if link is not None and link.get_action_iface().do_action(0):
                    raise SystemExit(0)
        except GLib.Error:
            continue
    time.sleep(0.2)
raise SystemExit("could not verify the expected remote page state: " + sys.argv[2])
"""

NATIVE_RECENT_SERVER = smoke.NATIVE_BUTTON_ACTION.split("Atspi.init()")[0] + r"""
Atspi.init()
desktop = Atspi.get_desktop(0)
opened = False
selected = False
for _ in range(45):
    for index in range(desktop.get_child_count()):
        app = desktop.get_child_at_index(index)
        try:
            dialog = find(app, lambda item: item.get_name() in (
                "Connect to Server…", "Подключиться к серверу…")
                and item.get_role() in (Atspi.Role.DIALOG, Atspi.Role.FRAME), 4)
            if dialog is None:
                continue
            if not opened and len(sys.argv) == 5:
                def editable(item):
                    return (item.get_role() in (Atspi.Role.TEXT, Atspi.Role.ENTRY)
                            and item.get_editable_text_iface() is not None)

                field = find(dialog, editable, 8)
                name = find(dialog, lambda item: item != field and editable(item), 8)
                if field is None or name is None:
                    continue
                if sys.argv[2] == "edit":
                    if (field.get_editable_text_iface().set_text_contents(sys.argv[3])
                            and name.get_editable_text_iface().set_text_contents(sys.argv[4])):
                        raise SystemExit(0)
                    continue
                if (Atspi.Text.get_text(field, 0, -1), Atspi.Text.get_text(name, 0, -1)) != tuple(sys.argv[3:]):
                    continue
            if not opened:
                choices = find(dialog, lambda item: item.get_role() == Atspi.Role.COMBO_BOX, 8)
                if choices is not None:
                    opened = choices.get_action_iface().do_action(0)
                continue
            if not selected:
                recent = find(app, lambda item: (item.get_name() or "").endswith(f"({sys.argv[1]})")
                              and item.get_action_iface() is not None, 14)
                if recent is not None:
                    selected = recent.get_action_iface().do_action(0)
                continue
            address = find(dialog, lambda item: item.get_role() in (Atspi.Role.TEXT, Atspi.Role.ENTRY)
                           and item.get_text_iface() is not None
                           and Atspi.Text.get_text(item, 0, -1) == sys.argv[1], 8)
            if address is not None:
                raise SystemExit(0)
        except GLib.Error:
            continue
    time.sleep(0.15)
raise SystemExit("could not select the last connected server")
"""


class RemoteWindowTests(unittest.TestCase):
    def test_last_connected_updates_after_success_and_refreshes_the_open_dialog(self):
        environment = smoke.Environment()
        self.addCleanup(shutil.rmtree, environment.root)
        environment.arguments = []
        settings = (Path(environment.variables["XDG_CONFIG_HOME"])
                    / "org.torrplay.client" / "remote-servers.json")
        settings.parent.mkdir(parents=True)
        bookmarks = [{"origin": "https://saved.example", "name": "Saved server"}]
        settings.write_text(json.dumps({
            "format_version": 1, "saved_servers": bookmarks, "lan_http_approvals": [],
        }))
        address = private_address()
        first = Fixture(ENTRY_POINT)
        second = Fixture(ENTRY_POINT, page_status=404)
        retry_started = threading.Event()
        release_page = threading.Event()

        class DelayedPage(second.handle()):
            def do_GET(self):
                if self.path == "/" and second.page_status == 200:
                    retry_started.set()
                    if not release_page.wait(15):
                        self.send(b"", 503)
                        return
                super().do_GET()

        def preferences():
            return json.loads(settings.read_text())

        def native(script, *args):
            subprocess.run([sys.executable, "-c", script, *args],
                           env=environment.variables, check=True, timeout=15)

        windows = smoke.Windows()
        self.addCleanup(windows.close_display)
        with (http.server.ThreadingHTTPServer((address, 0), first.handle()) as first_service,
              http.server.ThreadingHTTPServer((address, 0), DelayedPage) as second_service):
            services = (first_service, second_service)
            threads = [threading.Thread(target=service.serve_forever) for service in services]
            for thread in threads:
                thread.start()
            a, b = (f"http://{address}:{service.server_port}" for service in services)
            environment.variables["TORRPLAY_LISTEN"] = a.removeprefix("http://")
            environment.variables["TORRPLAY_SETTINGS_FILE"] = f"{environment.root}/absent.env"
            try:
                app = environment.start(("--server", a, "--allow-lan-http"))
                try:
                    smoke.wait_until(lambda: preferences().get("last_connected") == a,
                                     smoke.READY_SECONDS, "first successful connection")
                    self.assertEqual(windows.close_all(), 1)
                    self.assertEqual(app.wait(timeout=15), 0)
                finally:
                    if app.poll() is None:
                        app.terminate()
                        app.wait(timeout=10)

                app = environment.start(("--server", b, "--allow-lan-http"))
                try:
                    native(NATIVE_PAGE_STATE, b, "error")
                    self.assertEqual(preferences()["last_connected"], a)
                    second.page_status = 200
                    native(smoke.NATIVE_BUTTON_ACTION, b, "Retry", "Повторить")
                    self.assertTrue(retry_started.wait(10), "the second page has not started loading")
                    self.assertEqual(environment.start().wait(timeout=10), 0)
                    native(smoke.NATIVE_BUTTON_ACTION, "TorrPlay Client", "Menu", "Меню")
                    native(smoke.NATIVE_BUTTON_ACTION, "TorrPlay Client",
                           "Connect to Server…", "Подключиться к серверу…")
                    draft = ("https://draft.example", "Draft server name")
                    native(NATIVE_RECENT_SERVER, b, "edit", *draft)
                    release_page.set()
                    smoke.wait_until(lambda: preferences().get("last_connected") == b,
                                     smoke.READY_SECONDS, "successful retry changing Last connected")
                    native(NATIVE_RECENT_SERVER, b, "verify", *draft)
                    self.assertEqual(preferences()["saved_servers"], bookmarks)
                    self.assertEqual(preferences()["lan_http_approvals"], [a, b])
                    native(smoke.NATIVE_BUTTON_ACTION, "", "Cancel", "Отмена")
                    smoke.wait_until(
                        lambda: all(find_window(windows, environment, title) is None for title in
                                    ("Connect to Server…", "Подключиться к серверу…")),
                        10, "Connect dialog closing",
                    )
                    self.assertEqual(windows.close_all(), 2)
                    self.assertEqual(app.wait(timeout=15), 0)
                finally:
                    if app.poll() is None:
                        app.terminate()
                        app.wait(timeout=10)
            finally:
                release_page.set()
                for service in services:
                    service.shutdown()
                for thread in threads:
                    thread.join(10)
                    self.assertFalse(thread.is_alive())

    @unittest.skipUnless(os.environ.get("TORRPLAY_SMOKE_SERVICE_PLAYER") == "1", "service-player build")
    def test_native_profile_resume_and_episode_switch_save(self):
        self.playback(cold_switch=False)

    @unittest.skipUnless(os.environ.get("TORRPLAY_SMOKE_SERVICE_PLAYER") == "1", "service-player build")
    def test_trusted_https_native_profile_resume_and_episode_switch_save(self):
        self.playback(cold_switch=False, https=True)

    @unittest.skipUnless(os.environ.get("TORRPLAY_SMOKE_SERVICE_PLAYER") == "1", "service-player build")
    def test_closing_companion_during_a_cold_switch_saves_the_outgoing_episode(self):
        self.playback(cold_switch=True)

    @unittest.skipUnless(os.environ.get("TORRPLAY_SMOKE_SERVICE_PLAYER") == "1", "service-player build")
    def test_canceled_switch_deletes_a_late_preload_before_revoking_the_token(self):
        self.playback(cold_switch=True, delayed_preload=True)

    @unittest.skipUnless(os.environ.get("TORRPLAY_SMOKE_SERVICE_PLAYER") == "1", "service-player build")
    def test_remote_window_reports_an_unconfirmed_final_save_before_closing(self):
        self.playback(cold_switch=False, refuse_final_save=True)

    @unittest.skipUnless(os.environ.get("TORRPLAY_SMOKE_SERVICE_PLAYER") == "1", "service-player build")
    def test_queued_reconnect_keeps_the_window_available_if_approval_is_revoked(self):
        self.playback(cold_switch=False, refuse_final_save=True, revoke_reconnect=True)

    @unittest.skipUnless(os.environ.get("TORRPLAY_SMOKE_SERVICE_PLAYER") == "1", "service-player build")
    def test_remote_window_closes_silently_if_playback_is_still_starting(self):
        self.playback(cold_switch=False, cancel_startup=True)

    @unittest.skipUnless(os.environ.get("TORRPLAY_SMOKE_SERVICE_PLAYER") == "1", "service-player build")
    def test_switching_to_built_in_waits_for_the_native_final_save(self):
        self.playback(cold_switch=False, hold_final_save=True)

    @unittest.skipUnless(os.environ.get("TORRPLAY_SMOKE_SERVICE_PLAYER") == "1", "service-player build")
    def test_rejected_watch_page_cannot_enable_native_play(self):
        self.playback(cold_switch=False, page_status=404)

    @unittest.skipUnless(os.environ.get("TORRPLAY_SMOKE_SERVICE_PLAYER") == "1", "service-player build")
    def test_later_navigation_failure_disables_native_play_and_allows_retry(self):
        self.playback(cold_switch=False, late_navigation=True)

    @unittest.skipUnless(os.environ.get("TORRPLAY_SMOKE_SERVICE_PLAYER") == "1", "service-player build")
    def test_returning_to_an_episode_keeps_its_unconfirmed_completion_warning(self):
        self.playback(cold_switch=False, lose_completion=True)

    def playback(self, cold_switch, page_status=200, refuse_final_save=False, cancel_startup=False,
                 late_navigation=False, lose_completion=False, revoke_reconnect=False,
                 delayed_preload=False, https=False, hold_final_save=False):
        environment = smoke.Environment()
        self.addCleanup(shutil.rmtree, environment.root)
        environment.arguments = []
        root = Path(environment.root)
        player = root / "remote-player"
        fixture_path = Path(__file__).with_name("remote_playback_fixture.py").resolve()
        player.write_text(
            f"#!/bin/sh\nexec {sys.executable} '{fixture_path}' '{root}' \"$@\" 2>'{root / 'player.stderr'}'\n"
        )
        player.chmod(0o700)
        environment.variables["TORRPLAY_GPUI_PLAYER"] = str(player)
        if cold_switch:
            (root / "cold-switch").touch()
        if cancel_startup:
            (root / "wait-for-startup-cancel").touch()
        if lose_completion:
            (root / "unretained-completion").touch()
        fixture = Fixture(ENTRY_POINT, cold_switch=cold_switch, page_status=page_status,
                          late_navigation=late_navigation, delayed_preload=delayed_preload,
                          hold_final_save=hold_final_save)
        address = "127.0.0.1" if https else private_address()
        server = (TlsFixtureServer((address, 0), fixture.handle(), tls_context(environment))
                  if https else http.server.ThreadingHTTPServer((address, 0), fixture.handle()))
        with server as service:
            test_thread = threading.Thread(target=service.serve_forever)
            test_thread.start()
            try:
                scheme = "https" if https else "http"
                own = f"{scheme}://{address}:{service.server_port}"
                if lose_completion:
                    fixture.block_completion_journal = (
                        Path(environment.variables["XDG_DATA_HOME"]) / "org.torrplay.client"
                        / "remote-player-progress" / own.encode().hex() / "progress.json"
                    )
                    (root / "completion-journal-path").write_text(str(fixture.block_completion_journal))
                windows = smoke.Windows()
                self.addCleanup(windows.close_display)
                arguments = ("--server", own) if https else ("--server", own, "--allow-lan-http")
                app = environment.start(arguments)
                try:
                    def check_page_state(state):
                        subprocess.run([sys.executable, "-c", NATIVE_PAGE_STATE, own, state],
                                       env=environment.variables, check=True, timeout=15)

                    if late_navigation:
                        check_page_state("follow-link")
                        check_page_state("rejected")
                        self.assertIn(f"GET {WATCH[1]}", fixture.requests)
                        subprocess.run([sys.executable, "-c", smoke.NATIVE_BUTTON_ACTION,
                                        own, "Retry", "Повторить"],
                                       env=environment.variables, check=True, timeout=15)
                        check_page_state("ready")
                        settings = (Path(environment.variables["XDG_CONFIG_HOME"])
                                    / "org.torrplay.client" / "remote-servers.json")
                        preferences = json.loads(settings.read_text())
                        self.assertEqual(preferences["last_connected"], own)
                        self.assertEqual(preferences["saved_servers"], [])
                        self.assertEqual(fixture.requests.count("GET /api/v1"), 2)
                        self.assertEqual(fixture.exchanges, 0)
                        self.assertEqual(windows.close_all(), 1)
                    elif page_status == 200:
                        self.exercise_player(environment, windows, own, fixture, refuse_final_save,
                                             cancel_startup, lose_completion, revoke_reconnect)
                    else:
                        smoke.wait_until(lambda: "GET /" in fixture.requests, smoke.READY_SECONDS,
                                         "the request for the rejected page")
                        check_page_state("rejected")
                        self.assertEqual(fixture.exchanges, 0)
                        self.assertEqual(windows.close_all(), 1)
                    self.assertEqual(app.wait(timeout=20), 0)
                finally:
                    if fixture.final_save_release is not None:
                        fixture.final_save_release.set()
                    if app.poll() is None:
                        app.terminate()
                        app.wait(timeout=10)
            finally:
                service.shutdown()
                test_thread.join(10)

    def exercise_player(self, environment, windows, own, fixture, refuse_final_save, cancel_startup,
                        lose_completion, revoke_reconnect):
        def native(script, *args):
            subprocess.run([sys.executable, "-c", script, *args], env=environment.variables,
                           check=True, timeout=15)

        smoke.wait_until(lambda: fixture.browser and fixture.frame_browser, smoke.READY_SECONDS,
                         "the remote Watch route and its subframe")
        for page, bridge in ((fixture.browser, "true"), (fixture.frame_browser, "false")):
            transports = parse_qs(page)
            self.assertEqual(transports["bridge"], [bridge])
            for transport in ("tauri", "wry", "webkit", "privileged"):
                self.assertEqual(transports[transport], ["false"])
        smoke.wait_until(lambda: fixture.play_control_ready.is_set() or fixture.errors,
                         smoke.READY_SECONDS, "the in-page native playback control")
        self.assertEqual(fixture.errors, [])
        native(NATIVE_PAGE_STATE, own, "play")
        smoke.wait_until(lambda: fixture.exchanges or fixture.errors, smoke.READY_SECONDS,
                         "the page's grant being exchanged")
        self.assertEqual(fixture.errors, [])
        self.assertEqual(fixture.exchanges, 1)
        self.assertFalse(fixture.requested_profiles)
        self.assertFalse(fixture.signed_in)
        root = Path(environment.root)
        if cancel_startup:
            smoke.wait_until(lambda: (root / "companion-still-starting").exists(),
                             smoke.READY_SECONDS, "the companion awaiting its first sample")
            polls = fixture.play_pending_polls
            smoke.wait_until(lambda: fixture.play_pending_polls > polls or fixture.play_control_started.is_set(),
                             5, "the bridge reporting that startup is still pending")
            self.assertFalse(fixture.play_control_started.is_set())
            self.assertEqual(windows.close_all(), 1)
            smoke.wait_until(lambda: fixture.revoked, 15, "native credential revocation")
            self.assertEqual(fixture.errors, [])
            self.assertEqual(fixture.changes, [])
            return
        smoke.wait_until(lambda: fixture.play_control_started.is_set() or fixture.errors,
                         smoke.READY_SECONDS, "the page acknowledging the first playback sample")
        self.assertEqual(fixture.errors, [])
        if fixture.cold_switch:
            if fixture.preload_reply is not None:
                self.assertTrue(fixture.preload_created.wait(8), fixture.errors)
                self.assertEqual(windows.close_all(), 1)
                (root / "close-companion").touch()
                threading.Event().wait(0.5)
                self.assertFalse(fixture.revoked, "the token was revoked before preload cleanup")
                fixture.preload_reply.set()
                self.assertTrue(fixture.preload_cancel_requested.wait(5), fixture.requests)
                threading.Event().wait(0.5)
                self.assertFalse(fixture.revoked, "the token was revoked while cleanup was pending")
                fixture.preload_cancel_reply.set()
                smoke.wait_until(lambda: fixture.revoked, 10, "native credential revocation")
                deletes = [request for request in fixture.requests if request.startswith("DELETE ")]
                self.assertGreaterEqual(len(deletes), 2, fixture.requests)
                self.assertIn("/preloads/", deletes[-2])
                self.assertEqual(deletes[-1], f"DELETE {CURRENT_SESSION}")
                self.assertEqual(fixture.errors, [])
                return
            smoke.wait_until(lambda: fixture.waiting_for_preload, smoke.READY_SECONDS,
                             "the queued next episode preload")
            (root / "close-companion").touch()
            smoke.wait_until(lambda: fixture.revoked, 8,
                             "native credential revocation with a queued preload")
            self.assertEqual(fixture.errors, [])
            self.assertEqual((root / "player.stderr").read_text(), "")
            self.assertEqual(fixture.changes, [(0, 23, True), (0, 29, True)])
            self.assertEqual(windows.close_all(), 1)
            return
        smoke.wait_until(lambda: (root / "companion-ready").exists()
                         or (root / "player.stderr").exists() and (root / "player.stderr").stat().st_size
                         or fixture.errors,
                         smoke.READY_SECONDS, "both episode switches")
        self.assertEqual(fixture.errors, [])
        self.assertEqual((root / "player.stderr").read_text(), "")
        self.assertTrue((root / "companion-ready").exists())
        if fixture.final_save_release is not None:
            fixture.stop_requested = True
            self.assertTrue(fixture.final_save_received.wait(4), fixture.requests)
            self.assertFalse(fixture.stop_ack.wait(0.5), "Stop acknowledged before the final save settled")
            fixture.final_save_release.set()
            self.assertTrue(fixture.stop_ack.wait(5), fixture.requests)
            self.assertTrue(fixture.revoked, "Stop acknowledged before the native session ended")
            self.assertEqual(fixture.changes, [(0, 23, True), (1, 52, False), (0, 29, True)])
            self.assertEqual(windows.close_all(), 1)
            return
        fixture.refuse_progress = refuse_final_save
        remote, = windows.closable()
        windows.close(remote)
        smoke.wait_until(lambda: fixture.revoked, 15, "native credential revocation")
        self.assertEqual(fixture.errors, [])
        if refuse_final_save or lose_completion:
            warning = smoke.wait_until(
                lambda: find_window(windows, environment, "Play in TorrPlayer")
                or find_window(windows, environment, "Воспроизвести в TorrPlayer"),
                10, "the final progress warning",
            )
            properties = subprocess.check_output(
                ["xprop", "-id", str(warning), "WM_TRANSIENT_FOR"],
                text=True, env=environment.variables, timeout=5,
            )
            self.assertIn(f"window id # {remote:#x}", properties)
            if refuse_final_save:
                self.assertEqual(environment.start(("--server", own)).wait(timeout=10), 0)
                self.assertEqual(fixture.requests.count("GET /api/v1"), 1,
                                 "reconnect waits for the closing playback window")
                if revoke_reconnect:
                    requests = list(fixture.requests)
                    settings = (Path(environment.variables["XDG_CONFIG_HOME"])
                                / "org.torrplay.client" / "remote-servers.json")
                    prefs = json.loads(settings.read_text())
                    prefs["lan_http_approvals"].remove(own)
                    updated = settings.with_suffix(".tmp")
                    updated.write_text(json.dumps(prefs))
                    updated.replace(settings)
            native(NATIVE_PROGRESS_WARNING)
        if lose_completion:
            self.assertTrue(fixture.blocked_completion)
            self.assertEqual(fixture.changes, [(1, 52, False), (0, 29, True)])
        elif refuse_final_save:
            self.assertEqual(fixture.changes, [(0, 23, True), (1, 52, False)])
            journal, = Path(environment.variables["XDG_DATA_HOME"]).rglob("progress.json")
            pending, = json.loads(journal.read_text())["pending"]
            self.assertEqual(pending["sample"]["position_seconds"], 29)
            if revoke_reconnect:
                native(NATIVE_PAGE_STATE, own, "approval")
                self.assertEqual(fixture.requests, requests,
                                 "reconnect made a request after approval was revoked")
                fixture.browser = None
                self.assertEqual(environment.start(("--server", own, "--allow-lan-http")).wait(timeout=10), 0)
                smoke.wait_until(lambda: fixture.browser, smoke.READY_SECONDS,
                                 "the remote page after renewing LAN approval")
            else:
                smoke.wait_until(lambda: fixture.requests.count("GET /api/v1") == 2,
                                 smoke.READY_SECONDS, "reconnect after the closing window")
            reopened = smoke.wait_until(
                lambda: (window := find_window(windows, environment, own)) and window != remote and window,
                smoke.READY_SECONDS, "the newly opened remote window",
            )
            windows.close(reopened)
        else:
            self.assertEqual(fixture.changes, [(0, 23, True), (1, 52, False), (0, 29, True)])

    def test_a_blocked_automatic_frame_does_not_open_a_native_notice(self):
        environment = smoke.Environment()
        self.addCleanup(shutil.rmtree, environment.root)
        environment.arguments = []
        windows = smoke.Windows()
        self.addCleanup(windows.close_display)
        fixture = Fixture(ENTRY_POINT, blocked_frame=True)
        address = private_address()
        with http.server.ThreadingHTTPServer((address, 0), fixture.handle()) as service:
            worker = threading.Thread(target=service.serve_forever)
            worker.start()
            origin = f"http://{address}:{service.server_port}"
            app = environment.start(("--server", origin, "--allow-lan-http"))
            try:
                smoke.wait_until(lambda: "GET /blocked-frame-complete" in fixture.requests,
                                 smoke.READY_SECONDS, "the page finishing after the blocked frame")
                self.assertIn("GET /blocked-frame", fixture.requests)
                window = smoke.wait_until(lambda: find_window(windows, environment, origin),
                                          smoke.READY_SECONDS, "the remote window")
                settings = (Path(environment.variables["XDG_CONFIG_HOME"])
                            / "org.torrplay.client" / "remote-servers.json")

                def connected():
                    return settings.exists() and json.loads(settings.read_text()).get("last_connected") == origin

                smoke.wait_until(connected, smoke.READY_SECONDS,
                                 "the shell accepting the completed main page")
                self.assertEqual(windows.closable(), [window])
                windows.close(window)
                self.assertEqual(app.wait(timeout=15), 0)
            finally:
                if app.poll() is None:
                    app.terminate()
                    app.wait(timeout=5)
                service.shutdown()
                worker.join(10)

    def test_https_probe_success_with_webkit_certificate_failure(self):
        self.https_page_retry(failure="certificate")

    def test_https_probe_success_with_webkit_transport_failure_then_retry(self):
        self.https_page_retry(failure="error")

    def https_page_retry(self, *, failure):
        environment = smoke.Environment()
        self.addCleanup(shutil.rmtree, environment.root)
        environment.arguments = []
        trusted_context = tls_context(environment)
        untrusted_context = untrusted_tls_context(Path(environment.root)) if failure == "certificate" else None
        fixture = Fixture(ENTRY_POINT)
        original = fixture.handle()
        allow_page = threading.Event()

        class Page(original):
            def do_GET(self):
                if not allow_page.is_set():
                    if self.path == "/api/v1" and untrusted_context is not None:
                        # The probe already completed its TLS handshake. Give
                        # WebKit an untrusted certificate for the next handshake.
                        self.server.context = untrusted_context
                    if self.path == "/" and untrusted_context is None:
                        fixture.requests.append("GET / (dropped)")
                        self.connection.shutdown(socket.SHUT_RDWR)
                        return
                super().do_GET()

        with TlsFixtureServer(("127.0.0.1", 0), Page, trusted_context) as service:
            origin = f"https://127.0.0.1:{service.server_port}"
            worker = threading.Thread(target=service.serve_forever)
            worker.start()
            try:
                windows = smoke.Windows()
                self.addCleanup(windows.close_display)
                app = environment.start(("--server", origin))
                try:
                    self.assertTrue(fixture.probed.wait(smoke.READY_SECONDS),
                                    "the native HTTPS probe did not reach the fixture")
                    result = subprocess.run([sys.executable, "-c", NATIVE_PAGE_STATE, origin, failure],
                                            env=environment.variables, timeout=20)
                    if result.returncode:
                        log = (Path(environment.variables["XDG_DATA_HOME"])
                               / "org.torrplay.client/logs/client.log")
                        self.fail(f"Missing {failure} state. Requests: {fixture.requests}\n{log.read_text()}")
                    self.assertEqual(fixture.requests.count("GET /api/v1"), 1)
                    self.assertEqual("GET / (dropped)" in fixture.requests, failure == "error")
                    self.assertNotIn("GET /", fixture.requests)
                    self.assertFalse(fixture.browser)

                    allow_page.set()
                    service.context = trusted_context
                    subprocess.run([sys.executable, "-c", smoke.NATIVE_BUTTON_ACTION,
                                    origin, "Retry", "Повторить"],
                                   env=environment.variables, check=True, timeout=15)
                    smoke.wait_until(lambda: fixture.requests.count("GET /api/v1") == 2,
                                     smoke.READY_SECONDS, "the repeated successful HTTPS probe")
                    smoke.wait_until(lambda: fixture.browser, smoke.READY_SECONDS,
                                     "WebKit opening the HTTPS page after retrying")
                    probes = [index for index, request in enumerate(fixture.requests)
                              if request == "GET /api/v1"]
                    self.assertGreater(fixture.requests.index("GET /"), probes[-1], fixture.requests)
                    self.assertEqual(fixture.errors, [])
                    self.assertEqual(windows.close_all(), 1)
                    self.assertEqual(app.wait(timeout=10), 0)
                finally:
                    if app.poll() is None:
                        app.terminate()
                        app.wait(timeout=10)
            finally:
                service.shutdown()
                worker.join(10)
                self.assertFalse(worker.is_alive())

    def test_an_untrusted_https_certificate_never_loads_the_page(self):
        environment = smoke.Environment()
        self.addCleanup(shutil.rmtree, environment.root)
        environment.arguments = []
        requests = []

        class Page(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                requests.append(self.path)
                self.send_response(500)
                self.end_headers()

        context = untrusted_tls_context(Path(environment.root))
        with TlsFixtureServer(("127.0.0.1", 0), Page, context) as service:
            port = service.server_port
            thread = threading.Thread(target=service.serve_forever)
            thread.start()
            try:
                windows = smoke.Windows()
                self.addCleanup(windows.close_display)
                process = environment.start(("--server", f"https://127.0.0.1:{port}"))
                try:
                    log = Path(environment.variables["XDG_DATA_HOME"]) / "org.torrplay.client/logs/client.log"
                    smoke.wait_until(
                        lambda: log.exists() and "failure=Certificate" in log.read_text(),
                        smoke.READY_SECONDS, "the certificate error",
                    )
                    self.assertEqual(requests, [])
                    self.assertEqual(windows.close_all(), 1)
                    self.assertEqual(process.wait(timeout=10), 0)
                finally:
                    if process.poll() is None:
                        process.terminate()
                        process.wait(timeout=10)
            finally:
                service.shutdown()
                thread.join(10)

    def test_remote_and_local_windows_keep_separate_sign_ins(self):
        events = []
        cookie_events = []

        class Page(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                path = urlsplit(self.path).path
                events.append((path, self.headers.get("Authorization")))
                if path.startswith("/observed-cookie/"):
                    cookie_events.append((path, self.headers.get("Cookie")))
                if path == "/api/v1":
                    body, content_type = ENTRY_POINT, "application/json"
                elif path == "/":
                    body, content_type = PAGE, "text/html"
                else:
                    body, content_type = b"", "text/plain"
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Content-Type", content_type)
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_):
                pass

        address = private_address()
        with http.server.ThreadingHTTPServer((address, 0), Page) as service:
            thread = threading.Thread(target=service.serve_forever)
            thread.start()
            try:
                self.exercise(address, service.server_port, events, cookie_events)
            finally:
                service.shutdown()
                thread.join(10)

    @unittest.skipUnless(os.environ.get("TORRPLAY_SMOKE_SERVICE_PLAYER") == "1", "service-player build")
    def test_remote_launch_waits_for_the_last_local_players_final_save(self):
        local = LocalDrain(ENTRY_POINT)
        remote = Fixture(ENTRY_POINT)

        environment = smoke.Environment()
        self.addCleanup(shutil.rmtree, environment.root)
        environment.arguments = []
        root = Path(environment.root)
        player = root / "local-player"
        player.write_text("""#!/bin/sh
read -r url
printf '%s\n' '{"event":"position","position":17,"duration":100}'
cat >/dev/null
printf '%s\n' '{"event":"closed","position":42,"duration":100}'
""")
        player.chmod(0o700)
        environment.variables["TORRPLAY_GPUI_PLAYER"] = str(player)
        (root / "client.env").write_text("")
        environment.variables["TORRPLAY_SETTINGS_FILE"] = str(root / "client.env")
        windows = smoke.Windows()
        self.addCleanup(windows.close_display)
        address = private_address()
        with (http.server.ThreadingHTTPServer(("127.0.0.1", 0), local.handle()) as local_service,
              http.server.ThreadingHTTPServer((address, 0), remote.handle()) as remote_service):
            services = [local_service, remote_service]
            threads = [threading.Thread(target=service.serve_forever) for service in services]
            for thread in threads:
                thread.start()
            environment.variables["TORRPLAY_LISTEN"] = f"127.0.0.1:{local_service.server_port}"
            origin = f"http://{address}:{remote_service.server_port}"
            app = environment.start()
            try:
                smoke.wait_until(lambda: local.ready.is_set() or local.launch_error, smoke.READY_SECONDS,
                                 "the local page with TorrPlayer available")
                self.assertFalse(local.launch_error)
                local_window = find_window(windows, environment, "TorrPlay Client")
                self.assertIsNotNone(local_window)
                self.assertEqual(environment.start().wait(timeout=10), 0)
                smoke.wait_until(lambda: windows.has_focus(local_window), smoke.READY_SECONDS,
                                 "the local window focus")
                windows.press_key("Return")
                smoke.wait_until(lambda: local.started.is_set() or local.launch_error,
                                 smoke.READY_SECONDS, "the local TorrPlayer start")
                self.assertFalse(local.launch_error)
                windows.close(local_window)
                self.assertTrue(local.saving.wait(8), local.errors)
                self.assertEqual(environment.start(("--server", origin, "--allow-lan-http")).wait(timeout=10), 0)
                self.assertFalse(remote.probed.wait(1), "the remote request should wait for local progress")
                local.release.set()
                smoke.wait_until(lambda: remote.browser, smoke.READY_SECONDS,
                                 "the remote page opening after the local save")
                self.assertEqual(local.changes, [42])
                self.assertEqual(remote.requests.count("GET /api/v1"), 1)
                remote_window = find_window(windows, environment, origin)
                self.assertIsNotNone(remote_window)
                windows.close(remote_window)
                self.assertEqual(app.wait(timeout=15), 0)
            finally:
                local.release.set()
                if app.poll() is None:
                    app.terminate()
                    app.wait(timeout=10)
                for service, thread in zip(services, threads):
                    service.shutdown()
                    thread.join(10)

    @unittest.skipUnless(os.environ.get("TORRPLAY_SMOKE_SERVICE_PLAYER") == "1", "service-player build")
    def test_local_native_player_rebinds_after_service_port_changes(self):
        observed = {}

        class Page(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                path = urlsplit(self.path).path
                if path == "/api/v1":
                    body, content_type = ENTRY_POINT, "application/json"
                elif path == "/":
                    body = b"""<!doctype html><title>Local player fixture</title>
                    <script>
                    const player = window.__TORRPLAY_PLAYER_CHOICE__;
                    const report = (result) => fetch("/native-player/" + result);
                    if (player) {
                        player({action: "options"}).then(
                            () => report("available"), () => report("rejected"));
                    } else {
                        report("absent");
                    }
                    </script>"""
                    content_type = "text/html"
                else:
                    body, content_type = b"", "text/plain"
                    if path.startswith("/native-player/"):
                        observed[self.server.server_port] = path.removeprefix("/native-player/")
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Content-Type", content_type)
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_):
                pass

        environment = smoke.Environment()
        self.addCleanup(shutil.rmtree, environment.root)
        environment.arguments = []
        settings = Path(environment.root) / "service.env"
        environment.variables["TORRPLAY_SETTINGS_FILE"] = str(settings)
        windows = smoke.Windows()
        self.addCleanup(windows.close_display)
        address = private_address()
        with (
            http.server.ThreadingHTTPServer((address, 0), Page) as remote,
            http.server.ThreadingHTTPServer(("127.0.0.1", 0), Page) as first,
            http.server.ThreadingHTTPServer(("127.0.0.1", 0), Page) as second,
        ):
            services = [remote, first, second]
            threads = [threading.Thread(target=service.serve_forever) for service in services]
            for thread in threads:
                thread.start()
            origin = f"http://{address}:{remote.server_port}"
            process = environment.start(("--server", origin, "--allow-lan-http"))
            try:
                smoke.wait_until(lambda: remote.server_port in observed, smoke.READY_SECONDS,
                                 "the remote page")
                self.assertEqual(observed[remote.server_port], "absent")
                for opening, service in (("initial", first), ("reopened", second)):
                    settings.write_text(f"TORRPLAY_LISTEN=127.0.0.1:{service.server_port}\n")
                    self.assertEqual(environment.start().wait(timeout=10), 0)
                    smoke.wait_until(lambda: service.server_port in observed, smoke.READY_SECONDS,
                                     "the local page at the selected port")
                    self.assertEqual(observed[service.server_port], "available",
                                     f"the {opening} local page has native player controls")
                    local = smoke.wait_until(
                        lambda: find_window(windows, environment, "TorrPlay Client"),
                        smoke.READY_SECONDS, "the local window",
                    )
                    windows.close(local)
                    smoke.wait_until(lambda: not find_window(windows, environment, "TorrPlay Client"),
                                     smoke.READY_SECONDS, "the local window to close")
                remote_window = find_window(windows, environment, origin)
                self.assertIsNotNone(remote_window, "switching the local port keeps the remote window open")
                windows.close(remote_window)
                self.assertEqual(process.wait(timeout=15), 0)
            finally:
                if process.poll() is None:
                    process.terminate()
                    process.wait(timeout=10)
                for service, thread in zip(services, threads):
                    service.shutdown()
                    thread.join(10)

    def exercise(self, address, port, events, cookie_events):
        origin = f"http://{address}:{port}"
        environment = smoke.Environment()
        self.addCleanup(shutil.rmtree, environment.root)
        environment.arguments = []
        environment.variables["TORRPLAY_LISTEN"] = f"{address}:{port}"
        environment.variables["TORRPLAY_SETTINGS_FILE"] = f"{environment.root}/absent.env"
        windows = smoke.Windows()
        self.addCleanup(windows.close_display)

        def seen(path, count=1):
            return events.count((path, None)) >= count

        def launch(*arguments):
            process = environment.start(arguments)

            def reap():
                if process.poll() is None:
                    process.terminate()
                process.wait(timeout=10)

            self.addCleanup(reap)
            return process

        def lookup_window(title):
            return find_window(windows, environment, title)

        def click(window, *labels):
            subprocess.run(
                [sys.executable, "-c", smoke.NATIVE_BUTTON_ACTION, window, *labels],
                env=environment.variables, check=True, timeout=20,
            )

        process = launch("--server", origin, "--allow-lan-http")
        smoke.wait_until(lambda: seen("/observed/remote/empty"), smoke.READY_SECONDS, "isolated remote page")
        self.assertEqual(events[0], ("/api/v1", None))
        self.assertEqual(launch().wait(timeout=10), 0)
        smoke.wait_until(lambda: seen("/observed/local/empty"), smoke.READY_SECONDS, "independent local page")
        local = smoke.wait_until(lambda: lookup_window("TorrPlay Client"), smoke.READY_SECONDS, "local window")
        self.assertEqual(launch().wait(timeout=10), 0)
        smoke.wait_until(lambda: windows.has_focus(local), 10, "local window focus before reconnect")
        names = ("Connect to Server…", "Подключиться к серверу…")
        click("TorrPlay Client", "Menu", "Меню")
        click("TorrPlay Client", *names)
        local_dialog = smoke.wait_until(
            lambda: next((name for name in names if lookup_window(name)), None),
            10, "native server dialog from the local window",
        )
        properties = subprocess.check_output(
            ["xprop", "-id", str(lookup_window(local_dialog)), "WM_TRANSIENT_FOR"],
            text=True, env=environment.variables, timeout=5,
        )
        self.assertIn(f"window id # {local:#x}", properties)
        click(local_dialog, "Cancel", "Отмена")
        smoke.wait_until(lambda: not lookup_window(local_dialog), 10, "local server dialog to close")
        smoke.wait_until(lambda: windows.has_focus(local), 10, "local window focus after Cancel")
        self.assertEqual(launch("--server", f"{origin}/").wait(timeout=10), 0)
        remote = smoke.wait_until(lambda: lookup_window(origin), smoke.READY_SECONDS, "remote window")
        smoke.wait_until(lambda: windows.has_focus(remote), 10, "existing remote window focus after reconnect")
        self.assertEqual(events.count(("/api/v1", None)), 1, "same origin reuses the existing window")

        click(origin, "Menu", "Меню")
        subprocess.run(
            [sys.executable, "-c", NATIVE_PAGE_STATE, origin, "remote-menu"],
            env=environment.variables, check=True, timeout=15,
        )
        click(origin, "Menu", "Меню")
        self.assertEqual(events.count(("/api/v1", None)), 1, "opening the menu makes no request")

        windows.close(remote)
        smoke.wait_until(lambda: not lookup_window(origin), smoke.READY_SECONDS, "remote window to close")
        self.assertIsNone(process.poll(), "closing remote keeps the local window running")
        self.assertEqual(launch("--server", origin).wait(timeout=10), 0)
        smoke.wait_until(lambda: seen("/observed/remote/remote"), smoke.READY_SECONDS, "reopened remote sign-in")
        self.assertEqual(events.count(("/api/v1", None)), 2)

        local = smoke.wait_until(lambda: lookup_window("TorrPlay Client"), smoke.READY_SECONDS, "local window")
        windows.close(local)
        smoke.wait_until(lambda: not lookup_window("TorrPlay Client"), smoke.READY_SECONDS, "local window to close")
        self.assertIsNone(process.poll(), "closing local keeps the remote window running")
        magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"
        self.assertEqual(launch(magnet).wait(timeout=10), 0)
        suffix = "/magnet/" + quote(magnet, safe="")
        smoke.wait_until(lambda: seen("/observed/local" + suffix), smoke.READY_SECONDS,
                         "magnet delivery after reopening the local window")
        self.assertFalse(seen("/observed/remote" + suffix))
        for view in ("local", "remote"):
            for previous in ("empty", view):
                observation = (f"/observed-cookie/{view}/{previous}", f"fixture-view={view}")
                smoke.wait_until(lambda: observation in cookie_events, smoke.READY_SECONDS,
                                 f"{view} cookie observation after {previous}")
        local = smoke.wait_until(lambda: lookup_window("TorrPlay Client"), smoke.READY_SECONDS, "reopened local window")
        windows.close(local)
        smoke.wait_until(lambda: not lookup_window("TorrPlay Client"), smoke.READY_SECONDS, "reopened local window to close")
        windows.close(smoke.wait_until(lambda: lookup_window(origin), smoke.READY_SECONDS, "reopened remote window"))
        self.assertEqual(process.wait(timeout=15), 0)


    def test_forgetting_approval_replaces_the_live_remote_page_without_contacting_server(self):
        environment = smoke.Environment()
        self.addCleanup(shutil.rmtree, environment.root)
        environment.arguments = []
        environment.variables["TORRPLAY_SETTINGS_FILE"] = f"{environment.root}/absent.env"
        windows = smoke.Windows()
        self.addCleanup(windows.close_display)
        address = private_address()
        condition = threading.Condition()
        remote_requests = []

        class Page(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                remote = self.headers.get("Host", "").startswith(address + ":")
                if remote:
                    with condition:
                        remote_requests.append(self.path)
                        condition.notify_all()
                if self.path == "/api/v1":
                    body, media = ENTRY_POINT, "application/json"
                elif remote and self.path == "/":
                    body = b"""<!doctype html><p>Live remote page</p><script>
                    setInterval(() => fetch('/heartbeat', {cache: 'no-store'}).catch(() => {}), 90);
                    </script>"""
                    media = "text/html"
                else:
                    body, media = b"<!doctype html><p>Fixture</p>", "text/html"
                self.send_response(200)
                self.send_header("Content-Type", media)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                try:
                    self.wfile.write(body)
                except (BrokenPipeError, ConnectionResetError):
                    pass  # Revocation may drop an in-flight browser request.

            def log_message(self, *_):
                pass

        def native(script, *arguments):
            subprocess.run(
                [sys.executable, "-c", script, *arguments],
                env=environment.variables, check=True, timeout=18,
            )

        with (http.server.ThreadingHTTPServer(("127.0.0.1", 0), Page) as local,
              http.server.ThreadingHTTPServer((address, 0), Page) as remote):
            services = (local, remote)
            threads = [threading.Thread(target=service.serve_forever) for service in services]
            for thread in threads:
                thread.start()
            environment.variables["TORRPLAY_LISTEN"] = f"127.0.0.1:{local.server_port}"
            origin = f"http://{address}:{remote.server_port}"
            app = environment.start(("--server", origin, "--allow-lan-http"))
            try:
                with condition:
                    self.assertTrue(condition.wait_for(
                        lambda: remote_requests.count("/heartbeat") >= 2, smoke.READY_SECONDS,
                    ), "the active remote page was not making requests")
                self.assertEqual(environment.start().wait(timeout=10), 0)
                native(smoke.NATIVE_BUTTON_ACTION, "TorrPlay Client", "Menu", "Меню")
                native(smoke.NATIVE_BUTTON_ACTION, "TorrPlay Client",
                       "Connect to Server…", "Подключиться к серверу…")
                native(smoke.NATIVE_BUTTON_ACTION, "", "Forget HTTP approval", "Отозвать разрешение на HTTP")
                native(NATIVE_PAGE_STATE, origin, "approval")
                preferences = (Path(environment.variables["XDG_CONFIG_HOME"])
                               / "org.torrplay.client" / "remote-servers.json")
                self.assertNotIn(origin, json.loads(preferences.read_text())["lan_http_approvals"])
                with condition:
                    requests_at_error = len(remote_requests)
                    self.assertFalse(condition.wait_for(
                        lambda: len(remote_requests) > requests_at_error, 1.25,
                    ), f"the revoked origin received new requests: {remote_requests[requests_at_error:]}")
                native(smoke.NATIVE_BUTTON_ACTION, "", "Cancel", "Отмена")
                self.assertEqual(windows.close_all(), 2)
                self.assertEqual(app.wait(timeout=15), 0)
            finally:
                if app.poll() is None:
                    app.terminate()
                    app.wait(timeout=10)
                for service, thread in zip(services, threads):
                    service.shutdown()
                    thread.join(10)
                    self.assertFalse(thread.is_alive())


if __name__ == "__main__":
    smoke.main()
