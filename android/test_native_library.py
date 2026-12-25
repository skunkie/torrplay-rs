# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

import os
from pathlib import Path
import struct
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from zipfile import ZipFile

from native_library import LIBRARY, single_apk, verify_library


class NativeLibraryTest(unittest.TestCase):
    def test_exactly_one_variant_output_is_required(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            with self.assertRaises(ValueError):
                single_apk(root)
            expected = root / "app debug.apk"
            expected.touch()
            self.assertEqual(single_apk(root), expected)
            (root / "stale.apk").touch()
            with self.assertRaises(ValueError):
                single_apk(root)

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

    def test_package_requires_a_matching_elf_header(self):
        def header(machine, elf_class=2, alignment=16384):
            data = bytearray(176)
            data[:7] = b"\x7fELF" + bytes([elf_class, 1, 1])
            struct.pack_into("<HHI", data, 16, 3, machine, 1)
            struct.pack_into("<Q", data, 32, 64)
            struct.pack_into("<HHH", data, 52, 64, 56, 2)
            struct.pack_into("<II6Q", data, 64, 1, 5, 0, 0, 0, 128, 128, 16384)
            struct.pack_into("<II6Q", data, 120, 1, 6, 128, 16512, 0, 48, 48, alignment)
            return data

        with TemporaryDirectory() as directory:
            apk = Path(directory) / "test.apk"
            for abi, machine, wrong in [("arm64-v8a", 183, 62), ("x86_64", 62, 183)]:
                with ZipFile(apk, "w") as archive:
                    archive.writestr(f"lib/{abi}/{LIBRARY}", header(machine))
                verify_library(abi, apk)
                with self.assertRaises(ValueError):
                    verify_library("missing", apk)
                for invalid in (b"", b"library", bytes(64), header(wrong), header(machine, 1),
                                header(machine)[:120], header(machine, alignment=4096)):
                    with self.subTest(abi=abi, invalid=invalid):
                        with ZipFile(apk, "w") as archive:
                            archive.writestr(f"lib/{abi}/{LIBRARY}", invalid)
                        with self.assertRaises(ValueError):
                            verify_library(abi, apk)

                with ZipFile(apk, "w") as archive:
                    archive.writestr(f"lib/{abi}/{LIBRARY}", header(machine))
                    archive.writestr(f"lib/{abi}/libextra.so", header(machine, alignment=4096))
                with self.assertRaisesRegex(ValueError, "libextra.so.*16 KB"):
                    verify_library(abi, apk)
