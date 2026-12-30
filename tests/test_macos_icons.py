# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

"""Exercise macOS icon packaging on the Linux repository runner."""

import json
from pathlib import Path
import plistlib
import shutil
import tempfile
import unittest
from unittest.mock import patch

from scripts import macos_icons as icons


class MacIcons(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def test_catalog_matches_every_source_and_compiled_file(self):
        directory = self.root / "icons"
        shutil.copytree(icons.ICONS, directory)
        (directory / "icon.icon/.DS_Store").touch()
        (directory / "torrplayer.icon/Assets/.DS_Store").touch()
        icons.check(directory)
        for name in ("icon.icon/Assets/dark.svg", "torrplayer.icon/icon.json",
                     "icon.car", "torrplayer.car", "icon.icon/Assets/extra.svg"):
            with self.subTest(name=name):
                path = directory / name
                path.write_bytes(b"changed")
                with self.assertRaisesRegex(ValueError, "stale"):
                    icons.check(directory)
                if (icons.ICONS / name).exists():
                    shutil.copyfile(icons.ICONS / name, path)
                else:
                    path.unlink()

    def test_package_keeps_fallback_and_selects_its_own_catalog(self):
        for identifier, filename, stem in (
            ("org.torrplay.desktop", "icon.icns", "icon"),
            ("org.torrplay.player", "TorrPlayer.icns", "torrplayer"),
        ):
            with self.subTest(identifier=identifier):
                app = self.root / f"{identifier}.app"
                resources = app / "Contents/Resources"
                resources.mkdir(parents=True)
                info = {"CFBundleIdentifier": identifier, "CFBundleIconFile": filename,
                        "LSMinimumSystemVersion": "15.0"}
                plist = app / "Contents/Info.plist"
                plist.write_bytes(plistlib.dumps(info))
                fallback = resources / filename
                shutil.copyfile(icons.ICONS / f"{stem}.icns", fallback)
                catalog = resources / "Assets.car"
                icons.bundle_icon(icons.ICONS, app, install=True)
                self.assertEqual(plistlib.loads(plist.read_bytes()), dict(info, CFBundleIconName="Icon"))
                self.assertEqual(catalog.read_bytes(), (icons.ICONS / f"{stem}.car").read_bytes())
                self.assertEqual(fallback.read_bytes(), (icons.ICONS / f"{stem}.icns").read_bytes())
                icons.bundle_icon(icons.ICONS, app)

                catalog.write_bytes(b"other assets")
                with self.assertRaisesRegex(ValueError, "adaptive icon"):
                    icons.bundle_icon(icons.ICONS, app)
                with self.assertRaisesRegex(ValueError, "refusing to replace"):
                    icons.bundle_icon(icons.ICONS, app, install=True)
                self.assertEqual(catalog.read_bytes(), b"other assets")
                fallback.write_bytes(b"wrong")
                with self.assertRaisesRegex(ValueError, "fallback"):
                    icons.bundle_icon(icons.ICONS, app)

    def test_failed_second_compilation_keeps_both_previous_catalogs(self):
        directory = self.root / "icons"
        shutil.copytree(icons.ICONS, directory)
        (directory / "icon.icon/Assets/.DS_Store").touch()
        entries = [{"AssetType": "Icon Image", "Name": "Icon"}]
        for appearance, layer in (("NSAppearanceNameAqua", "light"), ("NSAppearanceNameDarkAqua", "dark")):
            entries.extend([
                {"AssetType": "IconImageStack", "Appearance": appearance},
                {"AssetType": "IconGroup", "Appearance": appearance,
                 "Layers": [{"Name": f"Icon_Assets/{layer}"}]},
            ])

        def compile_icon(command, check):
            source = Path(command[2])
            self.assertTrue((source / "icon.json").is_file())
            self.assertFalse(list(source.rglob(".DS_Store")))
            output = Path(command[command.index("--compile") + 1])
            (output / "Assets.car").write_bytes(b"new")

        reports = [json.dumps(entries), json.dumps(entries[:-1])]
        with patch("subprocess.run", side_effect=compile_icon), \
                patch("subprocess.check_output", side_effect=reports):
            with self.assertRaisesRegex(ValueError, "dark.svg"):
                icons.update(directory)
        self.assertEqual(icons.checksums(directory), icons.checksums(icons.ICONS))
        icons.check(directory)


if __name__ == "__main__":
    unittest.main()
