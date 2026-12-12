# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Regressions for the integrated profiler validation."""

import gzip
import io
import json
from pathlib import Path
import unittest
from unittest.mock import patch
import zipfile

from check_listener import app_frames, symbolize, verify_bundle


class ListenerCheckTest(unittest.TestCase):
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
        binary = Path("torrplay-desktop-universal")
        raw = f"""Samples:
          1    65536: 4
Locations
     4: 0x1234 M=1
Mappings
1: 0x1200/0x1300/0x0 {binary.name} 1234abcd
"""
        uuids = "UUID: 1234-ABCD (arm64) torrplay-desktop-universal\n"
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
                args = (b"profile", "1234abcd", binary, "aarch64-apple-darwin", "pprof", "atos")
                with patch("check_listener.subprocess.check_output", side_effect=[raw, uuids, atos]):
                    if accepted:
                        symbolize(*args)
                    else:
                        with self.assertRaises(AssertionError):
                            symbolize(*args)

    def test_bundle_rejects_a_different_heap_timestamp(self):
        # Field 9 (time_nanos), value 1,000,000.
        heap = gzip.compress(bytes.fromhex("48 c0 84 3d"))
        metadata = {
            "target": "test-target",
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
