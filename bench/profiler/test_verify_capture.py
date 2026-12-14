# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Regressions for the standalone probe verifier."""

from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import verify_capture
import verify_pprof


class VerifyCaptureTest(unittest.TestCase):
    def test_diversity_uses_exported_addresses_and_rejects_aliases(self):
        samples = "".join(f" 1 65536: 1 {i}\n" for i in range(1, 33)) * 128
        locations = "".join(f"{i}: {hex(i)} M=1\n" for i in range(1, 33))
        profile = Path("over-limit.pb.gz")
        with patch("verify_pprof.subprocess.check_output", return_value=samples + locations) as raw:
            self.assertEqual(verify_pprof.verify_diversity("pprof", profile), 32)
            self.assertEqual(raw.call_args.args[0], ["pprof", "-raw", "-symbolize=none", profile])
            raw.return_value = samples[:len(samples) // 4] + locations
            with self.assertRaisesRegex(AssertionError, "stress occupancy"):
                verify_pprof.verify_diversity("pprof", profile)
            raw.return_value = samples + locations.replace("0x20 ", "0x1 ")
            with self.assertRaisesRegex(AssertionError, "found 31"):
                verify_pprof.verify_diversity("pprof", profile)

    def test_android_uses_pprof_without_a_separate_symbolizer(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "live.heap.txt").write_text("dropped_samples=0\n67108864 1234\n")
            (root / "freed.heap.txt").write_text("dropped_samples=0\n")
            raw = (
                "Samples:\n  1 67108864: 1\nLocations\n1: 0x1234 M=1\n"
                "Mappings\n1: 0x1200/0x1300/0x0 /data/local/tmp/profiler 1234abcd\n"
            )
            output = StringIO()
            with patch.object(verify_capture.subprocess, "check_output",
                              side_effect=(raw, "", "known_allocation")) as check:
                with redirect_stdout(output):
                    verify_capture.main([
                        directory, "--platform", "android", "--binary", "spike",
                        "--pprof", "test-pprof", "--mapped-name", "profiler",
                    ])
            self.assertEqual(check.call_count, 3)
            self.assertEqual(check.call_args.args[0], [
                "test-pprof", "-top", "-symbolize=local", "-focus=known_allocation",
                Path("spike"), root / "live.pb.gz",
            ])
            self.assertIn("Profile recorded build ID 1234abcd.", output.getvalue())
            with redirect_stdout(StringIO()):
                verify_capture.main([directory])

    def test_native_platforms_require_their_symbolizer(self):
        for platform in ("macos", "windows"):
            with self.subTest(platform=platform):
                command = ["capture", "--platform", platform, "--binary", "spike", "--pprof", "pprof"]
                stderr = StringIO()
                with redirect_stderr(stderr), self.assertRaises(SystemExit) as failure:
                    verify_capture.parse_args(command)
                self.assertEqual(failure.exception.code, 2)
                self.assertIn(f"{platform} requires --symbolizer", stderr.getvalue())
                args = verify_capture.parse_args([*command, "--symbolizer", "test-symbolizer"])
                self.assertEqual(args.symbolizer, "test-symbolizer")


if __name__ == "__main__":
    unittest.main()
