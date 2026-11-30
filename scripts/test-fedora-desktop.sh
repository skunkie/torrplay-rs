#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

set -euo pipefail
export LC_ALL=C

fail() {
  echo "Fedora desktop test: $*" >&2
  exit 1
}

[[ $# == 1 ]] || fail "usage: $0 FIXTURE_DIR"
fixtures=$(realpath -e -- "$1")
scripts=$(dirname -- "$(realpath -- "$0")")
[[ $EUID == 0 ]] || fail "run as root inside the Fedora guest"
systemd-detect-virt --vm >/dev/null || fail "the test needs a disposable VM"
# shellcheck source=/dev/null
source /etc/os-release
[[ $ID == fedora && $VERSION_ID == 45 ]] || fail "the guest must be Fedora 45"
[[ $(getenforce) == Enforcing ]] || fail "SELinux must be enforcing"

user=torrplay-desktop-test
settings=/etc/torrplay/torrplay.env
help=/usr/share/doc/torrplay-client/help/index.html
unit=torrplay.service
port=18642
address=http://127.0.0.1:$port
if rpm -q torrplay-service >/dev/null || rpm -q torrplay-client >/dev/null || getent passwd "$user"; then
  fail "the guest must start with no TorrPlay packages or test user"
fi
[[ ! -e $settings && ! -L $settings ]] || fail "the guest already has startup settings"

if [[ -f $scripts/use-prepared-workstation ]]; then
  # Under emulation, cloud-init can finish its network stage before udev
  # presents the network adapter to NetworkManager.
  printf '\n== wait for Fedora repository access\n'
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
fi

work=$(mktemp -d)
chmod 0755 "$work"
desktop_uid=
cleanup() {
  local status=$?
  if (( status != 0 )); then
    journalctl -u "$unit" --no-pager -n 80 || :
    tail -n 60 "/home/$user/.local/share/org.torrplay.client/logs/client.log" || :
  fi
  if [[ -n $desktop_uid ]]; then
    loginctl disable-linger "$user" || :
    systemctl stop "user@$desktop_uid.service" || :
  fi
  systemctl stop "$unit" || :
  rm -r -- "$work"
}
trap cleanup EXIT

stage() {
  printf '\n== %s\n' "$1"
}

dnf_checked() {
  dnf -y --setopt=localpkg_gpgcheck=1 --setopt=pkg_gpgcheck=1 "$@"
}

check_packages() {
  local actual expected
  actual=$(rpm -q --qf '%{NAME} %{EVR} %{ARCH}\n' torrplay-service torrplay-client | sort)
  expected=$(rpm -qp --qf '%{NAME} %{EVR} %{ARCH}\n' "$1" "$2" | sort)
  [[ $actual == "$expected" ]] || fail "the installed RPMs do not match the requested release"
}

check_references() {
  local version page
  version=$(rpm -q --qf '%{VERSION}-%{RELEASE}' torrplay-client)
  mkdir -p "$work/references"/{help,man}
  ln -sf "$help" "$work/references/help/index.html"
  for page in torrplay.1 torrplay-client.1 torrplay.env.5; do
    ln -sf "/usr/share/man/man${page##*.}/$page.gz" "$work/references/man/$page.gz"
  done
  python3 "$scripts/check-reference.py" --fedora-references "$work/references" --version "$version"
  desktop-file-validate /usr/share/applications/org.torrplay.client{,.help}.desktop
}

check_client() {
  local mode=$1 previous_invocation=${2:-} deadline=$((SECONDS + 90)) invocation
  while :; do
    invocation=$(systemctl show "$unit" --property=InvocationID --value)
    if [[ -n $invocation && $invocation != "$previous_invocation" ]] &&
        curl --silent --fail --max-time 3 "$address/readyz" -o /dev/null; then
      break
    fi
    (( SECONDS < deadline )) || fail "the installed service did not reach $address"
    sleep 1
  done
  runuser -u "$user" -- test -r "$settings" || fail "an ordinary user cannot read the settings"
  if [[ -n $desktop_uid ]]; then
    local desktop_unit="torrplay-ci-desktop@$mode.service" status=0
    runuser -u "$user" -- env XDG_RUNTIME_DIR="/run/user/$desktop_uid" \
      DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$desktop_uid/bus" \
      systemctl --user start "$desktop_unit" || status=$?
    journalctl --no-pager --output=cat "_UID=$desktop_uid" "_SYSTEMD_USER_UNIT=$desktop_unit"
    if (( status != 0 )); then
      journalctl --no-pager --lines=30 --unit "user@$desktop_uid.service"
    fi
    return "$status"
  else
    runuser -u "$user" -- env -u TORRPLAY_LISTEN -u TORRPLAY_SETTINGS_FILE \
      HOME="/home/$user" XDG_RUNTIME_DIR="$work/runtime" XDG_CURRENT_DESKTOP=GNOME \
      GDK_BACKEND=x11 LC_ALL=C.UTF-8 LIBGL_ALWAYS_SOFTWARE=1 \
      dbus-run-session -- xvfb-run --auto-servernum --server-args="-screen 0 1280x800x24 -nolisten tcp" \
      python3 "$scripts/fedora_desktop_smoke.py" "$address" "$mode"
  fi
}

stage "install the signed Fedora service and client with their recommended playback packages"
(cd "$fixtures" && sha256sum --check SHA256SUMS)
rpmkeys --import "$fixtures/trusted.asc"
dnf_checked install "$fixtures/repo/service.rpm" "$fixtures/repo/client.rpm"
check_packages "$fixtures/repo/service.rpm" "$fixtures/repo/client.rpm"
rpm -q webkit2gtk4.1 xdg-utils gstreamer1-plugins-good gstreamer1-plugins-bad-free gstreamer1-plugin-libav

if [[ -f $scripts/use-release-workstation ]]; then
  stage "install only the test tools on the official Fedora Workstation image"
  df -h /
  bash "$scripts/provision-fedora-workstation.sh" --tools-only
elif [[ -f $scripts/use-prepared-workstation ]]; then
  stage "verify the prepared Fedora Workstation image"
  [[ -f /var/lib/torrplay-ci/workstation-prepared ]] || fail "the Workstation image was not provisioned"
else
  stage "provision the Fedora Workstation environment and the desktop test tools"
  bash "$scripts/provision-fedora-workstation.sh"
fi
useradd --create-home --shell /bin/bash "$user"
if [[ -f $scripts/use-release-workstation ]]; then
  # Use Fedora's user session bus so it can activate AT-SPI in the login context.
  mkdir -p /etc/systemd/user
  cat > /etc/systemd/user/torrplay-ci-desktop@.service <<UNIT
[Unit]
Requires=dbus.socket
After=dbus.socket

[Service]
Type=oneshot
TimeoutStartSec=12min
Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=%t/bus XDG_CURRENT_DESKTOP=GNOME GDK_BACKEND=x11 LC_ALL=C.UTF-8 LIBGL_ALWAYS_SOFTWARE=1 GST_DEBUG=2
UnsetEnvironment=TORRPLAY_LISTEN TORRPLAY_SETTINGS_FILE
ExecStart=/usr/bin/xvfb-run --auto-servernum "--server-args=-screen 0 1280x800x24 -nolisten tcp" /usr/bin/bash -c "/usr/bin/dbus-update-activation-environment --systemd DISPLAY XAUTHORITY && exec /usr/bin/python3 $scripts/fedora_desktop_smoke.py $address %i"
UNIT
  # The smoke test owns the PipeWire processes and their sockets.
  user_units="/home/$user/.config/systemd/user"
  install -d -m 0700 -o "$user" "/home/$user/.config" "/home/$user/.config/systemd" "$user_units"
  for audio_unit in pipewire.socket pipewire.service pipewire-pulse.socket pipewire-pulse.service wireplumber.service; do
    ln -s /dev/null "$user_units/$audio_unit"
  done
  restorecon -R "/home/$user/.config"
  desktop_uid=$(id -u "$user")
  loginctl enable-linger "$user"
  systemctl start "user@$desktop_uid.service"
else
  install -d -m 0700 -o "$user" "$work/runtime"
fi
check_references

stage "play local media and open Help through both desktop entry points while offline"
nmcli networking off
printf '\nTORRPLAY_LISTEN=127.0.0.1:%s\n' "$port" >> "$settings"
sha256sum "$settings" > "$work/settings.sha256"
systemctl start "$unit"
check_client desktop

stage "read the retained nondefault port after a signed client and service upgrade"
invocation=$(systemctl show "$unit" --property=InvocationID --value)
dnf_checked --disable-repo='*' upgrade "$fixtures/upgrade-service.rpm" "$fixtures/upgrade-client.rpm"
check_packages "$fixtures/upgrade-service.rpm" "$fixtures/upgrade-client.rpm"
sha256sum --check "$work/settings.sha256"
check_references
check_client connection "$invocation"

stage "read the retained nondefault port after removal and signed reinstall"
dnf_checked --disable-repo='*' --setopt=clean_requirements_on_remove=0 remove torrplay-client torrplay-service
if rpm -q torrplay-service >/dev/null || rpm -q torrplay-client >/dev/null; then
  fail "removal left a TorrPlay package installed"
fi
dnf_checked --disable-repo='*' install "$fixtures/upgrade-service.rpm" "$fixtures/upgrade-client.rpm"
check_packages "$fixtures/upgrade-service.rpm" "$fixtures/upgrade-client.rpm"
sha256sum --check "$work/settings.sha256"
systemctl start "$unit"
check_references
check_client connection
systemctl stop "$unit"

printf '\nFedora desktop playback and offline Help checks passed.\n'
