#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Only a PR has a cumulative diff. On main, a superseded run may never
# have checked changes made before the latest push.
set -euo pipefail

if [[ $EXTENDED == true || ${GITHUB_EVENT_NAME:-} != pull_request ]]; then
  BASE=
elif ! git cat-file -e "${BASE}^{commit}" 2>/dev/null; then
  echo "Base revision unavailable. Checking generated types, notices and the ARM64 APK." >&2
  BASE=
fi

changed() {
  if [[ -z $BASE ]] ||
    ! git diff --quiet --no-renames "$BASE" HEAD -- "$@" \
      rust-toolchain.toml .github/workflows/ scripts/ci-checks.sh; then
    echo true
  else
    echo false
  fi
}

echo "extended=$EXTENDED"
echo "generated=$(changed api/ crates/torrplay-api/)"
echo "notices=$(changed scripts/build-notices.py about.toml packaging/notices.toml \
  LICENSES/Apache-2.0.txt crates/torrplay-server/assets/scalar/ \
  .github/actions/setup-web-client/ client/package.json client/pnpm-lock.yaml \
  client/pnpm-workspace.yaml client/.node-version \
  Cargo.toml Cargo.lock 'crates/*/Cargo.toml' desktop/Cargo.toml desktop/Cargo.lock \
  player/Cargo.toml player/Cargo.lock)"
echo "apk=$(changed android/ Cargo.toml Cargo.lock crates/torrplay/Cargo.toml \
  crates/torrplay/build.rs crates/torrplay-server/Cargo.toml \
  desktop/icons/icon.png LICENSES/MIT.txt scripts/build-notices.py scripts/install-tauri-cli.py)"
