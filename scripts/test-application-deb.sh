#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Installs the application's Linux package with apt and checks what it
# installs, then removes it. It changes the system it runs on, so CI runs it on
# a disposable runner, which then runs the desktop smoke test against the
# installed application before this script removes it. It needs passwordless
# sudo and FFmpeg to generate a playback fixture. With `--keep`, it leaves
# the package installed for the smoke test.
#
#   scripts/test-application-deb.sh target/debian/torrplay.deb
#   scripts/test-application-deb.sh --keep target/debian/torrplay.deb
#   scripts/test-application-deb.sh --remove

set -euo pipefail

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

remove_package() {
  local path
  local -a entries
  mapfile -t entries < <(dpkg-query --listfiles torrplay | grep '^/usr/share/applications/.*\.desktop$')
  [[ ${#entries[@]} -gt 0 ]] || fail "no desktop entries found before removal"
  echo "== removal"
  sudo DEBIAN_FRONTEND=noninteractive apt-get purge --yes torrplay
  for path in /usr/bin/torrplay-desktop /usr/bin/torrplay /usr/bin/torrplayer /usr/bin/torrplay-mpv-surface \
    "${entries[@]}" /usr/share/icons/hicolor/128x128/apps/org.torrplay.desktop.{help,player}.png /usr/share/doc/torrplay; do
    [[ ! -e $path ]] || fail "removing the package left $path"
  done

  echo "all package tests passed"
}

if [[ $# == 1 && $1 == --remove ]]; then
  remove_package
  exit 0
fi

keep=
if [[ $# -eq 2 && $1 == --keep ]]; then
  keep=1
  shift
fi
if [[ $# -ne 1 ]]; then
  echo "usage: $0 [--keep] DEB | --remove" >&2
  exit 2
fi
package=$(realpath "$1")

field() {
  dpkg-deb --field "$package" "$1"
}

echo "== the package"
[[ "$(field Package)" == torrplay ]] || fail "the package is named $(field Package)"
[[ "$(field Conflicts)" == *torrplay-service* ]] ||
  fail "the package does not conflict with the service edition's"
[[ "$(field Depends)" == *"mpv (>= 0.37.0)"* ]] ||
  fail "the package must depend on mpv"
[[ "$(field Depends)" == *libmpv2* ]] || fail "the package must depend on libmpv2"
[[ "$(field Depends)" == *xdg-utils* ]] ||
  fail "the package needs xdg-open from xdg-utils for browser recovery"
if dpkg-deb --fsys-tarfile "$package" | tar -tf - | grep -E '(^|/)usr/bin/mpv$'; then
  fail "the package includes a copy of mpv"
fi

echo "== install"
command -v ffmpeg >/dev/null || fail "FFmpeg is required to generate the playback fixture"
sudo DEBIAN_FRONTEND=noninteractive apt-get install --yes "$package"
for path in /usr/bin/torrplay-desktop /usr/bin/torrplay /usr/bin/torrplayer /usr/bin/torrplay-mpv-surface \
  /usr/share/man/man1/torrplay.1.gz /usr/share/doc/torrplay/copyright \
  /usr/share/doc/torrplay/THIRD-PARTY-NOTICES.txt; do
  [[ -e $path ]] || fail "the package installed no $path"
done
cmp -s /usr/share/doc/torrplay/copyright "$(dirname "$0")/../LICENSES/MIT.txt" ||
  fail "the package's copyright file is not TorrPlay's license"
grep -q '^GNU Lesser General Public License, version 2.1$' \
  /usr/share/doc/torrplay/THIRD-PARTY-NOTICES.txt ||
  fail "the third-party notices lack FFmpeg's license"
version=$(dpkg-query --showformat='${Version}' --show torrplay)
version=${version%-*}
python3 "$(dirname "$0")/check-reference.py" \
  --linux-application-help /usr/share/doc/torrplay/help/index.html --version "$version"
[[ "$(/usr/bin/torrplay-desktop --version)" == "torrplay-desktop $version" ]] ||
  fail "/usr/bin/torrplay-desktop is not this version's"
[[ "$(/usr/bin/torrplay --version)" == "torrplay $version" ]] ||
  fail "/usr/bin/torrplay is not this version's"
mpv_version=$(/usr/bin/torrplayer --mpv-version)
[[ $mpv_version == mpv\ * ]] || fail "TorrPlayer cannot run the system mpv"
surface_version=$(/usr/bin/torrplayer --surface-version)
[[ $surface_version == "libmpv client API "* ]] || fail "TorrPlayer cannot load the system libmpv"
python3 "$(dirname "$0")/check-mpv-surface.py" /usr/bin/torrplay-mpv-surface

help_entry=/usr/share/applications/org.torrplay.desktop.help.desktop
help_icon=/usr/share/icons/hicolor/128x128/apps/org.torrplay.desktop.help.png
player_entry=/usr/share/applications/org.torrplay.desktop.player.desktop
player_icon=/usr/share/icons/hicolor/128x128/apps/org.torrplay.desktop.player.png
entry=$(dpkg-query --listfiles torrplay | grep '^/usr/share/applications/.*\.desktop$' | grep -Fxv -e "$help_entry" -e "$player_entry") ||
  fail "the package installed no desktop entry"
if command -v desktop-file-validate >/dev/null; then
  desktop-file-validate "$entry" "$help_entry" "$player_entry"
fi
grep -q '^Exec=torrplay-desktop %U$' "$entry" ||
  fail "the desktop entry does not pass files and links on"
grep -Fxq 'StartupWMClass=org.torrplay.desktop' "$entry" ||
  fail "the desktop entry does not match the standalone window class"
grep -q '^MimeType=.*x-scheme-handler/magnet;' "$entry" ||
  fail "the desktop entry does not open magnet links"
cmp -s "$help_entry" "$(dirname "$0")/../packaging/linux/org.torrplay.desktop.help.desktop" ||
  fail "the package did not install the Help desktop entry"
cmp -s "$help_icon" "$(dirname "$0")/../desktop/icons/help.png" ||
  fail "the package did not install the Help icon"
cmp -s "$player_entry" "$(dirname "$0")/../packaging/linux/org.torrplay.desktop.player.desktop" ||
  fail "the package did not install the TorrPlayer desktop entry"
cmp -s "$player_icon" "$(dirname "$0")/../desktop/icons/torrplayer.png" ||
  fail "the package did not install the TorrPlayer icon"

if [[ -n $keep ]]; then
  echo "the package is installed"
  exit 0
fi

remove_package
