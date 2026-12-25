# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from kotlin_sources import sync_kotlin


class KotlinSourcesTest(unittest.TestCase):
    def test_repeated_preparation_removes_renamed_sources_and_keeps_bindings(self):
        with TemporaryDirectory() as directory:
            native = Path(directory) / "native"
            native.mkdir()
            package = Path(directory) / "android"
            bindings = package / "generated" / "Wry.kt"
            bindings.parent.mkdir(parents=True)
            bindings.write_text("class Wry")
            activity = native / "MainActivity.kt"
            activity.write_text("class MainActivity")
            old = native / "ExternalReservation.kt"
            old.write_text("fun localRelease() = true")
            sync_kotlin(native, package)

            renamed = old.rename(native / "BridgeAdmission.kt")
            activity.write_text("class MainActivity : Wry()")
            sync_kotlin(native, package)

            self.assertFalse((package / old.name).exists())
            self.assertEqual((package / renamed.name).read_text(), renamed.read_text())
            self.assertEqual((package / activity.name).read_text(), activity.read_text())
            self.assertEqual(bindings.read_text(), "class Wry")


if __name__ == "__main__":
    unittest.main()
