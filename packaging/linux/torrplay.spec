# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Package the release builds and references staged by build-fedora-rpms.py.
%global debug_package %{nil}
# The HTML under /usr/share/doc is a runtime input to both Help entry points.
# Keep implicit documentation tagging for man pages only.
%global __docdir_path %{_mandir}

Name:           torrplay
Version:        %{torrplay_version}
Release:        %{torrplay_release}
Summary:        TorrPlay service edition
License:        MIT
URL:            https://github.com/skunkie/torrplay-rs
ExclusiveArch:  x86_64 aarch64
BuildRequires:  desktop-file-utils
BuildRequires:  systemd-rpm-macros

Source0:        torrplay
Source1:        torrplay-client
Source2:        torrplay.service
Source3:        torrplay.sysusers
Source4:        torrplay.env
Source5:        torrplay.firewalld.xml
Source6:        torrplay.1.gz
Source7:        torrplay.env.5.gz
Source8:        torrplay-client.1.gz
Source9:        org.torrplay.client.desktop
Source10:       org.torrplay.client.help.desktop
Source11:       icon.png
Source12:       index.html
Source13:       MIT.txt
Source14:       THIRD-PARTY-NOTICES.txt
Source15:       help-ru.html
Source16:       help.png
Source17:       torrplayer
Source18:       torrplay-mpv-surface
Source19:       torrplay-client-THIRD-PARTY-NOTICES.txt
Source20:       org.torrplay.client.player.desktop
Source21:       torrplayer.png

%description
TorrPlay streams torrents to browsers, players, and televisions.

%package -n torrplay-service
Summary:        TorrPlay system service
# Includes the Rust dependencies and the web client with its bundled assets.
License:        MIT AND Apache-2.0 AND BSD-2-Clause AND BSD-3-Clause AND CC0-1.0 AND ISC AND LGPL-2.1-or-later AND MPL-2.0 AND OFL-1.1 AND Unicode-3.0 AND Zlib
Requires:       firewalld-filesystem
Requires:       systemd >= 254
Requires(pre):  grep
Requires(post): coreutils
%{?systemd_requires}
Conflicts:      torrplay

%description -n torrplay-service
Runs the TorrPlay API, web client, and media integrations as a system service.
The service can run on a headless system without the desktop client.

%package -n torrplay-client
Summary:        Desktop client for the TorrPlay service
License:        MIT AND 0BSD AND Apache-2.0 AND BSD-2-Clause AND BSD-3-Clause AND CC0-1.0 AND ISC AND MPL-2.0 AND Unicode-3.0 AND Zlib
Requires:       torrplay-service%{?_isa} = %{version}-%{release}
Requires:       webkit2gtk4.1
Requires:       xdg-utils
Requires:       mpv >= 0.37.0
Requires:       mpv-libs
Requires:       vulkan-loader
Recommends:     gstreamer1-plugins-good
Recommends:     gstreamer1-plugins-bad-free
Recommends:     gstreamer1-plugin-libav

%description -n torrplay-client
Opens the local TorrPlay service in a desktop window and includes offline help
and TorrPlayer. The desktop client can also launch an installed player.

%install
install -Dpm0755 "%{SOURCE0}" "%{buildroot}%{_bindir}/torrplay"
install -Dpm0755 "%{SOURCE1}" "%{buildroot}%{_bindir}/torrplay-client"
install -Dpm0755 "%{SOURCE17}" "%{buildroot}%{_libexecdir}/torrplay-client/torrplayer"
install -Dpm0755 "%{SOURCE18}" "%{buildroot}%{_libexecdir}/torrplay-client/torrplay-mpv-surface"
install -Dpm0644 "%{SOURCE2}" "%{buildroot}%{_unitdir}/torrplay.service"
install -Dpm0644 "%{SOURCE3}" "%{buildroot}%{_sysusersdir}/torrplay.conf"
install -Dpm0644 "%{SOURCE4}" "%{buildroot}%{_datadir}/torrplay/torrplay.env"
install -Dpm0644 "%{SOURCE5}" "%{buildroot}%{_prefix}/lib/firewalld/services/torrplay.xml"
install -Dpm0644 "%{SOURCE6}" "%{buildroot}%{_mandir}/man1/torrplay.1.gz"
install -Dpm0644 "%{SOURCE7}" "%{buildroot}%{_mandir}/man5/torrplay.env.5.gz"
install -Dpm0644 "%{SOURCE8}" "%{buildroot}%{_mandir}/man1/torrplay-client.1.gz"
install -Dpm0644 "%{SOURCE9}" "%{buildroot}%{_datadir}/applications/org.torrplay.client.desktop"
install -Dpm0644 "%{SOURCE10}" "%{buildroot}%{_datadir}/applications/org.torrplay.client.help.desktop"
install -Dpm0644 "%{SOURCE20}" "%{buildroot}%{_datadir}/applications/org.torrplay.client.player.desktop"
install -Dpm0644 "%{SOURCE21}" "%{buildroot}%{_datadir}/icons/hicolor/128x128/apps/org.torrplay.client.player.png"
install -Dpm0644 "%{SOURCE11}" "%{buildroot}%{_datadir}/icons/hicolor/512x512/apps/org.torrplay.client.png"
install -Dpm0644 "%{SOURCE16}" "%{buildroot}%{_datadir}/icons/hicolor/128x128/apps/org.torrplay.client.help.png"
install -Dpm0644 "%{SOURCE12}" "%{buildroot}%{_docdir}/torrplay-client/help/index.html"
install -Dpm0644 "%{SOURCE15}" "%{buildroot}%{_docdir}/torrplay-client/help/ru/index.html"
for package in torrplay-service torrplay-client; do
    install -Dpm0644 "%{SOURCE13}" "%{buildroot}%{_licensedir}/$package/MIT.txt"
done
install -Dpm0644 "%{SOURCE14}" "%{buildroot}%{_licensedir}/torrplay-service/THIRD-PARTY-NOTICES.txt"
install -Dpm0644 "%{SOURCE19}" "%{buildroot}%{_licensedir}/torrplay-client/THIRD-PARTY-NOTICES.txt"

%check
desktop-file-validate "%{buildroot}%{_datadir}"/applications/org.torrplay.client*.desktop

%pre -n torrplay-service
unit=%{_sysconfdir}/systemd/system/torrplay.service
if [ -f "$unit" ] && grep -Eq \
    "^[[:space:]]*ExecStart[[:space:]]*=[[:space:]]*[-+!:@|]*(/usr/local/bin/torrplay|\"/usr/local/bin/torrplay\"|'/usr/local/bin/torrplay')([[:space:]]|$)" "$unit"; then
    printf '%s\n' "torrplay-service: $unit shadows the packaged unit." \
        "Stop and move the hand-installed unit aside. Keep /etc/torrplay and the systemd drop-ins." \
        "See %{url}/blob/main/docs/development.md#migrating-a-hand-installation-to-the-fedora-rpm" >&2
    exit 1
fi

%post -n torrplay-service
settings=%{_sysconfdir}/torrplay/torrplay.env
if [ ! -e "$settings" ] && [ ! -L "$settings" ]; then
    umask 022
    mkdir -p "%{_sysconfdir}/torrplay" || exit 1
    temporary=$(mktemp "%{_sysconfdir}/torrplay/.torrplay.env.XXXXXX") || exit 1
    trap 'rm -f "$temporary"' EXIT
    install -m 0644 "%{_datadir}/torrplay/torrplay.env" "$temporary" || exit 1
    # Retain any file an administrator created after the initial check.
    ln -T "$temporary" "$settings" || [ -e "$settings" ] || [ -L "$settings" ] || exit 1
    rm -f "$temporary"
    trap - EXIT
fi
%systemd_post torrplay.service

%preun -n torrplay-service
%systemd_preun torrplay.service

%postun -n torrplay-service
%systemd_postun_with_restart torrplay.service

%files -n torrplay-service
%dir %{_licensedir}/torrplay-service
%license %{_licensedir}/torrplay-service/MIT.txt
%license %{_licensedir}/torrplay-service/THIRD-PARTY-NOTICES.txt
%{_bindir}/torrplay
%{_unitdir}/torrplay.service
%{_sysusersdir}/torrplay.conf
%dir %{_datadir}/torrplay
%{_datadir}/torrplay/torrplay.env
%{_prefix}/lib/firewalld/services/torrplay.xml
%{_mandir}/man1/torrplay.1*
%{_mandir}/man5/torrplay.env.5*

%files -n torrplay-client
%dir %{_licensedir}/torrplay-client
%license %{_licensedir}/torrplay-client/MIT.txt
%license %{_licensedir}/torrplay-client/THIRD-PARTY-NOTICES.txt
%{_bindir}/torrplay-client
%dir %{_libexecdir}/torrplay-client
%{_libexecdir}/torrplay-client/torrplayer
%{_libexecdir}/torrplay-client/torrplay-mpv-surface
%{_datadir}/applications/org.torrplay.client.desktop
%{_datadir}/applications/org.torrplay.client.help.desktop
%{_datadir}/applications/org.torrplay.client.player.desktop
%{_datadir}/icons/hicolor/128x128/apps/org.torrplay.client.player.png
%{_datadir}/icons/hicolor/512x512/apps/org.torrplay.client.png
%{_datadir}/icons/hicolor/128x128/apps/org.torrplay.client.help.png
%{_mandir}/man1/torrplay-client.1*
%dir %{_docdir}/torrplay-client
%dir %{_docdir}/torrplay-client/help
# The client opens this file at runtime, including on installs that omit docs.
%{_docdir}/torrplay-client/help/index.html
%dir %{_docdir}/torrplay-client/help/ru
%{_docdir}/torrplay-client/help/ru/index.html
