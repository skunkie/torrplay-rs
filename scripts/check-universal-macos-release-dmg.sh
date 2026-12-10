#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Test the release image on a fresh GitHub-hosted macOS 15 runner with its
# Homebrew installations and the linker's /usr/local/lib fallback hidden.
set -euo pipefail

if [[ $# != 2 || ${RUNNER_ENVIRONMENT:-} != github-hosted || $(uname -s) != Darwin ]]; then
  echo "usage on a disposable GitHub-hosted Mac: $0 UNIVERSAL_DMG /absolute/path/to/python" >&2
  exit 2
fi
dmg=$1
python=$2
if [[ "$python" != /* || ! -x "$python" ]]; then
  echo "provide the absolute path to a non-Homebrew Python 3.11 or later" >&2
  exit 2
fi
[[ $(sw_vers -productVersion) == 15.* ]]
arch=$(uname -m)
if [[ "$arch" == x86_64 ]]; then
  # The Intel hosted image's icon service can hang during AppKit lookups.
  agent="gui/$(id -u)/com.apple.iconservices.iconservicesagent"
  if launchctl print "$agent" >/dev/null 2>&1; then
    launchctl bootout "$agent" || ! launchctl print "$agent" >/dev/null 2>&1
  fi
  launchctl disable "$agent"
fi

stage=$(mktemp -d "$RUNNER_TEMP/torrplay-clean-mac.XXXXXX")
mount="$stage/mount"
mkdir "$mount"
paths=(/opt/homebrew /usr/local/Homebrew /usr/local/Cellar /usr/local/opt /usr/local/lib /usr/local/bin/brew)
suffix=".torrplay-ci-$$"
mounted=false
cleanup() {
  local status=$? path
  for path in "${paths[@]}"; do
    if [[ -e "$path$suffix" || -L "$path$suffix" ]]; then
      sudo -n /bin/mv "$path$suffix" "$path" || status=1
    fi
  done
  if [[ $mounted == true ]] && ! hdiutil detach "$mount"; then
    exit 1
  fi
  rm -rf -- "$stage"
  exit "$status"
}
for path in "${paths[@]}"; do
  [[ ! -e "$path$suffix" && ! -L "$path$suffix" ]]
done
trap cleanup EXIT
hdiutil attach -readonly -nobrowse -noautoopen -mountpoint "$mount" "$dmg" <<< Y
mounted=true
# The assembly job checked the Finder layout of this same artifact.
app="$stage/TorrPlay.app"
ditto "$mount/TorrPlay.app" "$app"
for path in "${paths[@]}"; do
  if [[ -e "$path" || -L "$path" ]]; then
    sudo -n /bin/mv "$path" "$path$suffix"
  fi
  [[ ! -e "$path" && ! -L "$path" ]]
done

env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin HOME="$HOME" USER="$USER" \
  LOGNAME="$USER" TMPDIR="$stage" DEVELOPER_DIR="$DEVELOPER_DIR" \
  /bin/bash -se -- "$app" "$arch" "$stage" "$python" <<'CHECK'
app=$1
arch=$2
stage=$3
python=$4
if command -v brew; then
  echo "Homebrew is still visible in the test environment." >&2
  exit 1
fi
"$python" -c 'import sys; sys.version_info >= (3, 11) or sys.exit("The playback check needs Python 3.11 or later.")'
bash scripts/check-macos-help-bundle.sh "$app"
player="$app/Contents/Helpers/TorrPlayer.app/Contents"
"$player/MacOS/torrplayer" --surface-version
bash scripts/check-macos-application-startup.sh "$app"
TEST_RUNNER_TORRPLAY_SMOKE_APP="$app" xcodebuild test \
  -project tests/macos-chooser/ChooserSmoke.xcodeproj -scheme ChooserSmoke \
  -destination "platform=macOS,arch=$arch" -parallel-testing-enabled NO \
  MACOSX_DEPLOYMENT_TARGET=15.0 -derivedDataPath "$stage/chooser"
"$python" scripts/check-torrplayer-playback.py "$player/MacOS/torrplayer" \
  client/e2e/fixtures/test-pattern.webm
CHECK
