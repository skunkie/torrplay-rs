#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Run as root in a disposable Fedora 45 Server guest with firewalld-filesystem.
set -euo pipefail
export LC_ALL=C

fail() {
  echo "Fedora service test: $*" >&2
  exit 1
}

[[ $# == 2 ]] || fail "usage: $0 BASE_SERVICE_RPM UPGRADE_SERVICE_RPM"
base=$(realpath "$1")
upgrade=$(realpath "$2")
unit=torrplay.service
settings=/etc/torrplay/torrplay.env
template=/usr/share/torrplay/torrplay.env
manual_unit=/etc/systemd/system/$unit
drop_in=$manual_unit.d/lifecycle-test.conf
data=/var/lib/torrplay
downloads=/srv/torrplay-lifecycle-downloads
address=http://127.0.0.1:18642

[[ $EUID == 0 ]] || fail "run as root inside the Fedora guest"
systemd-detect-virt --vm >/dev/null || fail "the test needs a disposable VM"
# shellcheck source=/dev/null
source /etc/os-release
[[ $ID == fedora && $VERSION_ID == 45 && ${VARIANT_ID:-} == server ]] ||
  fail "the guest must be Fedora 45 Server"
rpm -q firewalld-filesystem >/dev/null || fail "the Server image must provide firewalld-filesystem"
[[ $(getenforce) == Enforcing ]] || fail "SELinux must be enforcing"
systemctl is-active --quiet auditd || fail "auditd must be running"
[[ -r /var/log/audit/audit.log ]] || fail "the SELinux audit log is unavailable"
if rpm -q torrplay-service >/dev/null || getent passwd torrplay >/dev/null; then
  fail "a TorrPlay service or account already exists"
fi
for path in /etc/torrplay "$data" "$downloads" "$manual_unit" "$manual_unit.d"; do
  [[ ! -e "$path" && ! -L "$path" ]] || fail "the guest already has $path"
done
# Keep the packaged service's peer discovery inside the guest.
nmcli networking off

work=$(mktemp -d)
cleanup() {
  local status=$?
  if (( status != 0 )); then
    systemctl status "$unit" --no-pager || :
    journalctl -u "$unit" --no-pager -n 60 || :
  fi
  rm -rf -- "$work"
}
trap cleanup EXIT

property() {
  systemctl show "$unit" --property "$1" --value
}

wait_for() {
  local deadline=$(( SECONDS + 45 ))
  until "$@"; do
    (( SECONDS < deadline )) || return 1
    sleep 1
  done
}

ready() {
  curl -fsS --max-time 2 -o /dev/null "$address/readyz"
}

restarted() {
  local invocation
  invocation=$(property InvocationID)
  [[ -n "$invocation" && "$invocation" != "$1" ]] && ready
}

install_service() {
  # ADR 16 tracks signed DNF transactions separately from these CI fixtures.
  rpm --nosignature -Uvh "$@"
}

assert_installed() {
  local expected
  expected=$(rpm -qp --qf '%{EVR} %{ARCH}' "$1")
  [[ $(rpm -q --qf '%{EVR} %{ARCH}' torrplay-service) == "$expected" ]] ||
    fail "the installed package does not match $expected"
}

assert_stopped() {
  [[ $(property ActiveState) == inactive && $(property MainPID) == 0 ]] ||
    fail "the service should be stopped"
}

assert_enablement() {
  [[ $(property UnitFileState) == "$1" ]] ||
    fail "expected $1 enablement, got $(property UnitFileState)"
}

assert_retained() {
  [[ $(id -u torrplay) == "$service_uid" && $(id -g torrplay) == "$service_gid" ]] ||
    fail "the service account changed"
  [[ $(stat -c '%a %U:%G' "$settings") == '664 root:torrplay' ]] ||
    fail "the edited settings mode or owner changed"
  sha256sum --check --status "$work/settings.sha256" ||
    fail "the edited settings or administrator drop-in changed"
  [[ -f "$data/torrplay.db" && -f "$media_file" ]] || fail "service data is missing"
}

assert_library() {
  curl -fsS --max-time 5 -o /dev/null "$address/api/v1/torrents/$torrent_id" ||
    fail "the fixture torrent disappeared from the library"
}

assert_no_denials() {
  if ausearch -ts boot -m AVC,USER_AVC "$@" > "$work/avc.log" 2>&1; then
    cat "$work/avc.log"
    fail "SELinux recorded denials for the service"
  elif [[ $? != 1 ]] || ! grep -Fxq '<no matches>' "$work/avc.log"; then
    cat "$work/avc.log"
    fail "the SELinux audit check could not read the records"
  fi
}

echo "== first install follows the preset and leaves the service stopped"
install_service "$base"
assert_installed "$base"
assert_stopped
assert_enablement "$(property UnitFilePreset)"
[[ $(stat -c '%a %U:%G' /etc/torrplay) == '755 root:root' ]] ||
  fail "the settings directory has unexpected permissions"
[[ $(stat -c '%a %U:%G' "$settings") == '644 root:root' ]] ||
  fail "the settings file has unexpected permissions"
cmp "$settings" "$template"
cp "$template" "$work/initial-template"
service_uid=$(id -u torrplay)
service_gid=$(id -g torrplay)

echo "== an actual disk write with stock SELinux enforcing"
install -d -o torrplay -g torrplay -m 0750 "$downloads"
restorecon "$downloads"
printf '\nTORRPLAY_LISTEN=127.0.0.1:18642\nTORRPLAY_DOWNLOAD_DIR=%s\n' "$downloads" >> "$settings"
chmod 0664 "$settings"
chgrp torrplay "$settings"
runuser -u nobody -- test -r "$settings" || fail "an ordinary user cannot read the settings"
mkdir -p "$manual_unit.d"
cat > "$drop_in" <<'UNIT'
[Service]
ReadWritePaths=/srv/torrplay-lifecycle-downloads
UNIT
sha256sum "$settings" "$drop_in" > "$work/settings.sha256"
systemctl daemon-reload
systemctl enable --now "$unit"
wait_for ready || fail "the service did not reach the configured port"
[[ $(stat -c '%a %u:%g' "$data") == "750 $service_uid:$service_gid" ]] ||
  fail "the service state directory has unexpected permissions"
pid=$(property MainPID)
[[ $(ps -o euid= -p "$pid") =~ ^[[:space:]]*${service_uid}[[:space:]]*$ ]] ||
  fail "the daemon has the wrong UID"
ps -o label= -p "$pid"

# One file with an invented payload and a loopback-only tracker address.
python3 - "$work/probe.torrent" <<'PY'
import hashlib
import sys
from pathlib import Path

announce = b"http://127.0.0.1:9/announce"
payload = b"Fedora lifecycle fixture"
Path(sys.argv[1]).write_bytes(
    b"d8:announce%d:" % len(announce) + announce
    + b"4:infod6:lengthi%de4:name9:probe.bin12:piece lengthi16384e6:pieces20:" % len(payload)
    + hashlib.sha1(payload).digest() + b"ee"
)
PY
curl -fsS --max-time 15 -F "metainfo=@$work/probe.torrent;type=application/x-bittorrent" \
  -F 'storage_mode=disk' "$address/api/v1/torrents" > "$work/torrent.json"
torrent_id=$(python3 -c 'import json, sys; print(json.load(sys.stdin)["id"])' < "$work/torrent.json")
[[ "$torrent_id" =~ ^trr_[a-z0-9]+$ ]] || fail "invalid fixture torrent ID"
media_file=$downloads/$torrent_id/probe.bin
wait_for test -f "$media_file" || fail "the service could not create its file under $downloads"
[[ $(stat -c '%u:%g' "$media_file") == "$service_uid:$service_gid" ]] ||
  fail "the daemon did not own the created file"
matchpathcon -V /usr/bin/torrplay "$settings" "$data" "$media_file"

echo "== upgrading an active enabled service restarts it and preserves state"
invocation=$(property InvocationID)
install_service "$upgrade"
assert_installed "$upgrade"
[[ -f "$template" ]] || fail "the upgrade removed the packaged settings template"
if cmp -s "$template" "$work/initial-template"; then
  fail "the upgrade fixture did not replace the settings template"
fi
wait_for restarted "$invocation" || fail "the active service was not restarted"
assert_enablement enabled
assert_retained
assert_library

echo "== upgrading a stopped enabled service keeps it stopped"
systemctl stop "$unit"
install_service --oldpackage "$base"
assert_installed "$base"
install_service "$upgrade"
assert_installed "$upgrade"
assert_enablement enabled
assert_stopped
assert_retained

echo "== upgrading a masked service keeps its mask"
install_service --oldpackage "$base"
systemctl disable "$unit"
systemctl mask "$unit"
install_service "$upgrade"
assert_installed "$upgrade"
assert_enablement masked
assert_stopped
assert_retained
systemctl unmask "$unit"

echo "== an active disabled service restarts and stays disabled"
install_service --oldpackage "$base"
systemctl start "$unit"
wait_for ready || fail "the disabled service did not start on request"
assert_enablement disabled
invocation=$(property InvocationID)
install_service "$upgrade"
assert_installed "$upgrade"
wait_for restarted "$invocation" || fail "the active disabled service did not restart"
assert_enablement disabled
assert_retained
assert_library

echo "== removal stops and disables the service and keeps editable state"
systemctl enable "$unit"
rpm -e torrplay-service
assert_stopped
[[ ! -e /usr/lib/systemd/system/$unit && ! -e /usr/bin/torrplay && ! -e $template ]] ||
  fail "removal left package files"
[[ ! -e /etc/systemd/system/multi-user.target.wants/$unit &&
   ! -L /etc/systemd/system/multi-user.target.wants/$unit ]] ||
  fail "removal left the enablement link"
assert_retained

echo "== a hand-installed unit is rejected and preserved"
for exec_start in \
    'ExecStart=/usr/local/bin/torrplay --data-dir /var/lib/torrplay' \
    'ExecStart=/usr/local/bin/torrplay' \
    '  ExecStart = "/usr/local/bin/torrplay"'; do
  printf '[Service]\n%s\n' "$exec_start" > "$work/manual.service"
  cp "$work/manual.service" "$manual_unit"
  if install_service "$upgrade" > "$work/collision.log" 2>&1; then
    fail "installation accepted a shadowing hand-installed unit with $exec_start"
  fi
  grep -F 'shadows the packaged unit' "$work/collision.log"
  cmp "$manual_unit" "$work/manual.service"
  if rpm -q torrplay-service >/dev/null; then
    fail "the rejected RPM was registered"
  fi
  assert_retained
done
rm "$manual_unit"

echo "== reinstall reuses the retained state and applies the preset"
install_service "$upgrade"
assert_installed "$upgrade"
assert_enablement "$(property UnitFilePreset)"
assert_stopped
assert_retained
systemctl start "$unit"
wait_for ready || fail "the reinstalled service did not start at the retained port"
assert_library
systemctl stop "$unit"
assert_stopped
[[ $(getenforce) == Enforcing ]] || fail "SELinux stopped enforcing"
# The executable query also covers worker threads with a different task name.
assert_no_denials -x /usr/bin/torrplay
assert_no_denials -c torrplay
echo "Fedora lifecycle and SELinux checks passed."
