#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

set -euo pipefail
umask 077

if [[ $# != 5 ]]; then
  echo "usage: $0 OUTPUT BASE_SERVICE_RPM BASE_CLIENT_RPM UPGRADE_SERVICE_RPM UPGRADE_CLIENT_RPM" >&2
  exit 2
fi
output=$(realpath -m -- "$1")
mkdir -p -- "$(dirname -- "$output")"
work=$(mktemp -d)
export GNUPGHOME=$work/gnupg
mkdir "$GNUPGHOME"
cleanup() {
  gpgconf --kill gpg-agent || :
  rm -rf -- "$work"
}
trap cleanup EXIT

# Keep the private keys and the verification keyring outside the artifact.
gpg --batch --pinentry-mode loopback --passphrase '' \
  --quick-generate-key 'TorrPlay DNF trusted fixture' rsa3072 sign 8d
gpg --batch --pinentry-mode loopback --passphrase '' \
  --quick-generate-key 'TorrPlay DNF untrusted fixture' rsa3072 sign 8d
fingerprint() {
  gpg --batch --with-colons --list-keys "$1" | awk -F: '$1 == "fpr" { print $10 }'
}
trusted=$(fingerprint 'TorrPlay DNF trusted fixture')
untrusted=$(fingerprint 'TorrPlay DNF untrusted fixture')
[[ -n $trusted && -n $untrusted && $trusted != "$untrusted" ]]

mkdir -- "$output"
mkdir "$output/repo" "$output/untrusted" "$work/rpmdb"
cp -- "$2" "$output/repo/service.rpm"
cp -- "$3" "$output/repo/client.rpm"
cp -- "$4" "$output/upgrade-service.rpm"
cp -- "$5" "$output/upgrade-client.rpm"
cp -- "$4" "$output/untrusted/upgrade-service.rpm"
rpmsign --define '_openpgp_sign gpg' --addsign --key-id "$trusted" \
  "$output/repo/"*.rpm "$output/"upgrade-*.rpm
rpmsign --define '_openpgp_sign gpg' --addsign --key-id "$untrusted" \
  "$output/untrusted/upgrade-service.rpm"
gpg --batch --armor --export "$trusted" > "$output/trusted.asc"
gpg --batch --armor --export "$untrusted" > "$work/untrusted.asc"

verify() {
  rpmkeys --dbpath "$work/rpmdb" --define '_pkgverify_level signature' --checksig "$@"
}
rpmkeys --dbpath "$work/rpmdb" --import "$output/trusted.asc"
verify "$output/repo/"*.rpm "$output/"upgrade-*.rpm
if verify "$output/untrusted/upgrade-service.rpm"; then
  echo "the trusted fixture keyring accepted the untrusted upgrade" >&2
  exit 1
fi
rpmkeys --dbpath "$work/rpmdb" --import "$work/untrusted.asc"
verify "$output/untrusted/upgrade-service.rpm"

createrepo_c --no-database "$output/repo"
(
  cd "$output"
  sha256sum trusted.asc upgrade-*.rpm untrusted/*.rpm repo/*.rpm repo/repodata/* > SHA256SUMS
  sha256sum --check SHA256SUMS
)
