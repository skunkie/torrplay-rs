#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Builds the application's Linux packages, as ADR 13 decides: one run of the
# Tauri bundler packages torrplay-desktop with `torrplay` beside it and its
# desktop entry, from desktop/tauri.conf.json with
# desktop/tauri.bundle.conf.json merged over it, into the .deb `torrplay`,
# with its manual page, and an AppImage. Both include offline help. Run it
# from the repository root on x86_64 or aarch64 once the web client is built
# (`pnpm build` in client), with the Tauri CLI, Python 3.11 or later,
# Pandoc 3.12.1, patchelf,
# cargo-about, mpv, libmpv-dev, and GStreamer's plugins installed. APT needs the
# distribution's source indexes for the installed mpv. DEB and APPIMAGE
# are the packages to write. Pass TORRPLAY to use a prebuilt release service
# executable for the same target, with the default features and web bundle.
# Otherwise the script builds it. Pass TORRPLAYER_DIR after TORRPLAY to reuse
# the prebuilt player and renderer for the same target. Without that directory,
# the script builds both. Set TORRPLAY_NOTICES_FILE to package a prebuilt
# third-party notice for this target.
#
#   scripts/build-application-linux.sh target/debian/torrplay.deb target/appimage/torrplay.AppImage

set -euo pipefail

if [[ $# -lt 2 || $# -gt 4 ]]; then
  echo "usage: $0 DEB APPIMAGE [TORRPLAY [TORRPLAYER_DIR]]" >&2
  exit 2
fi
out=$1
appimage_out=$2
if [[ $# -ge 3 && ! ( -f $3 && -x $3 ) ]]; then
  echo "not an executable service binary: $3" >&2
  exit 1
fi
if [[ $# -eq 4 ]]; then
  if [[ ! -d $4 || ! -f $4/torrplayer || ! -f $4/torrplay-mpv-surface ]]; then
    echo "expected torrplayer and torrplay-mpv-surface in: $4" >&2
    exit 1
  fi
fi
torrplay_binary=${3:-target/release/torrplay}
mpv_source_out="${appimage_out%.AppImage}.mpv-source.tar"
arch=$(uname -m)
target=$(rustc -vV | sed -n 's/^host: //p')
[[ -f client/dist/index.html ]] || {
  echo "the web client is not built: run pnpm build in client" >&2
  exit 1
}
mpv_version=$(dpkg-query -W -f='${Version}' mpv) || {
  echo "install the distribution's mpv before building the application packages" >&2
  exit 1
}
dpkg --compare-versions "$mpv_version" ge 0.37.0 || {
  echo "mpv 0.37.0 or newer is required, found $mpv_version" >&2
  exit 1
}

scripts/build-man-pages.sh target/man >/dev/null
help_directory=target/reference/linux-application
python3 scripts/build-reference.py html --platform linux --edition application "$help_directory"
python3 scripts/check-reference.py --linux-application-help "$help_directory/help/index.html"
# TorrPlay's license and the third-party notices, which the packages install
# beside it.
notices_file=target/notices/THIRD-PARTY-NOTICES.txt
if [[ -n "${TORRPLAY_NOTICES_FILE:-}" ]]; then
  if [[ ! -f $notices_file || ! $TORRPLAY_NOTICES_FILE -ef $notices_file ]]; then
    mkdir -p target/notices
    cp -- "$TORRPLAY_NOTICES_FILE" "$notices_file"
  fi
else
  python3 scripts/build-notices.py "$notices_file" \
    --torrplayer-target "$target" >/dev/null
fi

# The bundler takes an extra executable named for the target, from beside the
# configuration, and installs it without that suffix.
if [[ $# -eq 2 ]]; then
  cargo build --release --locked -p torrplay --target-dir target
fi
if [[ $# -eq 4 ]]; then
  install -Dm755 "$4/torrplayer" "desktop/binaries/torrplayer-$target"
  install -Dm755 "$4/torrplay-mpv-surface" "desktop/binaries/torrplay-mpv-surface-$target"
else
  bash scripts/build-torrplayer-linux.sh desktop/binaries "-$target"
fi
sidecar="desktop/binaries/torrplay-$target"
if [[ ! $torrplay_binary -ef $sidecar ]]; then
  cp -- "$torrplay_binary" "$sidecar"
fi

# The bundler downloads the AppImage's tools into its cache unless they are
# there already, without checking them, and the AppImage plugin from a
# release that changes; appimagetool, inside that plugin, downloads the
# AppImage runtime the same way unless it is given one. So a fresh cache gets
# copies of pinned releases, each checked first: against the SHA-256 GitHub
# publishes, or, for the plugin's tagged release, which has none, against the
# one recorded here when it was pinned.
declare -A tool_sha256=(
  [AppRun-x86_64]=f30140a43a0a59e46db21bdefdf749b9e9f2c6946e92afabbacf98b8ae73fb4f
  [AppRun-aarch64]=072f17c0895a85c490282fe5395c5007e5fc75da727e553b3b8fb680feb11578
  [linuxdeploy-x86_64]=36a2d7e274d12e1050d0e9ecfe11d339ed54720b2bec464c286d53f8b07f5c62
  [linuxdeploy-aarch64]=556ab80baa98e600aa80f0dcedfb70bca0e1ce7e9f147fb345be3fcc3e91b2b1
  [plugin-x86_64]=992d502a248e14ab185448ddf6f6e7d25558cb84d4623c354c3af350c25fccb3
  [plugin-aarch64]=83c292149274965a865dcd44c135cfca8ba28c6b7de3eb628d4b8b5f248af17c
  [runtime-x86_64]=2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d
  [runtime-aarch64]=00cbdfcf917cc6c0ff6d3347d59e0ca1f7f45a6df1a428a0d6d8a78664d87444
)
[[ -v tool_sha256[AppRun-$arch] ]] || {
  echo "no AppImage tools are pinned for $arch" >&2
  exit 1
}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
tools="$work/cache/tauri"
mkdir -p "$tools"

# Use the signed APT archive for the exact source of the distro binary.
mpv_source=$(dpkg-query -W -f='${source:Package}=${source:Version}' mpv)
mkdir "$work/mpv-source"
(cd "$work/mpv-source" && apt-get source --download-only "$mpv_source")
compgen -G "$work/mpv-source/mpv_*.dsc" >/dev/null
tar -cf "$work/mpv-source.tar" -C "$work/mpv-source" .

# Linux-only additions to the shared packaging overlay. linuxdeploy scans
# usr/bin and includes any libraries its executables need.
cat >"$work/linux.json" <<'EOF'
{
  "bundle": {
    "externalBin": ["binaries/torrplay", "binaries/torrplayer", "binaries/torrplay-mpv-surface"],
    "linux": {
      "appimage": { "files": { "/usr/bin/mpv": "/usr/bin/mpv" } }
    }
  }
}
EOF

# Downloads URL to the file PATH, made executable, once it matches the
# SHA-256 pinned for KEY.
fetch() {
  local key=$1 url=$2 path=$3
  curl -fsSL --retry 3 --retry-all-errors -o "$path" "$url"
  echo "${tool_sha256[$key]}  $path" | sha256sum --check --strict --quiet
  chmod +x "$path"
}
releases=https://github.com/tauri-apps/binary-releases/releases/download
fetch "AppRun-$arch" "$releases/apprun-old/AppRun-$arch" "$tools/AppRun-$arch"
# The commit is the one the bundler names its linuxdeploy after.
fetch "linuxdeploy-$arch" "$releases/linuxdeploy-07333c6/linuxdeploy-$arch.AppImage" \
  "$tools/linuxdeploy-07333c6-$arch.AppImage"
fetch "plugin-$arch" \
  "https://github.com/linuxdeploy/linuxdeploy-plugin-appimage/releases/download/1-alpha-20250213-1/linuxdeploy-plugin-appimage-$arch.AppImage" \
  "$work/pinned-appimage-plugin.AppImage"
# linuxdeploy invokes its output plugin after selecting the main desktop entry
# and copying the native files. Add the companion entries and native notices then.
cat >"$tools/linuxdeploy-plugin-appimage.AppImage" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
args=("$@")
prepare_appdir() {
  local appdir=$1
  install -Dm644 "$TORRPLAY_APPIMAGE_ROOT/packaging/linux/org.torrplay.desktop.help.desktop" \
    "$appdir/usr/share/applications/org.torrplay.desktop.help.desktop"
  install -Dm644 "$TORRPLAY_APPIMAGE_ROOT/desktop/icons/help.png" \
    "$appdir/usr/share/icons/hicolor/128x128/apps/org.torrplay.desktop.help.png"
  install -Dm644 "$TORRPLAY_APPIMAGE_ROOT/packaging/linux/org.torrplay.desktop.player.desktop" \
    "$appdir/usr/share/applications/org.torrplay.desktop.player.desktop"
  install -Dm644 "$TORRPLAY_APPIMAGE_ROOT/desktop/icons/torrplayer.png" \
    "$appdir/usr/share/icons/hicolor/128x128/apps/org.torrplay.desktop.player.png"
  python3 "$TORRPLAY_APPIMAGE_NOTICES" "$appdir"
}
while (( $# )); do
  case "$1" in
    --appdir)
      prepare_appdir "$2"
      break
      ;;
    --appdir=*)
      prepare_appdir "${1#--appdir=}"
      break
      ;;
  esac
  shift
done
exec "$TORRPLAY_APPIMAGE_PLUGIN" "${args[@]}"
EOF
chmod +x "$tools/linuxdeploy-plugin-appimage.AppImage"
fetch "runtime-$arch" \
  "https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-$arch" \
  "$work/runtime"

bundles=desktop/target/release/bundle
rm -rf "$bundles/deb" "$bundles/appimage"
# The AppImage brings the GStreamer plugins installed here, through which
# WebKitGTK plays media, so the plugin sets the .deb recommends must be
# installed: the bad set holds the MPEG transport stream demuxer. The bundler
# takes them from a directory, so it gets one linking to all of them but those
# packaging/linux/appimage-gstreamer-excluded names, which playback never
# uses, and bundles only the libraries the rest need.
host_plugins="/usr/lib/$arch-linux-gnu/gstreamer-1.0"
[[ -d $host_plugins ]] || {
  echo "GStreamer's plugins are not installed in $host_plugins" >&2
  exit 1
}
declare -A excluded=()
while read -r plugin; do
  [[ -z $plugin || $plugin == '#'* ]] || excluded[$plugin]=1
done <packaging/linux/appimage-gstreamer-excluded
mkdir "$work/gstreamer"
for plugin in "$host_plugins"/*.so; do
  [[ -v excluded[$(basename "$plugin")] ]] || ln -s "$plugin" "$work/gstreamer/"
done
# linuxdeploy and its plugin unpack themselves into TMPDIR, where they leave
# the unpacked copies, so into the work directory, which is removed.
mkdir "$work/tmp"
(cd desktop && XDG_CACHE_HOME="$work/cache" LDAI_RUNTIME_FILE="$work/runtime" TMPDIR="$work/tmp" \
  GSTREAMER_PLUGINS_DIR="$work/gstreamer" \
  TORRPLAY_APPIMAGE_ROOT="$PWD/.." \
  TORRPLAY_APPIMAGE_NOTICES="$PWD/../scripts/appimage-notices.py" \
  TORRPLAY_APPIMAGE_PLUGIN="$work/pinned-appimage-plugin.AppImage" \
  cargo tauri build --verbose --bundles deb,appimage --config tauri.bundle.conf.json \
    --config "$work/linux.json" -- --locked)
built=("$bundles"/deb/*.deb)
[[ ${#built[@]} -eq 1 && -f ${built[0]} ]] || {
  echo "the bundler did not make one package in $bundles/deb" >&2
  exit 1
}

# The bundler names the package after the product, as torr-play, with no
# setting for it, gives it no Debian revision, and depends on WebKitGTK and GTK
# alone, though the binaries need the C library they were built against or
# newer. So the package is unpacked, renamed torrplay, given revision 1 as
# torrplay-service has, made to depend on what dpkg-shlibdeps finds the
# binaries need, as cargo-deb's does, and rebuilt.
dpkg-deb --raw-extract "${built[0]}" "$work/root"
control="$work/root/DEBIAN/control"
mkdir "$work/debian"
printf 'Source: torrplay\n\nPackage: torrplay\nArchitecture: any\n' >"$work/debian/control"
depends=$(cd "$work" && dpkg-shlibdeps -O root/usr/bin/torrplay-desktop root/usr/bin/torrplay \
  root/usr/bin/torrplayer root/usr/bin/torrplay-mpv-surface)
depends=${depends#shlibs:Depends=}
[[ $depends == *libc6* ]] || {
  echo "dpkg-shlibdeps found no C library dependency: $depends" >&2
  exit 1
}
# GPUI loads Vulkan at runtime, so dpkg-shlibdeps cannot see this dependency.
sed -i -e 's/^Package: .*/Package: torrplay/' \
  -e 's/^Version: \(.*\)$/Version: \1-1/' \
  -e "s/^Depends: .*/Depends: $depends, libvulkan1, mpv (>= 0.37.0), xdg-utils/" "$control"
mkdir -p "$(dirname "$out")"
dpkg-deb --root-owner-group --build "$work/root" "$out" >/dev/null
echo "$out"

images=("$bundles"/appimage/*.AppImage)
[[ ${#images[@]} -eq 1 && -f ${images[0]} ]] || {
  echo "the bundler did not make one AppImage in $bundles/appimage" >&2
  exit 1
}
[[ -s "$bundles/appimage/TorrPlay.AppDir/usr/share/doc/torrplay/NATIVE-NOTICES.txt" ]] || {
  echo "the AppImage output plugin did not collect native notices" >&2
  exit 1
}
# The AppImage starts with the runtime appimagetool was given, which it
# changes only in the sections it writes the digest, update information, and
# signature into, so the rest shows the pinned runtime was the one used.
python3 - "$work/runtime" "${images[0]}" <<'EOF'
import struct
import sys

written = {b".digest_md5", b".upd_info", b".sha256_sig", b".sig_key"}
with open(sys.argv[1], "rb") as file:
    runtime = bytearray(file.read())
with open(sys.argv[2], "rb") as file:
    image = bytearray(file.read(len(runtime)))
# The ELF64 section headers: each one's name offset, file offset, and size.
table, = struct.unpack_from("<Q", runtime, 0x28)
entry, count, names = struct.unpack_from("<HHH", runtime, 0x3A)
headers = [struct.unpack_from("<I20xQQ", runtime, table + i * entry) for i in range(count)]
strings = headers[names][1]
for name, start, length in headers:
    if bytes(runtime[strings + name:]).split(b"\0", 1)[0] in written:
        runtime[start:start + length] = image[start:start + length]
if image != runtime:
    sys.exit("the AppImage does not start with the pinned runtime")
EOF
mkdir -p "$(dirname "$appimage_out")"
cp "${images[0]}" "$appimage_out"
cp "$work/mpv-source.tar" "$mpv_source_out"
echo "$appimage_out"
echo "$mpv_source_out"
