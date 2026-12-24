#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Exercise the published ports, persistent database, and Docker's shutdown
# and health-check behavior for a locally available, native TorrPlay image.
set -euo pipefail

if (($# != 2)); then
    echo "Usage: $0 <image reference> <torrplay-bench executable>" >&2
    exit 2
fi

image=$1
bench=$2
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
scratch=$(mktemp -d)
name=torrplay-${scratch##*.}
volume=$name-data
default_volume=$name-default
offline_volume=$name-offline
password='synthetic docker test passphrase'
base=
seeder=
tracker=
playback=

wait_for_fixture_exit() {
    local pid=$1 deadline=$((SECONDS + $2))
    while kill -0 "$pid" 2>/dev/null; do
        ((SECONDS < deadline)) || return 1
        sleep 0.1
    done
}

stop_fixture() {
    local pid failed=0
    for pid in "$seeder" "$tracker"; do
        if [[ -n $pid ]]; then
            kill -INT "$pid" 2>/dev/null || true
        fi
    done
    for pid in "$seeder" "$tracker"; do
        [[ -n $pid ]] || continue
        # A child may still be starting and have no SIGINT handler yet.
        if ! wait_for_fixture_exit "$pid" 5; then
            printf 'Fixture process %s did not stop after SIGINT.\n' "$pid" >&2
            failed=1
            kill -TERM "$pid" 2>/dev/null || true
            if ! wait_for_fixture_exit "$pid" 2; then
                kill -KILL "$pid" 2>/dev/null || true
                if ! wait_for_fixture_exit "$pid" 2; then
                    printf 'Fixture process %s is still alive after SIGKILL.\n' "$pid" >&2
                    continue
                fi
            fi
        fi
        if ! wait "$pid"; then
            printf 'Fixture process %s exited unsuccessfully.\n' "$pid" >&2
            failed=1
        fi
    done
    seeder=
    tracker=
    return "$failed"
}

cleanup() {
    local status=$?
    if ((status != 0)); then
        docker logs "$name" >&2 || true
    fi
    if [[ -n $playback ]]; then
        kill "$playback" 2>/dev/null || true
        wait "$playback" 2>/dev/null || true
    fi
    stop_fixture || true
    docker rm -f "$name" >/dev/null 2>&1 || true
    docker volume rm "$volume" "$default_volume" "$offline_volume" >/dev/null 2>&1 || true
    rm -r "$scratch"
}
trap cleanup EXIT

wait_healthy() {
    local deadline=$((SECONDS + 60))
    until [[ $(docker inspect --format '{{.State.Health.Status}}' "$name") == healthy ]]; do
        [[ $(docker inspect --format '{{.State.Running}}' "$name") == true ]]
        ((SECONDS < deadline)) || { echo 'Container never became healthy.' >&2; return 1; }
        sleep 1
    done
}

start() {
    local data=$1 port=$2
    shift 2
    docker run -d --name "$name" --stop-timeout 45 --log-driver local \
        --network bridge \
        --publish "127.0.0.1::$port" --mount "type=volume,src=$data,dst=/data" \
        "$@" "$image" --data-dir /data --no-dht >/dev/null
    base=http://$(docker port "$name" "$port/tcp")
    wait_healthy
    curl -fsS --noproxy '*' --max-time 5 "$base/readyz" >/dev/null
}

status() {
    curl --silent --show-error --noproxy '*' --max-time 15 --output "$scratch/response" \
        --write-out '%{http_code}' "$@"
}

sign_in() {
    local credentials
    credentials=$(jq -n --arg password "$password" '{password: $password, name: "Container test"}')
    [[ $(status -H 'Content-Type: application/json' --data "$credentials" \
        "$base/api/v1/access-tokens") == 201 ]] || return 1
    jq -er .secret "$scratch/response"
}

start_fixture() {
    local gateway seed_port tracker_port deadline
    gateway=$(docker network inspect --format '{{(index .IPAM.Config 0).Gateway}}' bridge)
    read -r seed_port tracker_port < <(python3 - "$gateway" <<'PY'
import socket
import sys

with socket.socket() as peer, socket.socket() as tracker:
    peer.bind((sys.argv[1], 0))
    tracker.bind((sys.argv[1], 0))
    print(peer.getsockname()[1], tracker.getsockname()[1])
PY
    )
    "$bench" fixtures --fixture oversized-piece --dir "$scratch" \
        --tracker "http://$gateway:$tracker_port/announce"
    "$bench" seed --fixture oversized-piece --dir "$scratch" --listen "$gateway:$seed_port" &
    seeder=$!
    "$bench" tracker --listen "$gateway:$tracker_port" --peer "$gateway:$seed_port" &
    tracker=$!
    deadline=$((SECONDS + 15))
    while true; do
        if ! kill -0 "$seeder" 2>/dev/null; then
            printf 'The local torrent seeder (PID %s) exited during startup.\n' "$seeder" >&2
            return 1
        fi
        if ! kill -0 "$tracker" 2>/dev/null; then
            printf 'The local torrent tracker (PID %s) exited during startup.\n' "$tracker" >&2
            return 1
        fi
        if (echo >/dev/tcp/"$gateway"/"$seed_port") 2>/dev/null &&
            (echo >/dev/tcp/"$gateway"/"$tracker_port") 2>/dev/null; then
            return 0
        fi
        ((SECONDS < deadline)) || { echo 'The local torrent fixture did not start.' >&2; return 1; }
        sleep 0.2
    done
}

stop_cleanly() {
    docker stop "$name" >/dev/null
    [[ $(docker inspect --format '{{.State.ExitCode}}' "$name") == 0 ]]
    docker cp "$name:/data/torrplay.db" "$scratch/torrplay.db"
    python3 - "$scratch/torrplay.db" <<'PY'
import sqlite3
import sys
from contextlib import closing
from pathlib import Path

with closing(sqlite3.connect(Path(sys.argv[1]).as_uri() + "?mode=ro", uri=True)) as db:
    result = db.execute("SELECT clean_shutdown FROM runs WHERE id = 1").fetchone()
    if result != (1,):
        raise SystemExit("TorrPlay did not mark the shutdown as clean.")
PY
    docker rm "$name" >/dev/null
}

docker run --rm --network none --entrypoint /bin/sh "$image" -ec '
    test "$(id -u):$(id -g)" = 10001:10001
    libraries=$(ldd /usr/local/bin/torrplay)
    case "$libraries" in
        *"not found"*) printf "%s\n" "$libraries" >&2; exit 1 ;;
    esac
    test -s /etc/ssl/certs/ca-certificates.crt
    test -s /usr/share/doc/torrplay/MIT.txt
    test -s /usr/share/doc/torrplay/THIRD-PARTY-NOTICES.txt
'

# Exercise the image's default command in isolation. The health check uses
# container loopback, and stop_cleanly verifies the database in the volume.
docker run -d --name "$name" --stop-timeout 45 --log-driver local --network none \
    --mount "type=volume,src=$default_volume,dst=/data" "$image" >/dev/null
wait_healthy
stop_cleanly

start "$volume" 8642
[[ $(status "$base/") == 200 ]]
grep -Fq '<title>TorrPlay' "$scratch/response"
[[ $(status "$base/api/v1/system") == 200 ]]
[[ $(status "$base/api/v1/password") == 404 ]]
# Corepack resolves the pinned pnpm version from the working directory.
(
    cd "$root/client"
    TORRPLAY_DOCKER_URL=$base TORRPLAY_DOCKER_PASSWORD=$password pnpm test:browser
)
[[ $(status "$base/api/v1/system") == 401 ]]
token=$(sign_in)
auth=(-H "Authorization: Bearer $token")
[[ $(status "${auth[@]}" "$base/api/v1/system") == 200 ]]
[[ $(status "${auth[@]}" --dump-header "$scratch/settings.headers" "$base/api/v1/settings") == 200 ]]
etag=$(awk 'tolower($1) == "etag:" { sub(/\r$/, "", $2); print $2 }' "$scratch/settings.headers")
[[ -n $etag ]]
[[ $(status "${auth[@]}" -X PATCH -H "If-Match: $etag" \
    -H 'Content-Type: application/merge-patch+json' \
    --data '{"temporary_torrent_idle_timeout_seconds":301}' "$base/api/v1/settings") == 200 ]]
start_fixture
[[ $(status "${auth[@]}" -F "metainfo=@$scratch/oversized-piece.torrent;type=application/x-bittorrent" \
    -F storage_mode=disk "$base/api/v1/torrents") == 201 ]]
torrent=$(jq -er .links.self "$scratch/response")
files=$(jq -er .links.files "$scratch/response")
[[ $(status "${auth[@]}" "$base$files") == 200 ]]
content=$(jq -er '.items[0].links.content' "$scratch/response")
[[ $(status "${auth[@]}" --range 0-65535 "$base$content") == 206 ]]
cmp "$scratch/response" <(head -c 65536 "$scratch/content/oversized-piece.bin")

# Leave the client connected until shutdown completes, even if detecting
# the active reader used most of the polling window.
curl --disable --fail --silent --noproxy '*' --limit-rate 32K "${auth[@]}" "$base$content" >/dev/null &
playback=$!
deadline=$((SECONDS + 15))
until curl -fsS --noproxy '*' --max-time 3 "${auth[@]}" "$base/api/v1/statistics" |
    jq -e '.active_reader_count > 0' >/dev/null; do
    kill -0 "$playback"
    ((SECONDS < deadline)) || { echo 'No active playback reader before shutdown.' >&2; exit 1; }
    sleep 0.2
done
kill -0 "$playback"
stop_cleanly
kill "$playback" 2>/dev/null || true
wait "$playback" 2>/dev/null || true
playback=
stop_fixture

start "$volume" 8643 --env TORRPLAY_LISTEN=0.0.0.0:8643
[[ $(status "$base/api/v1/system") == 401 ]]
[[ $(status "${auth[@]}" "$base$torrent") == 200 ]]
[[ $(status "${auth[@]}" "$base/api/v1/settings") == 200 ]]
[[ $(jq -er .temporary_torrent_idle_timeout_seconds "$scratch/response") == 301 ]]
[[ $(status "${auth[@]}" --range 0-65535 "$base$content") == 206 ]]
cmp "$scratch/response" <(head -c 65536 "$scratch/content/oversized-piece.bin")
stop_cleanly

printf '%s\n' "$password" | docker run --rm -i --network none \
    --mount "type=volume,src=$offline_volume,dst=/data" \
    "$image" password set --data-dir /data
start "$offline_volume" 8642
[[ $(status "$base/api/v1/system") == 401 ]]
token=$(sign_in)
[[ $(status -H "Authorization: Bearer $token" "$base/api/v1/system") == 200 ]]
stop_cleanly
