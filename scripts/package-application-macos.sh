#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Package a built TorrPlay.app. Adding a companion updates the app's signature.
set -euo pipefail

if [[ $# != 3 || ! -d $3 ]]; then
  echo "usage: $0 DMG TorrPlay.app TorrPlayer.app" >&2
  exit 2
fi
out=$1
app=$2
companion=$3
if [[ -d "$out" || ! -d "$app" ]]; then
  echo "provide a DMG output path and a built TorrPlay.app" >&2
  exit 1
fi
command -v dmgbuild >/dev/null || {
  echo "install dmgbuild from packaging/macos/dmg-requirements.txt" >&2
  exit 1
}
helpers="$app/Contents/Helpers"
mkdir -p "$helpers"
ditto "$companion" "$helpers/TorrPlayer.app"
player="$helpers/TorrPlayer.app/Contents"
renderer="$player/Helpers/TorrPlayerRenderer.app/Contents/MacOS/torrplay-mpv-surface"
# Homebrew bottles can require a newer OS than the application declares.
minimum=$(plutil -extract LSMinimumSystemVersion raw "$app/Contents/Info.plist")
python3 scripts/check-macos-deployment-target.py "$minimum" \
  "$app/Contents/MacOS/torrplay-desktop" "$app/Contents/MacOS/torrplay" \
  "$player/MacOS/torrplayer" "$renderer" "$player"/Frameworks/*.dylib
codesign --force --sign - --timestamp=none --preserve-metadata=identifier,entitlements,flags "$app"
codesign --verify --deep --strict "$app"
mkdir -p "$(dirname "$out")"
staging=$(mktemp -d "$(dirname "$out")/.torrplay-dmg.XXXXXX")
trap 'rm -rf "$staging"' EXIT
dmgbuild -s packaging/macos/dmg-settings.py -D app="$app" TorrPlay "$staging/TorrPlay.dmg"
mv -f "$staging/TorrPlay.dmg" "$out"
echo "$out"
