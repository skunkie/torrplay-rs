#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Disposable native runner only. Keep the secret out of argv, logs, and artifacts.
set -euo pipefail
mode=$1
pprof=$2
(cd diagnostic && sha256sum --check ./*.sha256)
scripts/test-profiler-upgrade.sh ./diagnostic/*.deb
sudo apt-get install --no-remove -y ./diagnostic/*.deb
cmp /usr/bin/torrplay target/release/torrplay
token=/run/torrplay-profiler/token
listener() { ss -Hlt4n 'sport = :8643' | awk '{print $4}'; }
ready() {
  curl --silent --fail --max-time 2 --retry 20 --retry-delay 1 --retry-all-errors \
    http://127.0.0.1:8642/readyz >/dev/null
}
ready
if [[ $mode == manual ]]; then
  test -z "$(listener)"
  sudo test ! -e "$token"
  sudo install -d -m 0700 -o torrplay -g torrplay /run/torrplay-profiler
  sudo -u torrplay sh -ec 'umask 077; openssl rand -hex 32 > "$1"' sh "$token"
  echo "TORRPLAY_PROFILER_TOKEN_FILE=$token" | sudo tee -a /etc/torrplay/torrplay.env >/dev/null
else
  previous=$(sudo sha256sum "$token")
  # Model a retained conffile from manual profiling on a different port.
  sudo tee -a /etc/torrplay/torrplay.env >/dev/null <<'SETTINGS'
TORRPLAY_PROFILER_TOKEN_FILE=/run/torrplay-profiler/missing
TORRPLAY_PROFILER_PORT=18643
SETTINGS
  saved=$(sudo sha256sum /etc/torrplay/torrplay.env)
fi
sudo systemctl restart torrplay
ready
if [[ $mode == auto ]]; then
  test "$saved" = "$(sudo sha256sum /etc/torrplay/torrplay.env)"
  test "$previous" != "$(sudo sha256sum "$token")"
fi
test "$(listener)" = 127.0.0.1:8643
test "$(sudo stat -c %a:%U "$token")" = 600:torrplay
private=$(mktemp -d)
trap 'rm -rf -- "$private"' EXIT
sudo install -m 0600 -o "$(id -u)" "$token" "$private/token"
pid=$(python3 bench/profiler/check_listener.py --target "$(uname -m)-unknown-linux-gnu" \
  --memory rss_bytes --pprof "$pprof" verify 8642 8643 "$private/token" /usr/bin/torrplay)
test "$pid" = "$(systemctl show -p MainPID --value torrplay)"
sudo systemctl stop torrplay
test -z "$(listener)"
if [[ $mode == auto ]]; then
  sudo test ! -e "$token"
fi
