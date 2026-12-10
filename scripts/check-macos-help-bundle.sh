#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Verify the Help app's launch metadata, checked-in icon and signed code.
set -euo pipefail

app=$1
root=$(cd "$(dirname "$0")/.." && pwd)
help="$app/Contents/Helpers/TorrPlay Help.app"
plist="$help/Contents/Info.plist"
binary="$help/Contents/MacOS/torrplay-help"

test "$(plutil -extract CFBundleIdentifier raw "$plist")" = org.torrplay.desktop.help
test "$(plutil -extract CFBundleExecutable raw "$plist")" = torrplay-help
test "$(plutil -extract CFBundlePackageType raw "$plist")" = APPL
test "$(plutil -extract CFBundleIconFile raw "$plist")" = Help.icns
cmp "$root/desktop/icons/help.icns" "$help/Contents/Resources/Help.icns"
for key in CFBundleVersion CFBundleShortVersionString LSMinimumSystemVersion; do
  test "$(plutil -extract "$key" raw "$plist")" = \
    "$(plutil -extract "$key" raw "$app/Contents/Info.plist")"
done
test -x "$binary"
read -r -a architectures <<< "$(lipo -archs "$app/Contents/MacOS/torrplay-desktop")"
lipo "$binary" -verify_arch "${architectures[@]}"
minimum=$(plutil -extract LSMinimumSystemVersion raw "$plist")
python3 "$root/scripts/check-macos-deployment-target.py" "$minimum" "$binary"
for guide in index.html ru/index.html; do
  recovery="$app/Contents/Resources/help/$guide"
  test -s "$recovery"
  cmp "$recovery" "$help/Contents/Resources/help/$guide"
done
codesign --verify --deep --strict "$app"
