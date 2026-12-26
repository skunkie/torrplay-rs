# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

"""Check the launcher's masked artwork against the shared TorrPlay logo."""

import json
import math
from pathlib import Path
import re
import unittest
from xml.etree import ElementTree

ROOT = Path(__file__).resolve().parent
RES = ROOT / "native/res"
ANDROID = "{http://schemas.android.com/apk/res/android}"


class LauncherTest(unittest.TestCase):
    def test_phone_and_tv_share_an_optional_touchscreen_launcher(self):
        manifest = ElementTree.parse(ROOT / "native/AndroidManifest.xml")
        features = {f.get(ANDROID + "name"): f.get(ANDROID + "required")
                    for f in manifest.findall("uses-feature")}
        for feature in ("android.hardware.touchscreen", "android.software.leanback"):
            self.assertEqual(features[feature], "false")
        app = manifest.find("application")
        self.assertEqual(app.get(ANDROID + "banner"), "@drawable/torrplay_banner")
        banner = (RES / "drawable-xhdpi/torrplay_banner.png").read_bytes()
        self.assertEqual(int.from_bytes(banner[16:20], "big"), 320)
        self.assertEqual(int.from_bytes(banner[20:24], "big"), 180)
        launchers = {category.get(ANDROID + "name") for intent in app.findall("activity/intent-filter")
                     if intent.find("action").get(ANDROID + "name") == "android.intent.action.MAIN"
                     for category in intent.findall("category")}
        self.assertEqual(launchers, {"android.intent.category.LAUNCHER",
                                     "android.intent.category.LEANBACK_LAUNCHER"})

    def test_launcher_inherits_the_same_product_name_in_every_locale(self):
        app = ElementTree.parse(ROOT / "native/AndroidManifest.xml").find("application")
        label = app.attrib[ANDROID + "label"]
        self.assertEqual(app.find("activity").get(ANDROID + "label", label), label)
        product = json.loads((ROOT / "tauri.conf.json").read_text())["productName"]
        # This file overlays the generated Tauri labels during preparation.
        strings = ElementTree.parse(RES / "values/strings.xml")
        name = strings.find(f"string[@name='{label.removeprefix('@string/')}']")
        self.assertIsNotNone(name)
        self.assertEqual(name.text, product)
        self.assertEqual(name.get("translatable"), "false")

    def test_adaptive_icon_has_one_default_and_a_themed_layer(self):
        icons = list(RES.glob("mipmap*/ic_launcher.xml"))
        self.assertEqual(icons, [RES / "mipmap-anydpi/ic_launcher.xml"])
        icon = ElementTree.parse(icons[0])
        for tag, resource in (
            ("background", "@color/torrplay_tile"),
            ("foreground", "@drawable/torrplay_grid"),
            ("monochrome", "@drawable/torrplay_monochrome"),
        ):
            self.assertEqual(icon.find(tag).attrib[ANDROID + "drawable"], resource)

    def test_grid_matches_both_brand_palettes(self):
        grid = ElementTree.parse(RES / "drawable/torrplay_grid.xml")
        paths = grid.findall("group/path")
        for mode, suffix in (("light", ""), ("dark", "-night")):
            with self.subTest(mode=mode):
                palette = ElementTree.parse(RES / f"values{suffix}/torrplay_colors.xml")
                colors = {"@color/" + c.attrib["name"]: c.text for c in palette.findall("color")}
                logo = ElementTree.parse(ROOT.parent / f"brand/logo-{mode}.svg")
                tile, *pieces = logo.findall("{*}rect")
                self.assertEqual(colors["@color/torrplay_tile"], tile.attrib["fill"])
                self.assertEqual([colors[p.attrib[ANDROID + "fillColor"]] for p in paths],
                                 [piece.attrib["fill"] for piece in pieces])

    def test_status_bar_preserves_the_launcher_grid_and_tile_contrast(self):
        grid = ElementTree.parse(RES / "drawable/torrplay_grid.xml").findall("group/path")
        icon = ElementTree.parse(RES / "drawable/torrplay_notification.xml").getroot()
        paths = icon.findall("group/path")
        for tile, path in zip(grid, paths, strict=True):
            self.assertEqual(path.get(ANDROID + "pathData"), tile.get(ANDROID + "pathData"))
            opacity = float(path.get(ANDROID + "fillAlpha", "1"))
            if tile.get(ANDROID + "fillColor") == "@color/torrplay_empty":
                self.assertTrue(0 < opacity < 0.5)
            else:
                self.assertEqual(opacity, 1)
        for dimension, axis in (("Width", "X"), ("Height", "Y")):
            self.assertEqual(icon.attrib[ANDROID + dimension.lower()], "24dp")
            viewport = float(icon.attrib[ANDROID + "viewport" + dimension])
            margin = float(icon.find("group").attrib[ANDROID + "translate" + axis])
            self.assertEqual(2 * margin + 78, viewport)
            self.assertTrue(19 <= 24 * 78 / viewport <= 21)

    def test_rounded_pieces_fit_the_safe_circle(self):
        for layer in ("grid", "monochrome"):
            vector = ElementTree.parse(RES / f"drawable/torrplay_{layer}.xml").getroot()
            width = float(vector.attrib[ANDROID + "viewportWidth"])
            group = vector.find("group")
            dx, dy = (float(group.attrib[ANDROID + "translate" + axis]) for axis in "XY")
            for path in group.findall("path"):
                # The brand's 22-unit pieces have 5-unit rounded corners.
                start = re.match(r"M(\d+),(\d+)h12", path.attrib[ANDROID + "pathData"])
                x, y = map(float, start.groups())
                far_x = abs(dx + x + 6 - width / 2) + 6
                far_y = abs(dy + y + 11 - width / 2) + 6
                radius_dp = (math.hypot(far_x, far_y) + 5) * 108 / width
                self.assertLessEqual(radius_dp, 33)


if __name__ == "__main__":
    unittest.main()
