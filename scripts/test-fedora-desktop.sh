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
work=$(mktemp -d)
chmod 0755 "$work"
cleanup() {
  local status=$?
  if (( status != 0 )); then
    journalctl -u "$unit" --no-pager -n 80 || :
    tail -n 60 "/home/$user/.local/share/org.torrplay.client/logs/client.log" || :
  fi
  systemctl stop "$unit" || :
  rm -r -- "$work"
}
trap cleanup EXIT

stage() {
  printf '\n== [%ds] %s\n' "$SECONDS" "$1"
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
  mkdir -p "$work/references"/{help/ru,man}
  ln -sf "$help" "$work/references/help/index.html"
  ln -sf "$(dirname "$help")/ru/index.html" "$work/references/help/ru/index.html"
  for page in torrplay.1 torrplay-client.1 torrplay.env.5; do
    ln -sf "/usr/share/man/man${page##*.}/$page.gz" "$work/references/man/$page.gz"
  done
  python3 "$scripts/check-reference.py" --fedora-references "$work/references" --version "$version"
  desktop-file-validate /usr/share/applications/org.torrplay.client{,.help,.player}.desktop
  cmp -s "$scripts/../desktop/icons/torrplayer.png" /usr/share/icons/hicolor/128x128/apps/org.torrplay.client.player.png ||
    fail "the installed player does not use the TorrPlayer icon"
  if ! grep -Fxq 'Icon=org.torrplay.client.help' /usr/share/applications/org.torrplay.client.help.desktop ||
    ! cmp -s "$scripts/../desktop/icons/help.png" /usr/share/icons/hicolor/128x128/apps/org.torrplay.client.help.png; then
    fail "the installed help launcher does not use the open-book icon"
  fi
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
  runuser -u "$user" -- env -u TORRPLAY_LISTEN -u TORRPLAY_SETTINGS_FILE \
    HOME="/home/$user" XDG_RUNTIME_DIR="$work/runtime" XDG_CURRENT_DESKTOP=GNOME \
    GDK_BACKEND=x11 LC_ALL=C.UTF-8 LIBGL_ALWAYS_SOFTWARE=1 \
    dbus-run-session -- xvfb-run --auto-servernum --server-args="-screen 0 1280x800x24 -nolisten tcp" \
    python3 "$scripts/fedora_desktop_smoke.py" "$address" "$mode"
}

stage "install the signed Fedora service and client with their recommended playback packages"
(cd "$fixtures" && sha256sum --check SHA256SUMS)
rpmkeys --import "$fixtures/trusted.asc"
dnf_checked install "$fixtures/repo/service.rpm" "$fixtures/repo/client.rpm"
check_packages "$fixtures/repo/service.rpm" "$fixtures/repo/client.rpm"
rpm -q webkit2gtk4.1 xdg-utils mpv mpv-libs vulkan-loader \
  gstreamer1-plugins-good gstreamer1-plugins-bad-free gstreamer1-plugin-libav
/usr/libexec/torrplay-client/torrplayer --surface-version

stage "install the desktop test tools"
# The Workstation environment supplied OpenH264 for the MP4 fixture.
dnf_checked install aria2 at-spi2-core desktop-file-utils groff-base gstreamer1-plugin-openh264 pipewire-pulseaudio \
  pulseaudio-utils python3-gobject python3-pyatspi wireplumber xorg-x11-xauth \
  /usr/bin/{dbus-run-session,gdbus,gtk-launch,WebKitWebDriver} xorg-x11-server-Xvfb
useradd --create-home --shell /bin/bash "$user"
install -d -m 0700 -o "$user" "$work/runtime"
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

stage "desktop checks complete"
printf '\nFedora desktop playback and offline Help checks passed.\n'
