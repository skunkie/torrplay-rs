# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

from io import BytesIO
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from zipfile import ZipFile

from runtime_notices import ASSET, render, verify


class RuntimeNoticesTest(unittest.TestCase):
    def test_resolved_runtime_and_nested_notices_are_packaged(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            base = root / "base"
            base.write_text("Rust and client notices")
            jar = BytesIO()
            with ZipFile(jar, "w") as archive:
                archive.writestr("META-INF/NOTICE.txt", "Library attribution")
            aar = root / "library.aar"
            with ZipFile(aar, "w") as archive:
                archive.writestr("classes.jar", jar.getvalue())
                archive.writestr("META-INF/library/LICENSE", "Library license")
            stdlib = root / "stdlib.jar"
            stdlib.write_bytes(jar.getvalue())
            inventory = root / "inventory"
            inventory.write_text(f"androidx.activity:activity:1\t{aar}\n")
            with self.assertRaises(ValueError):
                render(base, inventory)
            inventory.write_text(inventory.read_text() +
                                 f"org.jetbrains.kotlin:kotlin-stdlib:2\t{stdlib}\n"
                                 "project :tauri-android\t\n")
            expected = render(base, inventory)
            for text in (base.read_text(), "androidx.activity:activity:1",
                         "org.jetbrains.kotlin:kotlin-stdlib:2", "project :tauri-android",
                         "Library license", "Library attribution"):
                self.assertIn(text.encode(), expected)
            self.assertNotIn(directory.encode(), expected)
            self.assertEqual(expected.count(b"Library attribution"), 1)
            package = root / "package.zip"
            with ZipFile(package, "w") as archive:
                archive.writestr(ASSET, base.read_bytes())
            with self.assertRaises(ValueError):
                verify(package, expected)
            with ZipFile(package, "w") as archive:
                archive.writestr(ASSET, expected)
            verify(package, expected)


if __name__ == "__main__":
    unittest.main()
