#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

set -euo pipefail

app=$1
test_home=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/torrplay-home.XXXXXX")
pid=
cleanup() {
  local status=$?
  if [[ -n "$pid" ]]; then
    kill -KILL "$pid" 2>/dev/null || true
    wait "$pid" || true
  fi
  if (( status != 0 )) && [[ -f "$test_home/startup.log" ]]; then
    cat "$test_home/startup.log" >&2 || true
  fi
  rm -rf -- "$test_home" || exit 1
  exit "$status"
}
trap cleanup EXIT
moved="$test_home/Moved TorrPlay.app"
ditto "$app" "$moved"
moved=$(cd "$moved" && pwd -P)
invalid_log="$test_home/invalid-startup.log"
if ! HOME="$test_home" TORRPLAY_LISTEN=invalid python3 - \
  "$moved/Contents/MacOS/torrplay-desktop" > "$invalid_log" 2>&1 <<'PY'
import subprocess
import sys

try:
    result = subprocess.run([sys.argv[1]], timeout=10)
except subprocess.TimeoutExpired:
    sys.exit("The invalid-startup probe timed out.")
if result.returncode != 2:
    sys.exit(f"The invalid-startup probe exited with {result.returncode}, expected 2.")
PY
then
  cat "$invalid_log"
  exit 1
fi
grep -F "$moved/Contents/Resources/help/index.html" "$invalid_log" || {
  cat "$invalid_log"
  exit 1
}
data_dir="$test_home/Library/Application Support/org.torrplay.desktop"
api=http://127.0.0.1:8643
mkdir -p "$data_dir"
printf '%s\n' 'TORRPLAY_ALLOWED_HOSTS=torrplay,*.home.arpa' \
  'TORRPLAY_LISTEN=127.0.0.1:8643' 'TORRPLAY_LOG_FORMAT=text' > "$data_dir/torrplay.env"
env -u TORRPLAY_ALLOWED_HOSTS -u TORRPLAY_DOWNLOAD_DIR -u TORRPLAY_LISTEN -u TORRPLAY_LOG_FORMAT \
  HOME="$test_home" NO_COLOR=1 \
  "$moved/Contents/MacOS/torrplay-desktop" --no-dht > "$test_home/startup.log" 2>&1 &
pid=$!
deadline=$((SECONDS + 60))
until curl -fs -o /dev/null --max-time 2 "$api/readyz"; do
  kill -0 "$pid" && (( SECONDS < deadline )) || exit 1
  sleep 0.5
done
for host in torrplay nas.home.arpa; do
  curl -fsS -o /dev/null --max-time 2 -H "Host: $host" "$api/api/v1"
done
code=$(curl -sS -o /dev/null -w '%{http_code}' --max-time 2 \
  -H 'Host: other.example' "$api/api/v1")
if [[ "$code" != 421 ]]; then
  echo "The unlisted host received $code instead of 421" >&2
  exit 1
fi
kill -TERM "$pid"
deadline=$((SECONDS + 45))
while kill -0 "$pid" 2>/dev/null; do
  (( SECONDS < deadline )) || exit 1
  sleep 0.5
done
status=0
wait "$pid" || status=$?
pid=
(( status == 0 )) || exit "$status"
if ! grep -Eq '^[0-9]{4}-[0-9]{2}-[0-9]{2}T.*API is listening' "$test_home/startup.log"; then
  echo 'The startup log did not contain a text-format API listener record' >&2
  exit 1
fi
[[ -f "$data_dir/torrplay.db" && -d "$data_dir/logs" ]]
HOME="$test_home" "$moved/Contents/MacOS/torrplay" backup create --output "$test_home/backup.zip"
[[ -s "$test_home/backup.zip" ]]
