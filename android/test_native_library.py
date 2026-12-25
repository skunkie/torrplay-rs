# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from zipfile import ZipFile

from native_library import LIBRARY, verify_library


class NativeLibraryTest(unittest.TestCase):
    def test_relative_cargo_target_is_resolved_before_linking(self):
        script = Path(__file__).resolve().with_name("native_library.py")
        with TemporaryDirectory() as directory:
            root = Path(directory)
            project = root / "android"
            (project / "src").mkdir(parents=True)
            (project / "src/lib.rs").touch()
            (project / "Cargo.toml").write_text('[package]\nname = "fixture"\nversion = "0.1.0"\n')
            triple = "aarch64-linux-android"
            abi = "arm64-v8a"
            link = project / "gen/android/app/src/main/jniLibs" / abi / LIBRARY
            for target in ("shared", "replacement"):
                library = root / target / triple / "debug" / LIBRARY
                library.parent.mkdir(parents=True)
                library.write_bytes(b"library")
                subprocess.run(
                    [sys.executable, script, "link", abi, triple],
                    cwd=project, check=True,
                    env={**os.environ, "CARGO_TARGET_DIR": f"../{target}", "CARGO_NET_OFFLINE": "true"},
                )
                self.assertTrue(link.samefile(library))

    def test_package_requires_nonempty_library_for_requested_abi(self):
        with TemporaryDirectory() as directory:
            apk = Path(directory) / "test.apk"
            with ZipFile(apk, "w") as archive:
                archive.writestr(f"lib/arm64-v8a/{LIBRARY}", b"library")
                archive.writestr(f"lib/x86_64/{LIBRARY}", b"")
            verify_library("arm64-v8a", apk)
            for abi in ("x86_64", "missing"):
                with self.assertRaises(ValueError):
                    verify_library(abi, apk)
