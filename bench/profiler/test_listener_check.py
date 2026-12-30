# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Regressions for the integrated profiler validation."""

import gzip
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import call, patch

import check_listener
import zipfile

from check_listener import app_frames, symbolize, verify_bundle


class ListenerCheckTest(unittest.TestCase):
    def test_windows_closed_port_waits_for_explicit_refusal(self):
        def delayed_refusal(address, timeout):
            self.assertEqual(address, ("127.0.0.1", 8643))
            if timeout < 3:
                raise TimeoutError
            raise ConnectionRefusedError

        with patch("check_listener.os.name", "nt"), patch("check_listener.socket.create_connection") as connect:
            connect.side_effect = delayed_refusal
            check_listener.assert_closed(8643)
            connect.side_effect = TimeoutError
            with self.assertRaises(TimeoutError):
                check_listener.assert_closed(8643)
            connect.side_effect = None
            with self.assertRaisesRegex(AssertionError, "still listening"):
                check_listener.assert_closed(8643)

    def test_launch_checks_default_port_with_both_inherited_settings_removed(self):
        env = {"TORRPLAY_PROFILER_TOKEN_FILE": "inherited", "TORRPLAY_PROFILER_PORT": "1111"}
        with patch.dict("os.environ", env), patch("check_listener.free_ports", return_value=(1234, 2345)), \
                patch("check_listener.subprocess.Popen") as start, patch("check_listener.subprocess.run"), \
                patch("check_listener.wait_for", return_value=(200, b"")), \
                patch("check_listener.assert_closed") as closed, patch("check_listener.verify", return_value=99):
            process = start.return_value.__enter__.return_value
            process.pid = 99
            process.poll.return_value = None
            process.wait.return_value = 0
            check_listener.launch(Path("desktop"), "target", "memory", "pprof", None)
            disabled, enabled = [invocation.kwargs["env"] for invocation in start.call_args_list]
            self.assertTrue(env.keys().isdisjoint(disabled))
            self.assertEqual(enabled["TORRPLAY_PROFILER_PORT"], "2345")
            self.assertNotEqual(enabled["TORRPLAY_PROFILER_TOKEN_FILE"], "inherited")
            self.assertEqual(closed.call_args_list, [call(8643), call(8643), call(8643), call(2345)])
            closed.side_effect = [None, AssertionError("unexpected listener after readiness")]
            with self.assertRaisesRegex(AssertionError, "unexpected listener"):
                check_listener.launch(Path("desktop"), "target", "memory", "pprof", None)

    def test_windows_archive_uses_launcher_token_and_checks_cleanup(self):
        archive = Path("extracted")
        with patch.dict("os.environ", {"TORRPLAY_PROFILER_TOKEN_FILE": "inherited"}), \
                patch("check_listener.free_ports", return_value=(1234, 2345)), \
                patch("check_listener.subprocess.Popen") as start, patch("check_listener.subprocess.run") as stop, \
                patch("check_listener.wait_for") as ready, patch("check_listener.verify", return_value=99) as verify, \
                patch("check_listener.assert_closed") as closed:
            launcher = start.return_value.__enter__.return_value
            launcher.pid = 88

            def simulate_start(api, route):
                self.assertEqual((api, route), (1234, "/readyz"))
                env = start.call_args.kwargs["env"]
                self.assertNotIn("TORRPLAY_PROFILER_TOKEN_FILE", env)
                self.assertEqual(env["TORRPLAY_PROFILER_PORT"], "2345")
                self.assertIn(str(archive / "start.ps1"), start.call_args.args[0])
                self.token = Path(env["TMP"]) / "torrplay-profiler-fixture"
                self.token.touch()
                return 200, b""

            def simulate_exit(timeout):
                launcher.poll.return_value = 1
                if cleanup:
                    self.token.unlink()
                return 1

            ready.side_effect = simulate_start
            launcher.wait.side_effect = simulate_exit
            args = (archive, "target", "memory", "pprof", "llvm")
            cleanup = True
            launcher.poll.return_value = None
            check_listener.windows_archive(*args)
            verify.assert_called_once_with(1234, 2345, self.token, *args[1:3],
                                           archive.resolve() / "torrplay.exe", *args[3:])
            self.assertEqual(stop.call_args.kwargs["env"]["CAPTURE_PID"], "99")
            self.assertEqual(stop.call_args.kwargs["env"]["LAUNCHER_PID"], "88")
            self.assertEqual(closed.call_args_list, [call(2345), call(1234)])
            cleanup = False
            launcher.poll.return_value = None
            with self.assertRaisesRegex(AssertionError, "left the token"):
                check_listener.windows_archive(*args)

    def test_application_mapping_must_appear_in_a_live_stack(self):
        raw = """Samples:
          1    65536: 4
Locations
     4: 0x1234 M=1
Mappings
1: 0x1200/0x1300/0x0 C:\\Program Files\\TorrPlay\\torrplay.exe 1234abcd
"""
        self.assertEqual(app_frames(raw, "torrplay.exe", "1234abcd"), (0x1200, 0, [0x1234]))
        with self.assertRaisesRegex(AssertionError, "no sampled stack"):
            app_frames(raw.replace("65536: 4", "65536: 5"), "torrplay.exe", "1234abcd")
        with self.assertRaisesRegex(AssertionError, "build ID"):
            app_frames(raw, "torrplay.exe", "4321abcd")

    def test_macos_symbolization_requires_a_torrplay_function(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        binary = Path(directory.name) / "torrplay-desktop"
        binary.touch()
        bundle = binary.with_suffix(".dSYM") / "Contents"
        dwarf = bundle / "Resources/DWARF/torrplay_desktop-abc123"
        dwarf.parent.mkdir(parents=True)
        dwarf.touch()
        (bundle / "Info.plist").touch()
        raw = f"""Samples:
          1    65536: 4
Locations
     4: 0x1234 M=1
Mappings
1: 0x1200/0x1300/0x0 {binary.name} 1234abcd
"""
        uuids = "UUID: 1234-ABCD (arm64) torrplay-desktop\n"
        args = (b"profile", "1234abcd", binary, "aarch64-apple-darwin", "pprof", "atos")
        for symbol, accepted in (
            ("_RNvNtCsbEDFCn7rZ9b_16torrplay_desktop11application4main", True),
            ("_RINvC8torrplay3runmE", True),
            ("torrplay_desktop::application::main", True),
            ("_RNvMs2_NtNtCsdwDBxFs16Q6_7reqwest10async_impl6clientNtB5_13ClientBuilder5build", False),
            ("_RNvNtCsbEDFCn7rZ9b_21torrplay_desktop_mock11application4main", False),
            ("_RNvC5tauri3runCsbEDFCn7rZ9b_16torrplay_desktop", False),
            (
                "_RINvCs949A26H65vy_10dependency8externalNtCs7vt4SNY6GvU_16torrplay_desktop7AppTypeEBD_",
                False,
            ),
            ("dependency::external::<torrplay_desktop::AppType>", False),
            ("0x1234", False),
        ):
            with self.subTest(symbol=symbol):
                atos = f"{symbol} (in {binary.name}) (application.rs:474)\n"
                with patch("check_listener.subprocess.check_output",
                           side_effect=[raw, uuids, uuids, atos]) as run:
                    if accepted:
                        symbolize(*args)
                        command = run.call_args.args[0]
                        self.assertEqual(command[command.index("-o") + 1], dwarf)
                    else:
                        with self.assertRaises(AssertionError):
                            symbolize(*args)
        other = uuids.replace("1234", "9876")
        with patch("check_listener.subprocess.check_output", side_effect=[raw, uuids, other]):
            with self.assertRaisesRegex(ValueError, "do not match"):
                symbolize(*args)
        with patch("check_listener.subprocess.check_output", side_effect=[raw, other, other]):
            with self.assertRaisesRegex(ValueError, "captured build ID"):
                symbolize(*args)

    def test_symbolization_rejects_a_torrplay_type_inside_a_dependency(self):
        raw = """Samples:
          1    65536: 4
Locations
     4: 0x1234 M=1
Mappings
1: 0x1200/0x1300/0x0 torrplay 1234abcd
"""
        for target in ("aarch64-pc-windows-msvc", "x86_64-unknown-linux-gnu", "x86_64-linux-android"):
            windows = target.endswith("-msvc")
            prefix = "" if windows else "   64kB 100% 100% 64kB 100%  "
            for symbol, accepted in (("torrplay_engine::cache::write", True),
                                     ("dependency::call::<torrplay_engine::Cache>", False)):
                outputs = [raw] if windows else [raw, "Build ID: 1234abcd"]
                outputs.append(prefix + symbol)
                with self.subTest(target=target, symbol=symbol), patch(
                        "check_listener.subprocess.check_output", side_effect=outputs):
                    args = (b"profile", "1234abcd", Path("torrplay"), target, "pprof", "llvm")
                    if accepted:
                        symbolize(*args)
                    else:
                        with self.assertRaises(AssertionError):
                            symbolize(*args)

    def test_diagnostics_match_raw_samples_and_arena_totals(self):
        heap = gzip.compress(bytes.fromhex("12 00 48 c0 84 3d"))
        sampling = dict(capacity=4096, live_samples=1, dropped_since_startup=23,
                        possibly_truncated_live_stacks=1)
        allocator = dict(source="glibc_mallinfo2", arena_bytes=100, arena_in_use_bytes=80,
                         arena_free_bytes=20, mmap_bytes=200, mmap_count=1, main_arena_top_bytes=10)
        metadata = dict(target="aarch64-unknown-linux-gnu", captured_unix_ms=1,
                        allocator=allocator, sampling=sampling)
        check_listener.verify_diagnostics(metadata, heap)
        for field, value in (("arena_bytes", 300), ("main_arena_top_bytes", 21)):
            with patch.dict(allocator, {field: value}), self.assertRaises(AssertionError):
                check_listener.verify_diagnostics(metadata, heap)
        with patch.dict(sampling, live_samples=2), self.assertRaisesRegex(AssertionError, "occupancy"):
            check_listener.verify_diagnostics(metadata, heap)
        with patch.dict(metadata, allocator=None):
            with patch("ctypes.CDLL", return_value=object()):
                check_listener.verify_diagnostics(metadata, heap)
            with patch("ctypes.CDLL"), self.assertRaisesRegex(AssertionError, "missing glibc"):
                check_listener.verify_diagnostics(metadata, heap)
        with patch.dict(metadata, target="aarch64-linux-android"), self.assertRaises(AssertionError):
            check_listener.verify_diagnostics(metadata, heap)

    def test_bundle_rejects_a_different_heap_timestamp(self):
        # Field 9 (time_nanos), value 1,000,000.
        heap = gzip.compress(bytes.fromhex("48 c0 84 3d"))
        metadata = {
            "target": "test-target",
            "sampling": dict(capacity=4096, live_samples=0, dropped_since_startup=0,
                             possibly_truncated_live_stacks=0),
            "allocator": None,
            "os_memory": {"rss_bytes": 1},
            "cache": {"capacity_bytes": 1},
            "process_id": 1,
            "build_id": "1234abcd",
        }
        for captured, accepted in [(1, True), (2, False)]:
            with self.subTest(captured=captured):
                metadata["captured_unix_ms"] = captured
                body = io.BytesIO()
                with zipfile.ZipFile(body, "w") as bundle:
                    bundle.writestr("heap.pb.gz", heap)
                    bundle.writestr("metadata.json", json.dumps(metadata))
                if accepted:
                    self.assertEqual(verify_bundle(body.getvalue(), "test-target", "rss_bytes"),
                                     (metadata, heap))
                else:
                    with self.assertRaises(AssertionError):
                        verify_bundle(body.getvalue(), "test-target", "rss_bytes")


if __name__ == "__main__":
    unittest.main()
