#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

set -euo pipefail

snapshot=https://snapshot.ubuntu.com/ubuntu/20260901T000000Z
version=1.13.3+ds1-2ubuntu0.24.04.3
arch=$(dpkg --print-architecture)
case "$arch" in
    amd64)
        archive=https://archive.ubuntu.com/ubuntu
        sha256=d908a86538f6d4bc49ea9c7423e5fb279a5c8cfc1f9bc7bd505f8bfe25d29be3
        ;;
    arm64)
        archive=https://ports.ubuntu.com/ubuntu-ports
        sha256=4373fe244d71ab543f0c98e1b0119b2201f555da9b5ce92de5689247d04bccf2
        ;;
    *)
        printf 'Unsupported Skopeo architecture: %s\n' "$arch" >&2
        exit 1
        ;;
esac

download=$(mktemp -d)
trap 'rm -r "$download"' EXIT
# Allow APT's unprivileged worker to read the verified local package.
chmod 0755 "$download"
package="skopeo_${version}_${arch}.deb"
package_path=pool/universe/s/skopeo/$package
curl_args=(--fail --silent --show-error --location --retry 3 --retry-max-time 90
    --max-time 60 --output "$download/$package")
# The snapshot retains the same package after removal from the live archive.
if ! curl "${curl_args[@]}" "$archive/$package_path"; then
    curl "${curl_args[@]}" "$snapshot/$package_path"
fi
printf '%s  %s\n' "$sha256" "$download/$package" | sha256sum --check --strict

sudo apt-get -o Acquire::Languages=none update
sudo apt-get install --yes --no-install-recommends --reinstall --allow-downgrades "$download/$package"
[[ $(dpkg-query -W -f='${Version}' skopeo) == "$version" ]]
[[ $(command -v skopeo) == /usr/bin/skopeo ]]
skopeo --version
