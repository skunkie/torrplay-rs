# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import unittest


class SdkTest(unittest.TestCase):
    def test_installs_only_missing_components_and_checks_the_result(self):
        with TemporaryDirectory() as directory:
            sdk = Path(directory)
            script = Path(__file__).with_name("check-sdk.sh")
            log = sdk / "requests"

            def run(*args):
                return subprocess.run(
                    ["bash", script, *args], env=dict(os.environ, ANDROID_HOME=directory),
                    text=True, capture_output=True,
                )

            def install(path, content=""):
                item = sdk / path
                item.parent.mkdir(exist_ok=True, parents=True)
                item.write_text(content)
                item.chmod(0o755)

            install("cmdline-tools/latest/bin/sdkmanager",
                    '#!/bin/bash\nprintf "%s\\n" "$@" > "$ANDROID_HOME/requests"\n')
            install("platforms/android-37.0/android.jar")
            install("build-tools/36.0.0/zipalign")
            install("build-tools/36.0.0/aapt2")
            install("build-tools/36.0.0/lib/apksigner.jar")
            self.assertIn("ndk;27.3.13750724", run().stderr)
            self.assertFalse(log.exists())
            self.assertNotEqual(run("--install").returncode, 0)
            self.assertEqual(log.read_text().splitlines(), [f"--sdk_root={sdk}", "ndk;27.3.13750724"])
            log.unlink()
            install("ndk/27.3.13750724/toolchains/llvm/prebuilt/linux-x86_64/bin/clang")
            self.assertEqual(run("--install").returncode, 0)
            self.assertFalse(log.exists())
