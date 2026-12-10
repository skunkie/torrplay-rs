#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Builds the macOS application and CLI.
# Run from the repository root with Xcode 26, the Tauri CLI, the built
# web client, and staged offline Help. Install dmgbuild for DMG output.
# Install cargo-about to generate notices, or set TORRPLAY_NOTICES_FILE
# to use a prebuilt notice. A universal TorrPlayer bundle requires
# combined notices through TORRPLAY_NOTICES_FILE.
# A universal build needs both Rust macOS targets. A native TorrPlayer
# bundle selects the build host's architecture.
#
#   scripts/build-application-macos.sh target/dmg/TorrPlay.dmg
#   scripts/build-application-macos.sh --app-only target/TorrPlay.zip

set -euo pipefail

if [[ $# -lt 1 || $# -gt 2 || ( $1 == --app-only && $# != 2 ) ]]; then
  echo "usage: $0 DMG [TorrPlayer.app] | --app-only APP_ZIP" >&2
  exit 2
fi
app_only=false
out=$1
companion=${2:-}
if [[ "$1" == --app-only ]]; then
  app_only=true
  out=$2
  companion=
fi
[[ ! -d $out ]] || {
  echo "the output path is a directory: $out" >&2
  exit 2
}
[[ $(uname -s) == Darwin && -f client/dist/index.html ]] || {
  echo "run on macOS after building the web client" >&2
  exit 1
}
if [[ "$app_only" == false ]] && ! command -v dmgbuild >/dev/null; then
  echo "install dmgbuild from packaging/macos/dmg-requirements.txt" >&2
  exit 1
fi
python3 scripts/check-reference.py --macos-help target/reference/macos/help/index.html

# Sharing the target directory lets Cargo reuse the engine and server built
# for the CLI when it builds the application.
export CARGO_TARGET_DIR="$PWD/target"
macos_target=universal-apple-darwin
macos_version=15.0
icon_config=
build_targets=(aarch64-apple-darwin x86_64-apple-darwin)
if [[ -n "$companion" ]]; then
  [[ -d "$companion" ]] || {
    printf 'TorrPlayer bundle not found at %s. Build a native or universal companion and pass its path.\n' \
      "$companion" >&2
    exit 1
  }
  codesign --verify --deep --strict "$companion"
  player="$companion/Contents/MacOS/torrplayer"
  renderer="$companion/Contents/Helpers/TorrPlayerRenderer.app/Contents/MacOS/torrplay-mpv-surface"
  if lipo "$player" -verify_arch arm64 x86_64; then
    lipo "$renderer" -verify_arch arm64 x86_64
    [[ -n "${TORRPLAY_NOTICES_FILE:-}" ]] || {
      echo "provide combined macOS notices through TORRPLAY_NOTICES_FILE" >&2
      exit 1
    }
  else
    arch=$(uname -m)
    case "$arch" in
      arm64) macos_target=aarch64-apple-darwin ;;
      x86_64) macos_target=x86_64-apple-darwin ;;
      *) echo "Unsupported macOS architecture: $arch" >&2; exit 1 ;;
    esac
    lipo "$player" -verify_arch "$arch"
    lipo "$renderer" -verify_arch "$arch"
    macos_version=${TORRPLAY_MACOS_MINIMUM:-26.0}
    build_targets=("$macos_target")
  fi
  companion_version=$(plutil -extract LSMinimumSystemVersion raw "$companion/Contents/Info.plist") || {
    echo "cannot read the TorrPlayer bundle's minimum macOS version" >&2
    exit 1
  }
  if [[ "$companion_version" != "$macos_version" ]]; then
    printf 'TorrPlayer declares macOS %s as its minimum. Rebuild it with TORRPLAY_MACOS_MINIMUM=%s.\n' \
      "$companion_version" "$macos_version" >&2
    exit 1
  fi
  if [[ "$macos_version" == 15.0 && "$macos_target" != universal-apple-darwin ]]; then
    # Native macOS 15 builds use the bundle's fallback icon.
    icon_config='"icon":["icons/icon.png","icons/icon.icns","icons/icon.ico"],'
  fi
fi
export MACOSX_DEPLOYMENT_TARGET="$macos_version"
mkdir -p desktop/binaries
for target in "${build_targets[@]}"; do
  cargo build --release --locked -p torrplay --target "$target"
  cp "target/$target/release/torrplay" "desktop/binaries/torrplay-$target"
done
if [[ "$macos_target" == universal-apple-darwin ]]; then
  # Tauri builds each target before bundling, so it needs all three names.
  lipo -create desktop/binaries/torrplay-{aarch64,x86_64}-apple-darwin \
    -output desktop/binaries/torrplay-universal-apple-darwin
fi
notices_file=target/notices/THIRD-PARTY-NOTICES.txt
if [[ -n "${TORRPLAY_NOTICES_FILE:-}" ]]; then
  if [[ ! -f $notices_file || ! $TORRPLAY_NOTICES_FILE -ef $notices_file ]]; then
    mkdir -p target/notices
    cp -- "$TORRPLAY_NOTICES_FILE" "$notices_file"
  fi
else
  notices_args=("$notices_file")
  if [[ -n "$companion" ]]; then
    notices_args+=(--gpui-target "$macos_target")
  fi
  python3 scripts/build-notices.py "${notices_args[@]}"
fi

(cd desktop && cargo tauri build --target "$macos_target" --bundles app \
  --config tauri.bundle.conf.json \
  --config tauri.notices.conf.json \
  --config "{\"bundle\":{
    $icon_config
    \"resources\":{
      \"../target/reference/macos/help/index.html\":\"help/index.html\",
      \"../target/reference/macos/help/ru/index.html\":\"help/ru/index.html\"
    },
    \"macOS\":{\"minimumSystemVersion\":\"$macos_version\",\"signingIdentity\":\"-\"}
  }}" \
  -- --locked)
app="target/$macos_target/release/bundle/macos/TorrPlay.app"
[[ -d $app ]] || {
  echo "the bundler did not make $app" >&2
  exit 1
}
if [[ "$app_only" == true ]]; then
  mkdir -p "$(dirname "$out")"
  ditto -c -k --keepParent "$app" "$out"
else
  bash scripts/package-application-macos.sh "$out" "$app" "$companion"
fi
