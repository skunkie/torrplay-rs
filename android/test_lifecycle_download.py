# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

import os
from pathlib import Path
import shutil
import subprocess
from tempfile import TemporaryDirectory
import unittest


class LifecycleDownloadTest(unittest.TestCase):
    def test_partial_or_invalid_download_never_poisons_cache(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "android").mkdir()
            script = root / "android/test-lifecycle.sh"
            shutil.copyfile(Path(__file__).with_name(script.name), script)
            curl = root / "curl"
            curl.write_text('#!/bin/bash\nprintf partial > "${!#}"\nexit "$RESULT"\n')
            curl.chmod(0o755)
            env = dict(os.environ, PATH=f"{root}:{os.environ['PATH']}")
            cache = root / "target"
            jar = cache / "json-20250517.jar"

            def run(code):
                return subprocess.run(["bash", script], env=dict(env, RESULT=str(code))).returncode

            self.assertEqual(run(18), 18)
            self.assertEqual(list(cache.iterdir()), [])
            self.assertNotEqual(run(0), 0)
            self.assertEqual(list(cache.iterdir()), [])
            jar.write_bytes(b"corrupt")
            self.assertEqual(run(18), 18)
            self.assertEqual(list(cache.iterdir()), [jar])
            self.assertEqual(jar.read_bytes(), b"corrupt")
