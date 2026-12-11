#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

set -euo pipefail

dmg=$1
arch=$(uname -m)
stage=$(mktemp -d)
mount="$stage/mount"
mkdir "$mount"
hdiutil attach -readonly -nobrowse -noautoopen -mountpoint "$mount" "$dmg" <<< Y
trap 'hdiutil detach "$mount" && rm -rf -- "$stage"' EXIT
python3 tests/check_macos_dmg_layout.py "$mount"

app="$stage/TorrPlay.app"
ditto "$mount/TorrPlay.app" "$app"
bash scripts/check-macos-help-bundle.sh "$app"
player="$app/Contents/Helpers/TorrPlayer.app"
renderer="$player/Contents/Helpers/TorrPlayerRenderer.app"
for binary in "$app/Contents/MacOS/torrplay-desktop" "$app/Contents/MacOS/torrplay" \
    "$player/Contents/MacOS/torrplayer" "$renderer/Contents/MacOS/torrplay-mpv-surface"; do
  lipo "$binary" -verify_arch arm64 x86_64
done
for bundle in "$app" "$player"; do
  test "$(plutil -extract LSMinimumSystemVersion raw "$bundle/Contents/Info.plist")" = 15.0
done
python3 scripts/check-macos-deployment-target.py 15.0 \
  "$app/Contents/MacOS/torrplay-desktop" "$app/Contents/MacOS/torrplay" \
  "$player/Contents/MacOS/torrplayer" "$renderer/Contents/MacOS/torrplay-mpv-surface" \
  "$player"/Contents/Frameworks/*.dylib

TORRPLAY_MACOS_MINIMUM=15.0 bash scripts/check-macos-icon.sh "$app"
TORRPLAY_MACOS_MINIMUM=15.0 bash scripts/check-macos-icon.sh "$player" desktop/icons/torrplayer.icns
env -i PATH=/usr/bin:/bin "$player/Contents/MacOS/torrplayer" --surface-version
bash scripts/check-macos-application-startup.sh "$app"
TEST_RUNNER_TORRPLAY_SMOKE_APP="$app" xcodebuild test \
  -project tests/macos-chooser/ChooserSmoke.xcodeproj -scheme ChooserSmoke \
  -destination "platform=macOS,arch=$arch" -parallel-testing-enabled NO \
  MACOSX_DEPLOYMENT_TARGET=15.0 -derivedDataPath "$stage/chooser"
python3 scripts/check-torrplayer-playback.py "$player/Contents/MacOS/torrplayer" \
  client/e2e/fixtures/test-pattern.webm
