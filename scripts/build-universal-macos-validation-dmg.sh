#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Combine the two signed macOS 15 validation DMGs from the same revision.
set -euo pipefail

if [[ $# != 5 ]]; then
  echo "usage: $0 ARM64_DMG X86_64_DMG ARM64_SOURCES X86_64_SOURCES OUTPUT_DMG" >&2
  exit 2
fi
arm_dmg=$1
intel_dmg=$2
arm_sources=$3
intel_sources=$4
out=$5
mkdir -p "$(dirname "$out")"
stage=$(mktemp -d "$(dirname "$out")/.torrplay-universal.XXXXXX")
arm_mount="$stage/arm64"
intel_mount="$stage/x86_64"
mounts=()
cleanup() {
  local mount failed=0
  for mount in "${mounts[@]}"; do
    hdiutil detach "$mount" || failed=1
  done
  if [[ $failed == 0 ]]; then rm -rf -- "$stage"; fi
}
trap cleanup EXIT
for mount in "$arm_mount" "$intel_mount"; do
  mkdir "$mount"
done
hdiutil attach -readonly -nobrowse -noautoopen -mountpoint "$arm_mount" "$arm_dmg" <<< Y
mounts+=("$arm_mount")
hdiutil attach -readonly -nobrowse -noautoopen -mountpoint "$intel_mount" "$intel_dmg" <<< Y
mounts+=("$intel_mount")

arm="$arm_mount/TorrPlay.app"
intel="$intel_mount/TorrPlay.app"
for app in "$arm" "$intel"; do
  bash scripts/check-macos-help-bundle.sh "$app"
  for bundle in "$app" "$app/Contents/Helpers/TorrPlayer.app"; do
    [[ $(plutil -extract LSMinimumSystemVersion raw "$bundle/Contents/Info.plist") == 15.0 ]]
  done
done
for key in CFBundleIdentifier CFBundleShortVersionString CFBundleVersion; do
  [[ $(plutil -extract "$key" raw "$arm/Contents/Info.plist") == \
     "$(plutil -extract "$key" raw "$intel/Contents/Info.plist")" ]]
done

app="$stage/TorrPlay.app"
ditto "$arm" "$app"
player=Contents/Helpers/TorrPlayer.app
renderer="$player/Contents/Helpers/TorrPlayerRenderer.app"
help="Contents/Helpers/TorrPlay Help.app"
frameworks="$player/Contents/Frameworks"
for binary in Contents/MacOS/torrplay-desktop Contents/MacOS/torrplay \
    "$help/Contents/MacOS/torrplay-help" \
    "$player/Contents/MacOS/torrplayer" "$renderer/Contents/MacOS/torrplay-mpv-surface"; do
  [[ $(lipo -archs "$arm/$binary") == arm64 ]]
  [[ $(lipo -archs "$intel/$binary") == x86_64 ]]
  lipo -create "$arm/$binary" "$intel/$binary" -output "$stage/universal"
  chmod 755 "$stage/universal"
  mv -f "$stage/universal" "$app/$binary"
done

# Each architecture's renderer already links to its own dependency closure
# through the same relative Frameworks directory.
for library in "$intel/$frameworks/"*.dylib; do
  name=${library##*/}
  [[ $(lipo -archs "$library") == x86_64 ]]
  if [[ -f "$arm/$frameworks/$name" ]]; then
    [[ $(lipo -archs "$arm/$frameworks/$name") == arm64 ]]
    lipo -create "$arm/$frameworks/$name" "$library" -output "$app/$frameworks/$name"
  else
    cp -p "$library" "$app/$frameworks/$name"
  fi
done

# Preserve both sets of notices. The native notices and recipes can differ.
resources="$app/$player/Contents/Resources"
rm -rf -- "$resources/runtime-notices"
mkdir "$resources/runtime-notices"
copy_notices() {
  local app_source=$1 arch=$2 source_archive=$3
  ditto "$app_source/$player/Contents/Resources/runtime-notices" "$resources/runtime-notices/$arch"
  cp "$app_source/$player/Contents/Resources/NATIVE-NOTICES.txt" "$resources/NATIVE-NOTICES-$arch.txt"
  cp "$app_source/Contents/Resources/THIRD-PARTY-NOTICES.txt" \
    "$app/Contents/Resources/THIRD-PARTY-NOTICES-$arch.txt"
  local notices="$stage/notices-$arch"
  mkdir "$notices"
  tar -xzf "$source_archive" -C "$notices" runtime/NATIVE-NOTICES.txt runtime/notices
  cmp "$notices/runtime/NATIVE-NOTICES.txt" "$resources/NATIVE-NOTICES-$arch.txt"
  diff -r "$notices/runtime/notices" "$resources/runtime-notices/$arch"
}
copy_notices "$arm" arm64 "$arm_sources"
copy_notices "$intel" x86_64 "$intel_sources"
printf '%s\n' 'See the architecture-specific notices and runtime-notices directories.' \
  > "$app/$player/Contents/Resources/NATIVE-NOTICES.txt"
printf '%s\n' 'See THIRD-PARTY-NOTICES-arm64.txt and THIRD-PARTY-NOTICES-x86_64.txt.' \
  > "$app/Contents/Resources/THIRD-PARTY-NOTICES.txt"

for image in "$app/$frameworks/"*.dylib "$app/$renderer" "$app/$player" "$app/$help" "$app/Contents/MacOS/torrplay" "$app"; do
  codesign --force --sign - --timestamp=none --preserve-metadata=identifier,entitlements,flags "$image"
done
bash scripts/check-macos-help-bundle.sh "$app"
dmgbuild -s packaging/macos/dmg-settings.py -D app="$app" TorrPlay "$stage/TorrPlay.dmg"
mv -f "$stage/TorrPlay.dmg" "$out"
printf '%s\n' "$out"
