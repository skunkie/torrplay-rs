#!/bin/sh
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

set -eu
umask 077
dir=$(dirname "$0")
tmp=${TMPDIR:-/tmp}
if [ -d /data/local/tmp ] && [ -x /system/bin/sh ]; then tmp=/data/local/tmp; fi
private=$(mktemp -d "$tmp/torrplay-profiler.XXXXXXXX")
export TORRPLAY_PROFILER_TOKEN_FILE="$private/token"
trap 'rm -f "$private/token"; rmdir "$private"' EXIT
od -v -An -N32 -tx1 /dev/urandom | tr -d ' \n' > "$private/token"
test "$(wc -c < "$private/token")" -eq 64
printf 'Profiler token file: %s\n' "$private/token" >&2
# A background child can inherit ignored INT, so request graceful shutdown
# with TERM for all three signals. Keep the credential until the child exits.
child=
stopping=false
stop_child() {
    stopping=true
    if [ -n "$child" ]; then
        trap '' HUP INT TERM
        kill -TERM "$child" 2>/dev/null || true
        wait "$child" && exit 0
        exit "$?"
    fi
}
trap stop_child HUP INT TERM
"$dir/@BINARY@" "$@" <&0 &
child=$!
if [ "$stopping" = true ]; then stop_child; fi
wait "$child"
