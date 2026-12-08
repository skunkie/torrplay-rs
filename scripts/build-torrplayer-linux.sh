#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Build the Linux companion and renderer against the distribution's libmpv.
set -euo pipefail

if [[ $# -lt 1 || $# -gt 2 ]]; then
  echo "usage: $0 OUTPUT_DIRECTORY [EXECUTABLE_SUFFIX]" >&2
  exit 2
fi
out=$1
suffix=${2:-}
cflags=$(pkg-config --cflags mpv)
libs=$(pkg-config --libs mpv)
read -r -a mpv_cflags <<< "$cflags"
read -r -a mpv_libs <<< "$libs"

cargo build --release --locked --manifest-path player/Cargo.toml \
  --target-dir target/gpui-player
mkdir -p "$out"
strip --strip-unneeded -o "$out/torrplayer$suffix" target/gpui-player/release/torrplayer
cc -std=c11 -O2 -Wall -Wextra -Werror "${mpv_cflags[@]}" player/mpv-surface.c \
  "${mpv_libs[@]}" -lm -o "$out/torrplay-mpv-surface$suffix"
strip --strip-unneeded "$out/torrplay-mpv-surface$suffix"
