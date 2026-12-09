#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Tests the loopback-only Compose topology from a separate network namespace.
# Run on a disposable Linux runner with Docker and passwordless sudo.
set -euo pipefail

if (($# != 1)); then
    echo "Usage: $0 <image reference>" >&2
    exit 2
fi

image=$1
scratch=$(mktemp -d)
suffix=${scratch##*.}
namespace=tp-${suffix:0:8}
link=tp${suffix:0:8}
peer=${link}p
name=torrplay-bridge-${suffix}
bridge=$name
host_ip=198.18.0.1
client_ip=198.18.0.2
port=8642

cleanup() {
    local status=$?
    if ((status != 0)); then
        docker logs "$name" >&2 || true
    fi
    docker rm -f "$name" >/dev/null 2>&1 || true
    docker network rm "$bridge" >/dev/null 2>&1 || true
    sudo ip netns del "$namespace" 2>/dev/null || true
    sudo ip link del "$link" 2>/dev/null || true
    rm -r "$scratch"
}
trap cleanup EXIT

sudo ip netns add "$namespace"
sudo ip link add "$link" type veth peer name "$peer"
sudo ip link set "$peer" netns "$namespace"
sudo ip addr add "$host_ip/30" dev "$link"
sudo ip link set "$link" up
sudo ip -n "$namespace" addr add "$client_ip/30" dev "$peer"
sudo ip -n "$namespace" link set "$peer" up
sudo ip -n "$namespace" link set lo up

start() {
    local published_address=$1
    shift
    docker run -d --name "$name" --network "$bridge" \
        --publish "$published_address:$port:8642/tcp" \
        "$@" "$image" --data-dir /data --no-dht >/dev/null
    local deadline=$((SECONDS + 35))
    until curl -fsS --noproxy '*' --max-time 2 "http://$published_address:$port/readyz" >/dev/null; do
        ((SECONDS < deadline)) || { echo 'The bridge test container failed to start.' >&2; return 1; }
        sleep 1
    done
}

probe() {
    sudo ip netns exec "$namespace" python3 "$(dirname "${BASH_SOURCE[0]}")/probe-docker-tcp.py" "$@"
}

# Allow direct routing for the positive control on the disposable runner.
# Docker Engine 28.0 supports nat-unprotected for this test.
docker network create --opt com.docker.network.bridge.gateway_mode_ipv4=nat-unprotected "$bridge" >/dev/null
subnet=$(docker network inspect --format '{{(index .IPAM.Config 0).Subnet}}' "$bridge")
start "$host_ip"
container_ip=$(docker inspect --format '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$name")
sudo ip -n "$namespace" route add "$subnet" via "$host_ip"
probe reachable "$host_ip" "$port"
probe reachable "$container_ip" 8642
docker rm -f "$name" >/dev/null
docker network rm "$bridge" >/dev/null

docker network create --subnet "$subnet" "$bridge" >/dev/null
start 127.0.0.1 --ip "$container_ip"
probe isolated "$host_ip" "$port"
probe isolated "$container_ip" 8642
curl -fsS --noproxy '*' --max-time 3 "http://127.0.0.1:$port/api/v1/system" >/dev/null
