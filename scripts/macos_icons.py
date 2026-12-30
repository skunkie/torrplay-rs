#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

"""Compile the two Dock icons on macOS 26 and package them without actool."""

import argparse
import hashlib
import json
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tempfile


ICONS = Path(__file__).resolve().parents[1] / "desktop/icons"
MANIFEST = "macos-catalogs.sha256"
BUNDLES = {
    "org.torrplay.desktop": ("icon", "icon.icns"),
    "org.torrplay.player": ("torrplayer", "TorrPlayer.icns"),
}


def checksums(icons):
    lines = []
    for stem, _ in BUNDLES.values():
        source = icons / f"{stem}.icon"
        files = sorted(path for path in source.rglob("*")
                       if path.name != ".DS_Store" and path.is_file())
        for path in [icons / f"{stem}.car", *files]:
            digest = hashlib.sha256(path.read_bytes()).hexdigest()
            lines.append(f"{digest}  {path.relative_to(icons).as_posix()}\n")
    return "".join(lines)


def check(icons):
    if checksums(icons) != (icons / MANIFEST).read_text(encoding="utf-8"):
        raise ValueError("stale macOS icon catalogs; run python3 scripts/macos_icons.py update on macOS 26")


def validate_appearances(entries):
    if not any(item.get("AssetType") == "Icon Image" and item.get("Name") == "Icon"
               for item in entries):
        raise ValueError("asset catalog has no app icon named Icon")
    for appearance, layer in (("NSAppearanceNameAqua", "light"), ("NSAppearanceNameDarkAqua", "dark")):
        items = [item for item in entries if item.get("Appearance") == appearance]
        if not any(item.get("AssetType") == "IconImageStack" for item in items):
            raise ValueError(f"missing icon stack for {appearance}")
        if not any(image.get("Name") == f"Icon_Assets/{layer}"
                   for item in items if item.get("AssetType") == "IconGroup"
                   for image in item.get("Layers", [])):
            raise ValueError(f"missing {layer}.svg for {appearance}")


def update(icons):
    # Each bundle has its own catalog with the same logical app icon name.
    # As in Tauri, only the adaptive catalog targets 26. The app targets 15.
    with tempfile.TemporaryDirectory() as tmp:
        for stem, _ in BUNDLES.values():
            stage = Path(tmp) / stem
            source = stage / "Icon.icon"
            output = stage / "catalog"
            shutil.copytree(icons / f"{stem}.icon", source, ignore=shutil.ignore_patterns(".DS_Store"))
            output.mkdir()
            subprocess.run([
                "xcrun", "actool", source, "--compile", output,
                "--output-format", "human-readable-text", "--notices", "--warnings",
                "--output-partial-info-plist", stage / "Info.plist",
                "--app-icon", "Icon", "--include-all-app-icons",
                "--enable-on-demand-resources", "NO", "--development-region", "en",
                "--target-device", "mac", "--minimum-deployment-target", "26.0",
                "--platform", "macosx",
            ], check=True)
            info = subprocess.check_output(["assetutil", "--info", output / "Assets.car"])
            validate_appearances(json.loads(info))

        # Leave the previous pair intact if either compilation or check fails.
        for stem, _ in BUNDLES.values():
            shutil.copyfile(Path(tmp) / stem / "catalog/Assets.car", icons / f"{stem}.car")
        (icons / MANIFEST).write_text(checksums(icons), encoding="utf-8")


def bundle_icon(icons, app, install=False):
    contents = app / "Contents"
    plist = contents / "Info.plist"
    info = plistlib.loads(plist.read_bytes())
    identifier = info.get("CFBundleIdentifier")
    if identifier not in BUNDLES:
        raise ValueError(f"{app}: unexpected bundle identifier {identifier}")
    stem, fallback = BUNDLES[identifier]
    resources = contents / "Resources"
    if info.get("CFBundleIconFile") not in (fallback, Path(fallback).stem):
        raise ValueError(f"{app}: expected CFBundleIconFile to name {fallback}")
    if (resources / fallback).read_bytes() != (icons / f"{stem}.icns").read_bytes():
        raise ValueError(f"{app}: incorrect fallback icon")

    source = icons / f"{stem}.car"
    catalog = resources / "Assets.car"
    if install:
        # Never replace a catalog containing other resources from the bundler.
        if not catalog.exists():
            shutil.copyfile(source, catalog)
        if catalog.read_bytes() != source.read_bytes():
            raise ValueError(f"{app}: refusing to replace an existing asset catalog")
        info["CFBundleIconName"] = "Icon"
        plist.write_bytes(plistlib.dumps(info, sort_keys=False))
    if info.get("CFBundleIconName") != "Icon" or catalog.read_bytes() != source.read_bytes():
        raise ValueError(f"{app}: incorrect adaptive icon")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("update", help="compile both catalogs with Xcode 26")
    commands.add_parser("check", help="verify the artwork and compiled catalog checksums")
    for command in ("install", "verify"):
        commands.add_parser(command).add_argument("app", type=Path)
    args = parser.parse_args()
    if args.command == "update":
        update(ICONS)
    check(ICONS)
    if args.command in ("install", "verify"):
        bundle_icon(ICONS, args.app, install=args.command == "install")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, plistlib.InvalidFileException, subprocess.CalledProcessError) as error:
        sys.exit(f"macos_icons: {error}")
