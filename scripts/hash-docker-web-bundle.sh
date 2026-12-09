#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

set -euo pipefail

if (($# != 1)); then
    echo "Usage: $0 <web bundle directory>" >&2
    exit 2
fi

cd "$1"
test -s index.html
find . -type f -print0 | LC_ALL=C sort -z |
    xargs -0 sha256sum | sha256sum | cut -d ' ' -f 1
