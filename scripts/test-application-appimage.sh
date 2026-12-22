#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Checks the application's AppImage: that its runtime starts it, and, unpacked
# into DIR/squashfs-root, what it holds, and that its own GStreamer loads the
# elements WebKitGTK plays each served container with. It leaves it unpacked
# there with DIR/run, which starts it as the AppImage's runtime would, so the
# desktop smoke test can run it without FUSE. The checks use PyGObject with
# GStreamer's introspection data and FFmpeg for synthetic playback fixtures.
#
#   scripts/test-application-appimage.sh target/appimage/torrplay.AppImage target/appimage/unpacked

set -euo pipefail

if [[ $# -ne 2 ]]; then
  echo "usage: $0 APPIMAGE DIR" >&2
  exit 2
fi
image=$(realpath "$1")
dir=$2
repository=$(cd "$(dirname "$0")/.." && pwd)

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

version=$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["version"])' \
  "$repository/desktop/tauri.conf.json")

echo "== the runtime"
# A type 2 AppImage carries its type after the ELF header's magic.
[[ "$(od -An -tx1 -j8 -N3 "$image" | tr -d ' ')" == 414902 ]] ||
  fail "$image is not a type 2 AppImage"
[[ -x $image ]] || fail "$image is not executable"
# The runtime unpacks and runs the AppImage where FUSE is missing when asked,
# into TMPDIR, where it leaves the unpacked copy, so into one of the test's own.
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
[[ "$(TMPDIR=$scratch APPIMAGE_EXTRACT_AND_RUN=1 "$image" --version)" == "torrplay-desktop $version" ]] ||
  fail "the AppImage does not start this version's torrplay-desktop"

echo "== the contents"
# Only what an earlier run unpacked is replaced, whatever DIR is.
mkdir -p "$dir"
root="$(realpath "$dir")/squashfs-root"
rm -rf "$root"
(cd "$dir" && "$image" --appimage-extract >/dev/null)
for path in AppRun usr/bin/torrplay-desktop usr/bin/torrplay usr/bin/torrplayer usr/bin/torrplay-mpv-surface usr/bin/mpv; do
  [[ -x "$root/$path" ]] || fail "the AppImage holds no $path"
done
cmp -s "$root/usr/share/doc/torrplay/copyright" "$repository/LICENSES/MIT.txt" ||
  fail "the AppImage holds no copy of TorrPlay's license"
python3 "$repository/scripts/check-reference.py" \
  --linux-application-help "$root/usr/share/doc/torrplay/help/index.html" --version "$version"
cmp -s "$root/usr/share/applications/org.torrplay.desktop.help.desktop" \
  "$repository/packaging/linux/org.torrplay.desktop.help.desktop" ||
  fail "the AppImage holds no Help desktop entry"
cmp -s "$root/usr/share/icons/hicolor/128x128/apps/org.torrplay.desktop.help.png" \
  "$repository/desktop/icons/help.png" ||
  fail "the AppImage holds no Help icon"
cmp -s "$root/usr/share/applications/org.torrplay.desktop.player.desktop" \
  "$repository/packaging/linux/org.torrplay.desktop.player.desktop" ||
  fail "the AppImage holds no TorrPlayer desktop entry"
cmp -s "$root/usr/share/icons/hicolor/128x128/apps/org.torrplay.desktop.player.png" \
  "$repository/desktop/icons/torrplayer.png" ||
  fail "the AppImage holds no TorrPlayer icon"
root_entries=("$root"/*.desktop)
if [[ ${#root_entries[@]} -ne 1 ]] || ! grep -Fxq 'Exec=torrplay-desktop %U' "${root_entries[0]}"; then
  fail "the AppImage must expose only the main application launcher at its root"
fi
grep -Fxq 'StartupWMClass=org.torrplay.desktop' "${root_entries[0]}" ||
  fail "the desktop entry does not match the standalone window class"
grep -q '^GNU Lesser General Public License, version 2.1$' \
  "$root/usr/share/doc/torrplay/THIRD-PARTY-NOTICES.txt" ||
  fail "the AppImage holds no third-party notices with FFmpeg's license"
native_notices="$root/usr/share/doc/torrplay/NATIVE-NOTICES.txt"
[[ -s "$root/usr/share/doc/torrplay/APPIMAGE-RUNTIME-NOTICES.txt" ]] ||
  fail "the AppImage holds no runtime license notices"
grep -q '^gstreamer1.0-plugins-bad[: ]' "$native_notices" ||
  fail "the AppImage holds no native source information for its GStreamer plugins"
grep -q '^mpv[: ]' "$native_notices" ||
  fail "the AppImage holds no native source information for mpv"
grep -q '^libmpv2[: ]' "$native_notices" ||
  fail "the AppImage holds no native source information for libmpv"
source_archive="${image%.AppImage}.mpv-source.tar"
source_files=$(tar -tf "$source_archive")
[[ $source_files == *mpv_*.dsc* ]] || fail "the matching mpv source archive has no source description"
# The player must resolve mpv from inside the AppImage with no executables on PATH.
mpv_version=$(PATH=/nonexistent LD_LIBRARY_PATH="$root/usr/lib" "$root/usr/bin/torrplayer" --mpv-version)
[[ $mpv_version == mpv\ * ]] || fail "the GPUI player cannot run the bundled mpv"
surface_version=$(PATH=/nonexistent LD_LIBRARY_PATH="$root/usr/lib" "$root/usr/bin/torrplayer" --surface-version)
[[ $surface_version == "libmpv client API "* ]] || fail "the GPUI player cannot load the bundled libmpv"
helper="$root/usr/bin/torrplay-mpv-surface"
resolved_mpv=$(LD_LIBRARY_PATH="$root/usr/lib" ldd "$helper" |
  awk '$1 ~ /^libmpv\.so\./ && $2 == "=>" { print $3 }')
resolved_mpv=$(realpath -e -- "$resolved_mpv") || fail "the renderer does not resolve libmpv"
[[ $resolved_mpv == "$root/usr/lib/"* ]] || fail "the renderer uses libmpv outside the AppImage"
python3 "$repository/scripts/check-mpv-surface.py" "$helper" "$root/usr/lib"
while IFS= read -r path; do
  [[ -s "$root/$path" ]] || fail "the AppImage holds no $path from its native notices"
done < <(sed -n 's/^  Notices: //p' "$native_notices")
[[ "$("$root/usr/bin/torrplay" --version)" == "torrplay $version" ]] ||
  fail "the AppImage's torrplay is not this version's"
grep -q '^MimeType=.*x-scheme-handler/magnet;' "${root_entries[0]}" ||
  fail "the desktop entry does not open magnet links"
while read -r plugin; do
  [[ -z $plugin || $plugin == '#'* ]] && continue
  [[ -z "$(find "$root/usr/lib" -name "$plugin" -print -quit)" ]] ||
    fail "the AppImage holds $plugin, which it is to leave out"
done <"$repository/packaging/linux/appimage-gstreamer-excluded"

echo "== its GStreamer"
# WebKitGTK plays media through GStreamer, whose plugins the AppImage brings,
# since the host's may not match the libraries bundled with them. With the
# environment the AppImage's GStreamer hook sets, the bundled libraries
# first, as their rpaths make them for the application, and a registry of
# its own, GStreamer, loaded through PyGObject, must be the bundled one and
# find what WebKitGTK builds playback from: a demuxer for each container
# content.rs serves but WMV, whose demuxer is in the ugly set, which the .deb
# does not recommend either, and the decoders their usual streams need.
registry="$scratch/registry.bin"
LD_LIBRARY_PATH="$root/usr/lib" \
  GST_REGISTRY_1_0="$registry" GST_REGISTRY_REUSE_PLUGIN_SCANNER=no \
  GST_PLUGIN_SYSTEM_PATH_1_0="$root/usr/lib/gstreamer-1.0" \
  GST_PLUGIN_PATH_1_0="$root/usr/lib/gstreamer-1.0" \
  GST_PLUGIN_SCANNER_1_0="$root/usr/lib/gstreamer1.0/gstreamer-1.0/gst-plugin-scanner" \
  python3 - "$root" <<'EOF'
import sys

import gi

gi.require_version("Gst", "1.0")
from gi.repository import Gst

Gst.init(None)
root = sys.argv[1]
with open("/proc/self/maps") as maps:
    loaded = {line.split()[-1] for line in maps if "libgstreamer-1.0.so" in line}
if not loaded or any(not path.startswith(root + "/") for path in loaded):
    sys.exit(f"FAIL: GStreamer came from {sorted(loaded)}, not the AppImage")
elements = """
    playbin playbin3 decodebin3 uridecodebin3 typefind appsrc appsink queue2
    videoconvert videoscale audioconvert audioresample volume scaletempo
    autoaudiosink glupload glcolorconvert
    qtdemux matroskademux tsdemux mpegpsdemux flvdemux avidemux oggdemux wavparse
    h264parse h265parse mpegvideoparse aacparse ac3parse mpegaudioparse flacparse
    avdec_h264 avdec_h265 avdec_mpeg2video avdec_aac avdec_ac3 avdec_mp3
    vp8dec vp9dec opusdec vorbisdec theoradec flacdec
""".split()
missing = [name for name in elements if Gst.ElementFactory.find(name) is None]
if missing:
    sys.exit("FAIL: the AppImage cannot load " + " ".join(missing))
EOF

# The runtime sets APPDIR, which the GStreamer hook reads before the GTK hook
# sets it, so the unpacked AppRun needs it set too.
printf '#!/usr/bin/env bash\nAPPDIR=%q exec %q "$@"\n' "$root" "$root/AppRun" >"$dir/run"
chmod +x "$dir/run"

echo "the AppImage is unpacked at $root, and $dir/run starts it"
