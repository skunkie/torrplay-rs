#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Use the normal package inputs, but keep the diagnostic unit override out
# of the release tree. Only automatic builds create a token on startup.
set -euo pipefail
out=$1
mode=$2
[[ $mode == auto || $mode == manual ]] || exit 2
mkdir -p "$out"
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
CARGO_PROFILE_RELEASE_DEBUG=1 cargo build --locked --release -p torrplay --features heap-profiling
cargo deb --locked --no-build -p torrplay --features heap-profiling --no-strip \
  --output "$stage/base.deb" --fast
# Keep the client's exact dependency on the regular build of this revision
# satisfiable without claiming compatibility with other service versions.
base=$(dpkg-deb -f "$stage/base.deb" Version)
version="$base+profiler.v3.${GITHUB_RUN_NUMBER}.${GITHUB_RUN_ATTEMPT}.${GITHUB_SHA:0:8}.$mode"
dpkg-deb -R "$stage/base.deb" "$stage/root"
cmp target/release/torrplay "$stage/root/usr/bin/torrplay"
sed -i "s/^Version:.*/Version: $version\nProvides: torrplay-service (= $base)/" "$stage/root/DEBIAN/control"
if [[ $mode == auto ]]; then
  sed -i 's/^Depends: /Depends: openssl, /;s/^Description:.*/Description: TorrPlay diagnostic service with automatic loopback heap profiling/' \
    "$stage/root/DEBIAN/control"
  dropin="$stage/root/usr/lib/systemd/system/torrplay.service.d"
  # systemd loads EnvironmentFile entries in order, after Environment.
  # Override just the profiler settings without editing the user's file.
  mkdir -p "$dropin" "$stage/root/usr/lib/torrplay"
  cat > "$stage/root/usr/lib/torrplay/profiler.env" <<'SETTINGS'
TORRPLAY_PROFILER_TOKEN_FILE=/run/torrplay-profiler/token
TORRPLAY_PROFILER_PORT=8643
SETTINGS
  cat > "$dropin/profiler.conf" <<'UNIT'
[Service]
RuntimeDirectory=torrplay-profiler
RuntimeDirectoryMode=0700
EnvironmentFile=/usr/lib/torrplay/profiler.env
ExecStartPre=/bin/sh -ec 'umask 077; openssl rand -hex 32 > /run/torrplay-profiler/token'
UNIT
else
  sed -i 's/^Description:.*/Description: TorrPlay diagnostic service with opt-in heap profiling/' "$stage/root/DEBIAN/control"
fi
deb="torrplay-service_${version}_$(dpkg --print-architecture).deb"
dpkg-deb --root-owner-group -Zzstd -z9 -b "$stage/root" "$out/$deb"
(cd "$out" && sha256sum "$deb" > "$deb.sha256")
