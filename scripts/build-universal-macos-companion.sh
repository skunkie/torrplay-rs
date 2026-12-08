#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Combine signed macOS 15 companions and verify their matching source notices.
set -euo pipefail

if [[ $# != 2 ]]; then
  echo "usage: $0 NATIVE_ARTIFACT_DIRECTORY OUTPUT_TORRPLAYER_APP" >&2
  exit 2
fi
inputs=$1
out=$2
mkdir -p "$(dirname "$out")"
if [[ -e "$out" || -L "$out" ]]; then
  printf 'An output already exists at %s. Choose a new output path.\n' "$out" >&2
  exit 1
fi
stage=$(mktemp -d "$(dirname "$out")/.universal-player.XXXXXX")
trap 'rm -rf -- "$stage"' EXIT

player=Contents/MacOS/torrplayer
renderer=Contents/Helpers/TorrPlayerRenderer.app
surface=$renderer/Contents/MacOS/torrplay-mpv-surface
frameworks=Contents/Frameworks

for arch in arm64 x86_64; do
  ditto -x -k "$inputs/TorrPlayer-$arch.zip" "$stage/$arch"
  app="$stage/$arch/TorrPlayer.app"
  codesign --verify --deep --strict "$app"
  [[ $(plutil -extract LSMinimumSystemVersion raw "$app/Contents/Info.plist") == 15.0 ]]
  for binary in "$app/$player" "$app/$surface" "$app/$frameworks/"*.dylib; do
    [[ $(lipo -archs "$binary") == "$arch" ]]
  done
  source_dir="$stage/source-$arch"
  mkdir "$source_dir"
  tar -xzf "$inputs/torrplayer-macos-$arch-runtime-source.tar.gz" -C "$source_dir" \
    runtime/NATIVE-NOTICES.txt runtime/notices
  cmp "$source_dir/runtime/NATIVE-NOTICES.txt" "$app/Contents/Resources/NATIVE-NOTICES.txt"
  diff -r "$source_dir/runtime/notices" "$app/Contents/Resources/runtime-notices"
done

arm="$stage/arm64/TorrPlayer.app"
intel="$stage/x86_64/TorrPlayer.app"
app="$stage/TorrPlayer.app"
for bundle in . "$renderer"; do
  cmp "$arm/$bundle/Contents/Info.plist" "$intel/$bundle/Contents/Info.plist"
done
ditto "$arm" "$app"
for binary in "$player" "$surface"; do
  lipo -create "$arm/$binary" "$intel/$binary" -output "$app/$binary"
  chmod 755 "$app/$binary"
done
# Each architecture can have a different dependency closure.
for library in "$intel/$frameworks/"*.dylib; do
  name=${library##*/}
  if [[ -f "$arm/$frameworks/$name" ]]; then
    lipo -create "$arm/$frameworks/$name" "$library" -output "$app/$frameworks/$name"
  else
    cp -p "$library" "$app/$frameworks/$name"
  fi
done

resources="$app/Contents/Resources"
mv "$resources/runtime-notices" "$stage/arm64-notices"
mkdir "$resources/runtime-notices"
mv "$stage/arm64-notices" "$resources/runtime-notices/arm64"
ditto "$intel/Contents/Resources/runtime-notices" "$resources/runtime-notices/x86_64"
mv "$resources/NATIVE-NOTICES.txt" "$resources/NATIVE-NOTICES-arm64.txt"
cp "$intel/Contents/Resources/NATIVE-NOTICES.txt" "$resources/NATIVE-NOTICES-x86_64.txt"
printf '%s\n' 'See the architecture-specific native notices and runtime-notices directories.' \
  > "$resources/NATIVE-NOTICES.txt"

for image in "$app/$frameworks/"*.dylib "$app/$renderer" "$app"; do
  codesign --force --sign - --timestamp=none --preserve-metadata=identifier,entitlements,flags "$image"
done
codesign --verify --deep --strict "$app"
python3 scripts/check-macos-deployment-target.py 15.0 \
  "$app/$player" "$app/$surface" "$app/$frameworks/"*.dylib
mv "$app" "$out"
