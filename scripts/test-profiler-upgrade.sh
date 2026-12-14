#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Exercise APT's resolver against the client package's real dependency
# without installing a desktop or touching the host's dpkg database.
set -euo pipefail
deb=$(realpath "$1")
cd "$(dirname "$0")/.."
pin=$(python3 - <<'PY'
import re
import tomllib
from pathlib import Path

manifest = tomllib.loads(Path("desktop/Cargo.toml").read_text())
depends = manifest["package"]["metadata"]["deb"]["depends"]
print(re.search(r"torrplay-service \(= ([^)]+)\)", depends)[1])
PY
)
fixture=$(mktemp -d)
trap 'rm -rf -- "$fixture"' EXIT
arch=$(dpkg --print-architecture)
# Retain the runner's actual system libraries and exclude any local TorrPlay install.
awk -v RS='' -v ORS='\n\n' '!/^Package: torrplay-(service|client)\n/' /var/lib/dpkg/status > "$fixture/status"
cat >> "$fixture/status" <<STATUS
Package: torrplay-service
Status: install ok installed
Architecture: $arch
Version: $pin
Description: Regular service fixture

Package: torrplay-client
Status: install ok installed
Architecture: $arch
Version: $pin
Depends: torrplay-service (= $pin)
Description: Installed client fixture

STATUS
dpkg --compare-versions "$(dpkg-deb -f "$deb" Version)" gt "$pin"
LC_ALL=C apt-get --simulate --no-remove -o "Dir::State::status=$fixture/status" install "$deb" > "$fixture/plan" || {
  cat "$fixture/plan"
  exit 1
}
grep '^Inst torrplay-service ' "$fixture/plan"
