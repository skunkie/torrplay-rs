# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Check recording and capture independently across matched playback runs."""

import json
from pathlib import Path
import tempfile
import unittest
import zipfile
from unittest.mock import patch

import churn
import playback


class PlaybackTest(unittest.TestCase):
    def test_consistent_bundles_from_another_process_are_rejected(self):
        with tempfile.TemporaryDirectory() as directory, patch.dict("os.environ", PPROF_BINARY="pprof"):
            root = Path(directory)
            for phase in ("startup", "full-cache", "post-playback"):
                with zipfile.ZipFile(root / f"{phase}.zip", "w") as bundle:
                    bundle.writestr("metadata.json", json.dumps(dict(
                        build_id="test", process_id=123, run_id="same")))
                    bundle.writestr("heap.pb.gz", b"")
            with self.assertRaisesRegex(AssertionError, "another process"):
                playback.verify_bundles(root, Path("server"), 456)

    def test_churn_repeats_the_lifecycle_and_rejects_a_server_restart(self):
        operations = []

        def request(api, method, path, expected, *args):
            operations.append((method, path, expected))
            if method == "POST":
                return {"links": {"self": "/torrent"}}
            if path.endswith("/files"):
                return {"items": [{"links": {"content": "/stream"}}]}

        with tempfile.TemporaryDirectory() as directory, patch("churn.request", request), \
                patch("churn.stream") as stream, patch("churn.wait_for", return_value=(200, b"")), \
                patch("churn.verify_bundle") as verify:
            fixtures = Path(directory)
            (fixtures / "bench-video.torrent").write_bytes(b"fixture")
            sample = (dict(process_id=123, run_id="first"), b"")
            verify.return_value = sample
            args = (1234, 2345, "token", 123, fixtures, 2)
            self.assertEqual(len(churn.cycles(*args)), 2)
            self.assertEqual(operations, [("POST", "/api/v1/torrents", 201),
                                          ("GET", "/torrent/files", 200),
                                          ("DELETE", "/torrent", 204), ("GET", "/torrent", 404)] * 2)
            self.assertEqual(stream.call_count, 2)
            verify.side_effect = [sample, (dict(process_id=123, run_id="second"), b"")]
            with self.assertRaises(AssertionError):
                churn.cycles(*args)

    def test_each_trial_pairs_three_controls_with_its_own_capture(self):
        observed = {}

        def replay(*args, env, timeout):
            def option(key):
                return args[args.index(key) + 1]

            mode = option("--label").split("=")[1]
            trial = int(option("--out").stem.split("-")[-1])
            self.assertNotIn((mode, trial), observed)
            observed[mode, trial] = True
            enabled = mode in ("active", "sampling")
            self.assertEqual("TORRPLAY_PROFILER_TOKEN_FILE" in env, enabled)
            self.assertEqual("TORRPLAY_PROFILER_PORT" in env, enabled)
            self.assertEqual(option("--torrplay").name,
                             "torrplay-stock" if mode == "stock" else "torrplay-profiler")
            if mode == "active":
                self.assertNotIn("--control-window-ns", args)
                option("--profiler-bundles").mkdir()
                key = "full_cache_capture"
            else:
                self.assertNotIn("--profiler-bundles", args)
                self.assertEqual(option("--control-window-ns"), str(100 * trial))
                key = "full_cache_control"
            request = dict(body_bytes=8 * 1024**2, error=None, stalls=[], time_to_first_byte_ms=1)
            seek = request.copy()
            if mode == "sampling" and trial == 3:
                seek["stalls"] = [dict(duration_ms=20)]
            summary = dict(peak_rss_bytes=1, user_seconds=1, system_seconds=1)
            option("--out").write_text(json.dumps(dict(
                server=dict(exit_success=True, process_id=trial), run=dict(requests=[request, seek], summary=summary)
            )))
            waits = {outcome: dict(count=0, sum_seconds=0)
                     for outcome in ("ready", "timed_out", "canceled")}
            window = dict(elapsed_ns=100 * trial, waits=waits, scrape_interval_estimate_ns=1000)
            option("--piece-waits").write_text(json.dumps({"playback": waits, key: window}))

        with tempfile.TemporaryDirectory() as directory, patch("playback.run", replay), \
                patch("playback.verify_bundles") as verify, patch("playback.free_port", return_value=8643), patch("builtins.print") as printed:
            root = Path(directory)
            playback.compare("bench", root, root, root, root)
            self.assertEqual([call.args[2] for call in verify.call_args_list], [1, 2, 3, 4])
            printed.assert_any_call("sampling: playback stall counts by trial [0, 0, 1, 0]")
        self.assertEqual(set(observed), {(mode, trial) for trial in range(1, 5)
                                         for mode in ("stock", "disabled", "sampling", "active")})


if __name__ == "__main__":
    unittest.main()
