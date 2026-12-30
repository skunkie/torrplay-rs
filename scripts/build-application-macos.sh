#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Builds the macOS application and CLI.
# Run from the repository root with Xcode 26, the Tauri CLI, the built
# web client, and staged offline Help. Install dmgbuild for DMG output.
# Install cargo-about to generate notices, or set TORRPLAY_NOTICES_FILE
# to use a prebuilt notice.
#
#   scripts/build-application-macos.sh target/dmg/TorrPlay-arm64.dmg target/torrplayer-macos/TorrPlayer.app

set -euo pipefail

if [[ $# != 2 || ! -d $2 ]]; then
  echo "usage: $0 DMG TorrPlayer.app" >&2
  exit 2
fi
out=$1
companion=$2
[[ ! -d $out ]] || {
  echo "the output path is a directory: $out" >&2
  exit 2
}
[[ $(uname -s) == Darwin && $(uname -m) == arm64 && -f client/dist/index.html ]] || {
  echo "run on Apple Silicon after building the web client" >&2
  exit 1
}
if ! command -v dmgbuild >/dev/null; then
  echo "install dmgbuild from packaging/macos/dmg-requirements.txt" >&2
  exit 1
fi
python3 scripts/check-reference.py --macos-help target/reference/macos/help/index.html

# Sharing the target directory lets Cargo reuse the engine and server built
# for the CLI when it builds the application.
export CARGO_TARGET_DIR="$PWD/target/macos-app"
macos_target=aarch64-apple-darwin
export MACOSX_DEPLOYMENT_TARGET=15.0
codesign --verify --deep --strict "$companion"
python3 scripts/macos_icons.py verify "$companion"
player="$companion/Contents/MacOS/torrplayer"
renderer="$companion/Contents/Helpers/TorrPlayerRenderer.app/Contents/MacOS/torrplay-mpv-surface"
[[ $(lipo -archs "$player") == arm64 && $(lipo -archs "$renderer") == arm64 ]] || {
  echo "TorrPlayer and its renderer must be built for Apple Silicon." >&2
  exit 1
}
[[ $(plutil -extract LSMinimumSystemVersion raw "$companion/Contents/Info.plist") == "$MACOSX_DEPLOYMENT_TARGET" ]] || {
  echo "Rebuild TorrPlayer with the macOS 15 deployment target." >&2
  exit 1
}

mkdir -p desktop/binaries
cargo build --release --locked -p torrplay --target "$macos_target"
cp "$CARGO_TARGET_DIR/$macos_target/release/torrplay" "desktop/binaries/torrplay-$macos_target"
notices_file=target/notices/THIRD-PARTY-NOTICES.txt
if [[ -n "${TORRPLAY_NOTICES_FILE:-}" ]]; then
  if [[ ! -f $notices_file || ! $TORRPLAY_NOTICES_FILE -ef $notices_file ]]; then
    mkdir -p target/notices
    cp -- "$TORRPLAY_NOTICES_FILE" "$notices_file"
  fi
else
  python3 scripts/build-notices.py "$notices_file" --torrplayer-target "$macos_target"
fi

(cd desktop && cargo tauri build --target "$macos_target" --bundles app \
  --config tauri.bundle.conf.json \
  --config tauri.notices.conf.json \
  --config "{\"bundle\":{
    \"icon\":[\"icons/icon.png\",\"icons/icon.icns\",\"icons/icon.ico\"],
    \"resources\":{
      \"../target/reference/macos/help/index.html\":\"help/index.html\",
      \"../target/reference/macos/help/ru/index.html\":\"help/ru/index.html\"
    },
    \"macOS\":{\"minimumSystemVersion\":\"$MACOSX_DEPLOYMENT_TARGET\",\"signingIdentity\":\"-\"}
  }}" \
  -- --locked)
app="$CARGO_TARGET_DIR/$macos_target/release/bundle/macos/TorrPlay.app"
[[ -d $app ]] || {
  echo "the bundler did not make $app" >&2
  exit 1
}
# Build the same viewer without the server and give it its own Dock identity.
# Build in a separate target directory so this binary can never replace the
# default application binary in the Tauri bundle.
help_app="$app/Contents/Helpers/TorrPlay Help.app"
help_contents="$help_app/Contents"
help_target_dir="$CARGO_TARGET_DIR/macos-help"
mkdir -p "$help_contents/MacOS" "$help_contents/Resources/help/ru"
cargo build --release --locked --manifest-path desktop/Cargo.toml \
  --target-dir "$help_target_dir" --target "$macos_target" --no-default-features --features macos-help
help_binary="$help_contents/MacOS/torrplay-help"
cp "$help_target_dir/$macos_target/release/torrplay-desktop" "$help_binary"
chmod 755 "$help_binary"
cp desktop/icons/help.icns "$help_contents/Resources/Help.icns"
# Launch Services may translocate the Help app independently of TorrPlay.
# Seal a copy of both guides inside Help and keep the outer recovery copies.
for guide in index.html ru/index.html; do
  cp "$app/Contents/Resources/help/$guide" "$help_contents/Resources/help/$guide"
done
python3 - "$app/Contents/Info.plist" "$help_contents/Info.plist" <<'PLIST'
import plistlib
import sys

with open(sys.argv[1], "rb") as source:
    app = plistlib.load(source)
help = {
    "CFBundleIdentifier": "org.torrplay.desktop.help",
    "CFBundleName": "TorrPlay Help",
    "CFBundleDisplayName": "TorrPlay Help",
    "CFBundleExecutable": "torrplay-help",
    "CFBundleIconFile": "Help.icns",
    "CFBundlePackageType": "APPL",
    "NSHighResolutionCapable": True,
}
for key in ("CFBundleVersion", "CFBundleShortVersionString", "LSMinimumSystemVersion"):
    help[key] = app[key]
with open(sys.argv[2], "wb") as output:
    plistlib.dump(help, output)
PLIST
python3 scripts/macos_icons.py install "$app"
codesign --force --sign - --timestamp=none "$help_app"
codesign --force --sign - --timestamp=none --preserve-metadata=identifier,entitlements,flags "$app"
bash scripts/check-macos-help-bundle.sh "$app"

bash scripts/package-application-macos.sh "$out" "$app" "$companion"
