#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

set -euo pipefail
export LC_ALL=C

fail() {
  echo "Fedora Workstation package smoke test: $*" >&2
  exit 1
}

[[ $# == 1 ]] || fail "usage: $0 FIXTURE_DIR"
fixtures=$(realpath -e -- "$1")
[[ $EUID == 0 ]] || fail "run as root inside the Fedora guest"
systemd-detect-virt --vm >/dev/null || fail "the test needs a disposable VM"
# shellcheck source=/dev/null
source /etc/os-release
[[ $ID == fedora && $VERSION_ID == 45 && $(uname -m) == aarch64 ]] ||
  fail "the guest must be Fedora 45 ARM64"
[[ $(getenforce) == Enforcing ]] || fail "SELinux must be enforcing"

settings=/etc/torrplay/torrplay.env
unit=torrplay.service
port=18642
if rpm -q torrplay-service >/dev/null || rpm -q torrplay-client >/dev/null ||
    getent passwd torrplay >/dev/null || [[ -e $settings || -L $settings ]]; then
  fail "the guest already has TorrPlay packages, an account, or startup settings"
fi

echo "== wait for Fedora repository access"
deadline=$((SECONDS + 120))
until [[ -n $(ip -4 route show default) ]] &&
    timeout 5 getent ahostsv4 mirrors.fedoraproject.org >/dev/null; do
  if (( SECONDS >= deadline )); then
    ip -brief address
    ip -4 route
    fail "the guest could not reach Fedora repository DNS"
  fi
  sleep 1
done

echo "== install both signed RPMs with SELinux $(getenforce)"
(cd "$fixtures" && sha256sum --check SHA256SUMS)
rpms=("$fixtures/repo/service.rpm" "$fixtures/repo/client.rpm")
rpmkeys --import "$fixtures/trusted.asc"
rpmkeys --define '_pkgverify_level signature' --checksig "${rpms[@]}"
dnf -y --setopt=localpkg_gpgcheck=1 --setopt=pkg_gpgcheck=1 install "${rpms[@]}"
format='%{NAME} %{EVR} %{ARCH}\n'
actual=$(rpm -q --qf "$format" torrplay-service torrplay-client)
expected=$(rpm -qp --qf "$format" "${rpms[@]}")
[[ $actual == "$expected" ]] || fail "the installed RPMs do not match the signed fixtures"
cmp "$settings" /usr/share/torrplay/torrplay.env
getent passwd torrplay >/dev/null || fail "the package did not create the service account"
[[ $(systemctl show "$unit" --property=ActiveState --value) == inactive ]] ||
  fail "installation started the service"
preset=$(systemctl show "$unit" --property=UnitFilePreset --value)
[[ -n $preset && $(systemctl show "$unit" --property=UnitFileState --value) == "$preset" ]] ||
  fail "installation did not apply the service preset"
[[ -s /usr/share/doc/torrplay-client/help/index.html ]] ||
  fail "the installed client package is missing offline Help"
/usr/libexec/torrplay-client/torrplayer --surface-version

echo "== start the installed service and verify its loopback readiness"
trap 'journalctl -u "$unit" --no-pager -n 60 || :' ERR
nmcli networking off
printf '\nTORRPLAY_LISTEN=127.0.0.1:%s\n' "$port" >> "$settings"
systemctl start "$unit"
deadline=$((SECONDS + 90))
until curl -fsS --max-time 3 -o /dev/null "http://127.0.0.1:$port/readyz"; do
  if (( SECONDS >= deadline )); then
    journalctl -u "$unit" --no-pager -n 60 || :
    fail "the installed service did not reach readiness"
  fi
  sleep 1
done
systemctl stop "$unit"
[[ $(getenforce) == Enforcing ]] || fail "SELinux stopped enforcing"
echo "== SELinux remains enforcing"
echo "Fedora Workstation package smoke checks passed."
