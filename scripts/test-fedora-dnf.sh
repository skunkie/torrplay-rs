#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Run as root in a disposable Fedora 45 Cloud guest.
set -euo pipefail
export LC_ALL=C

fail() {
  echo "Fedora DNF test: $*" >&2
  exit 1
}

stage() {
  printf '\n== %s\n' "$1"
}

[[ $# == 1 ]] || fail "usage: $0 FIXTURE_DIR"
fixtures=$(realpath -e -- "$1")
[[ $EUID == 0 ]] || fail "run as root inside the Fedora guest"
systemd-detect-virt --vm >/dev/null || fail "the test needs a disposable VM"
# shellcheck source=/dev/null
source /etc/os-release
[[ $ID == fedora && $VERSION_ID == 45 ]] || fail "the guest must be Fedora 45"

service=torrplay-service
client=torrplay-client
settings=/etc/torrplay/torrplay.env
desktop_dependencies=(webkit2gtk4.1 xdg-utils gstreamer1-plugins-good
  gstreamer1-plugins-bad-free gstreamer1-plugin-libav)
assert_absent() {
  for package in "$@"; do
    if rpm -q "$package" >/dev/null; then
      fail "$package is unexpectedly installed"
    fi
  done
}

assert_absent "$service" "$client" "${desktop_dependencies[@]}"
[[ ! -e $settings && ! -L $settings ]] || fail "the guest already has startup settings"
(cd "$fixtures" && sha256sum --check SHA256SUMS)
rpmkeys --import "$fixtures/trusted.asc"
rpmkeys --define '_pkgverify_level signature' --checksig \
  "$fixtures/repo/service.rpm" "$fixtures/repo/client.rpm" \
  "$fixtures/upgrade-service.rpm" "$fixtures/upgrade-client.rpm"

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT

dnf_checked() {
  dnf -y --setopt=localpkg_gpgcheck=1 --setopt=pkg_gpgcheck=1 "$@"
}

identify() {
  rpm "$1" --qf '%{EVR} %{ARCH}\n' "$2"
}

assert_installed() {
  local actual expected
  actual=$(identify -q "$1") || fail "cannot query installed package $1"
  expected=$(identify -qp "$2") || fail "cannot query fixture ${2##*/}"
  [[ $actual == "$expected" ]] || fail "$1 does not match ${2##*/}"
}

stage "install the trusted local service RPM without desktop dependencies"
dnf_checked install "$fixtures/repo/service.rpm"
assert_installed "$service" "$fixtures/repo/service.rpm"
assert_absent "$client" "${desktop_dependencies[@]}"
[[ $(systemctl show torrplay.service --property=ActiveState --value) == inactive ]] ||
  fail "installation started the service"

stage "reject the upgrade signed by an untrusted key without changing the installation"
printf '\nTORRPLAY_LISTEN=127.0.0.1:18642\n' >> "$settings"
sha256sum "$settings" > "$work/settings.sha256"
rpm -qa --qf '%{NAME} %{EVR} %{ARCH}\n' | sort > "$work/installed.before"
if dnf_checked --disable-repo='*' upgrade "$fixtures/untrusted/upgrade-service.rpm" > "$work/rejected.log" 2>&1; then
  fail "DNF accepted an upgrade from an untrusted signer"
fi
cat "$work/rejected.log"
grep -Fq 'Signature verification failed' "$work/rejected.log" ||
  fail "DNF did not report a signature failure"
rpm -qa --qf '%{NAME} %{EVR} %{ARCH}\n' | sort > "$work/installed.after"
cmp "$work/installed.before" "$work/installed.after"
rpm --verify --nodeps "$service"
sha256sum --check "$work/settings.sha256"

stage "upgrade successfully with the trusted signature on the same release"
[[ $(identify -qp "$fixtures/upgrade-service.rpm") == "$(identify -qp "$fixtures/untrusted/upgrade-service.rpm")" ]] ||
  fail "the trusted and untrusted upgrade identities differ"
dnf_checked --disable-repo='*' upgrade "$fixtures/upgrade-service.rpm"
assert_installed "$service" "$fixtures/upgrade-service.rpm"
sha256sum --check "$work/settings.sha256"

stage "install the client from a local repository and resolve its matching service"
dnf_checked remove "$service"
assert_absent "$service" "$client" "${desktop_dependencies[@]}"
dnf_checked --repofrompath="torrplay-test,file://$fixtures/repo" \
  --setopt=torrplay-test.pkg_gpgcheck=1 install "$client"
assert_installed "$client" "$fixtures/repo/client.rpm"
assert_installed "$service" "$fixtures/repo/service.rpm"
rpm -q "${desktop_dependencies[@]}"
[[ $(identify -q "$client") == "$(identify -q "$service")" ]] ||
  fail "the client and service have different package versions or architectures"

stage "upgrade the installed client and service together from trusted local RPMs"
dnf_checked --disable-repo='*' upgrade "$fixtures/upgrade-service.rpm" "$fixtures/upgrade-client.rpm"
assert_installed "$service" "$fixtures/upgrade-service.rpm"
assert_installed "$client" "$fixtures/upgrade-client.rpm"
sha256sum --check "$work/settings.sha256"
printf '\nFedora signed DNF transaction checks passed.\n'
