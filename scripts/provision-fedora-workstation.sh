#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

set -euo pipefail

session_tool=()
if [[ ${1:-} == --tools-only ]]; then
  session_tool=(/usr/bin/dbus-update-activation-environment)
else
  dnf -y --setopt=pkg_gpgcheck=1 environment install workstation-product-environment
fi
dnf -y --setopt=pkg_gpgcheck=1 install aria2 desktop-file-utils pipewire-pulseaudio pulseaudio-utils \
  python3-gobject python3-pyatspi wireplumber \
  /usr/bin/{dbus-run-session,gdbus,gtk-launch,WebKitWebDriver} xorg-x11-server-Xvfb "${session_tool[@]}"
