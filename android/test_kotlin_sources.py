# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from kotlin_sources import prepare_binding_directory, prepare_wry, sync_kotlin


HEADER = "/* THIS FILE IS AUTO-GENERATED. DO NOT MODIFY!! */\n\n"
DEPRECATIONS = {
    "RustWebView.kt": "settings.databaseEnabled = true",
    "WryActivity.kt": "this@WryActivity.onBackPressed()",
}
SHOW = """  override fun onShowCustomView(view: View, callback: CustomViewCallback) {
    callback.onCustomViewHidden()
    super.onShowCustomView(view, callback)
  }
"""
HIDE = """  override fun onHideCustomView() {
    super.onHideCustomView()
  }
"""


def write_bindings(source):
    source.mkdir()
    (source / "TauriActivity.kt").write_text("class TauriActivity")
    (source / "proguard-wry.pro").write_text("-keep class Wry")
    for name, statement in DEPRECATIONS.items():
        (source / name).write_text(HEADER + f"    {statement}\n    otherCall()\n")
    (source / "RustWebChromeClient.kt").write_text(HEADER + SHOW + HIDE + "  otherCall()")


def snapshot(folder):
    return {p.name: (p.read_bytes(), p.stat().st_mtime_ns) for p in folder.iterdir()}


class KotlinSourcesTest(unittest.TestCase):
    def test_switching_from_the_legacy_output_invalidates_the_watched_tauri_file_once(self):
        with TemporaryDirectory() as directory:
            source = Path(directory) / "cargo"
            generated = Path(directory) / "generated"
            generated.mkdir()
            activity = generated / "TauriActivity.kt"
            activity.write_text("class OldActivity")
            prepare_binding_directory(source, generated)
            self.assertFalse(activity.exists())

            (source / activity.name).write_text("class TauriActivity")
            activity.write_text("class TauriActivity")
            prepare_binding_directory(source, generated)
            self.assertEqual(activity.read_text(), "class TauriActivity")

    def test_only_known_generated_statements_are_exempt_on_repeat_builds(self):
        with TemporaryDirectory() as directory:
            generated = Path(directory) / "generated"
            generated.mkdir()
            source = Path(directory) / "cargo"
            write_bindings(source)
            (generated / "Obsolete.kt").touch()
            handwritten = generated.parent / "RustWebView.kt"
            handwritten.write_text("settings.databaseEnabled = true")
            raw = snapshot(source)
            prepare_wry(source, generated)
            first = snapshot(generated)
            prepare_wry(source, generated)
            self.assertEqual(snapshot(source), raw)
            self.assertEqual(snapshot(generated), first)
            self.assertEqual(first.keys(), raw.keys())
            for other in ("TauriActivity.kt", "proguard-wry.pro"):
                self.assertEqual(first[other][0], raw[other][0])
            with self.assertRaises(ValueError):
                prepare_wry(source, source)
            for name, statement in DEPRECATIONS.items():
                self.assertEqual(
                    (generated / name).read_text(),
                    HEADER + '    @Suppress("DEPRECATION")\n' + f"    {statement}\n    otherCall()\n",
                )
            self.assertEqual(handwritten.read_text(), "settings.databaseEnabled = true")
            for unexpected in (handwritten.read_text(), HEADER, HEADER + (handwritten.read_text() + "\n") * 2):
                (source / handwritten.name).write_text(unexpected)
                with self.assertRaises(ValueError):
                    prepare_wry(source, generated)
                self.assertEqual(snapshot(generated), first)

    def test_fullscreen_routes_only_known_wry_callbacks_to_the_activity(self):
        with TemporaryDirectory() as directory:
            source = Path(directory) / "cargo"
            generated = Path(directory) / "generated"
            write_bindings(source)
            chrome = source / "RustWebChromeClient.kt"
            prepare_wry(source, generated)
            first = snapshot(generated)
            prepared = (generated / chrome.name).read_text()
            self.assertIn(".fullscreen.show(view, callback::onCustomViewHidden)", prepared)
            self.assertIn(".fullscreen.hide()", prepared)
            self.assertNotIn("callback.onCustomViewHidden()", prepared)
            self.assertTrue(prepared.endswith("  otherCall()"))
            for unexpected in (HEADER + SHOW, HEADER + HIDE, HEADER + SHOW * 2 + HIDE, SHOW + HIDE):
                chrome.write_text(unexpected)
                with self.assertRaisesRegex(ValueError, "fullscreen"):
                    prepare_wry(source, generated)
                self.assertEqual(snapshot(generated), first)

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
