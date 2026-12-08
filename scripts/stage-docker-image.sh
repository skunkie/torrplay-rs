#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

set -euo pipefail

if (($# != 3)); then
    echo "Usage: $0 <service executable> <third-party notices> <build context>" >&2
    exit 2
fi

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
install -D -m 0755 "$1" "$3/torrplay"
install -D -m 0644 "$2" "$3/THIRD-PARTY-NOTICES.txt"
install -m 0644 "$root/LICENSES/MIT.txt" "$3/MIT.txt"
install -m 0755 "$root/packaging/docker/torrplay-ready" "$3/torrplay-ready"
install -m 0644 "$root/packaging/docker/Dockerfile" "$3/Dockerfile"
