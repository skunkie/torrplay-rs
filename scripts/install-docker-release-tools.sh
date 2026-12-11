#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

set -euo pipefail

install_release_tool() {
    local url=$1 checksum=$2 member=$3
    curl --fail --silent --show-error --location --retry 3 --max-time 90 \
        --output "$download/tool.tar.gz" "$url"
    printf '%s  %s\n' "$checksum" "$download/tool.tar.gz" | sha256sum --check --strict
    tar -xzf "$download/tool.tar.gz" -C "$download" "$member"
    install -m 0755 "$download/$member" "$RUNNER_TEMP/docker-release-bin/"
}

download=$(mktemp -d)
trap 'rm -r "$download"' EXIT
mkdir -p "$RUNNER_TEMP/docker-release-bin"
install_release_tool \
    https://github.com/cli/cli/releases/download/v2.106.1/gh_2.106.1_linux_amd64.tar.gz \
    1bbab1a7006c882dcfb729ea48dd592958b0a681b38da26692018f941955266d \
    gh_2.106.1_linux_amd64/bin/gh
if [[ ${1:-} != gh ]]; then
    install_release_tool \
        https://github.com/oras-project/oras/releases/download/v1.3.0/oras_1.3.0_linux_amd64.tar.gz \
        6cdc692f929100feb08aa8de584d02f7bcc30ec7d88bc2adc2054d782db57c64 oras
fi
printf '%s\n' "$RUNNER_TEMP/docker-release-bin" >> "$GITHUB_PATH"
