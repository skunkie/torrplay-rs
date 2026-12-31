# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

"""Synchronize Kotlin sources in the disposable Tauri project."""

from pathlib import Path
from shutil import copy2

PACKAGE = Path(__file__).resolve().parent / "gen/android/app/src/main/java/org/torrplay/android"


def sync_kotlin(native: Path, package: Path) -> None:
    # TorrPlay owns the package's top-level Kotlin sources. Generated
    # bindings live in a separate subdirectory.
    sources = {source.name: source for source in native.glob("*.kt")}
    if "MainActivity.kt" not in sources:
        raise ValueError("Missing TorrPlay MainActivity.kt")
    for name, source in sources.items():
        copy2(source, package / name)
    for existing in package.glob("*.kt"):
        if existing.name not in sources:
            existing.unlink()


def prepare_binding_directory(source: Path, generated: Path) -> None:
    source.mkdir(parents=True, exist_ok=True)
    # Tauri 2.12.5 watches the output file but not changes to its output
    # directory. Invalidate the old Gradle-side output once on migration.
    if not (source / "TauriActivity.kt").exists():
        (generated / "TauriActivity.kt").unlink(missing_ok=True)


def prepare_wry(source: Path, generated: Path) -> None:
    # Cargo watches both Wry and Tauri outputs. Only edit Gradle's copies.
    if source.resolve() == generated.resolve():
        raise ValueError("Cargo and Gradle bindings must use separate directories")
    files = {path.name: path.read_bytes() for path in source.iterdir()
             if path.suffix in (".kt", ".pro")}
    if "TauriActivity.kt" not in files:
        raise ValueError("Missing generated TauriActivity.kt")
    # Wry 0.57.1 still uses Web SQL and the legacy AndroidX back callback.
    # Keep -Werror everywhere else, including the rest of these bindings.
    for name, statement in (
        ("RustWebView.kt", "settings.databaseEnabled = true"),
        ("WryActivity.kt", "this@WryActivity.onBackPressed()"),
    ):
        lines = files.get(name, b"").decode().splitlines(keepends=True)
        matches = [i for i, line in enumerate(lines) if line.strip() == statement]
        if lines[:1] != ["/* THIS FILE IS AUTO-GENERATED. DO NOT MODIFY!! */\n"] or len(matches) != 1:
            raise ValueError(f"Review the generated Wry deprecation in {source / name}")
        index = matches[0]
        indent = lines[index].split(statement)[0]
        lines.insert(index, indent + '@Suppress("DEPRECATION")\n')
        files[name] = "".join(lines).encode()

    # Wry 0.57.1 immediately dismisses WebView fullscreen requests. Route
    # just these callbacks to the host, retaining the rest of the client.
    name = "RustWebChromeClient.kt"
    chrome = files.get(name, b"").decode()
    for original, replacement in (
        ("override fun onShowCustomView(view: View, callback: CustomViewCallback) {\n"
         "    callback.onCustomViewHidden()\n    super.onShowCustomView(view, callback)\n  }",
         "override fun onShowCustomView(view: View, callback: CustomViewCallback) {\n"
         "    (activity as MainActivity).fullscreen.show(view, callback::onCustomViewHidden)\n  }"),
        ("override fun onHideCustomView() {\n    super.onHideCustomView()\n  }",
         "override fun onHideCustomView() {\n    (activity as MainActivity).fullscreen.hide()\n  }"),
    ):
        if not chrome.startswith("/* THIS FILE IS AUTO-GENERATED. DO NOT MODIFY!! */\n") or chrome.count(original) != 1:
            raise ValueError(f"Review the generated Wry fullscreen callbacks in {source / name}")
        chrome = chrome.replace(original, replacement)
    files[name] = chrome.encode()

    generated.mkdir(parents=True, exist_ok=True)
    for name, content in files.items():
        target = generated / name
        if not target.exists() or target.read_bytes() != content:
            target.write_bytes(content)
    for existing in generated.iterdir():
        if existing.suffix in (".kt", ".pro") and existing.name not in files:
            existing.unlink()


if __name__ == "__main__":
    import sys

    prepare_wry(Path(sys.argv[1]), PACKAGE / "generated")
