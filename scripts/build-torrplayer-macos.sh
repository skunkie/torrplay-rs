#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

set -euo pipefail

if [[ "$(uname -s)" != Darwin ]]; then
    echo "Build TorrPlayer on a Mac." >&2
    exit 1
fi
arch=$(uname -m)
if [[ $arch != arm64 ]]; then
    echo "Build TorrPlayer on Apple Silicon." >&2
    exit 1
fi
target=aarch64-apple-darwin

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$repo"

xcrun --find metal >/dev/null
xcrun --find metallib >/dev/null
mpv_prefix=$(brew --prefix mpv)
mpv_includedir="$mpv_prefix/include"
mpv_libdir="$mpv_prefix/lib"
if [[ ! -f "$mpv_includedir/mpv/render.h" || ! -f "$mpv_libdir/libmpv.dylib" ]]; then
    echo "Install the Homebrew mpv formula (brew install mpv)." >&2
    exit 1
fi
target_dir="$repo/target/torrplayer"
out="$repo/target/torrplayer-macos"
export MACOSX_DEPLOYMENT_TARGET=15.0

cargo build --locked --release --manifest-path player/Cargo.toml \
    --target "$target" --target-dir "$target_dir"

mkdir -p "$out"
staging=$(mktemp -d "$out/.bundle.XXXXXX")
trap 'rm -rf "$staging"' EXIT
app="$staging/TorrPlayer.app"
contents="$app/Contents"
executables="$contents/MacOS"
renderer_app="$contents/Helpers/TorrPlayerRenderer.app"
renderer="$renderer_app/Contents/MacOS/torrplay-mpv-surface"
mkdir -p "$executables" "$renderer_app/Contents/MacOS" "$contents/Resources"
cp player/macos-renderer.plist "$renderer_app/Contents/Info.plist"
cp desktop/icons/torrplayer.icns "$contents/Resources/TorrPlayer.icns"

xcrun clang -arch "$arch" -std=c11 -O2 -Wall -Wextra -Werror \
    -I "$mpv_includedir" player/mpv-surface.c -L "$mpv_libdir" -lmpv \
    -Wl,-headerpad_max_install_names "-Wl,-rpath,$mpv_libdir" \
    -o "$renderer"
install -m 755 "$target_dir/$target/release/torrplayer" \
    "$executables/torrplayer"

cat > "$contents/Info.plist" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN"
  "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key>
    <string>torrplayer</string>
    <key>CFBundleIdentifier</key>
    <string>org.torrplay.player</string>
    <key>CFBundleIconFile</key>
    <string>TorrPlayer.icns</string>
    <key>CFBundleName</key>
    <string>TorrPlayer</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
</dict>
</plist>
EOF
plutil -insert LSMinimumSystemVersion -string "$MACOSX_DEPLOYMENT_TARGET" "$contents/Info.plist"
python3 scripts/macos_icons.py install "$app"
plutil -lint "$contents/Info.plist" "$renderer_app/Contents/Info.plist"
cellar=$(brew --cellar)
python3 scripts/bundle-macos-player-libraries.py "$arch" "$contents" "$cellar" \
    "$staging/homebrew-kegs.txt"
runtime_notices="$contents/Resources/runtime-notices"
mkdir -p "$runtime_notices"
{
    printf '%s\n\n' 'TorrPlayer bundles the native libraries listed below.'
    printf '%s\n\n' 'See runtime-notices for their Homebrew recipes, receipts, and license notices.'
    while IFS= read -r keg; do
        formula=${keg%/*}
        installed="$cellar/$keg"
        notices="$runtime_notices/$formula"
        mkdir -p "$notices"
        cp "$installed/.brew/$formula.rb" "$notices/"
        find "$installed" -maxdepth 1 -type f \
            \( -iname 'license*' -o -iname 'copying*' -o -iname 'copyright*' \
               -o -iname 'notice*' -o -name 'INSTALL_RECEIPT.json' \) \
            -exec cp '{}' "$notices/" \;
        printf '%s\n' "$keg"
    done < "$staging/homebrew-kegs.txt"
} > "$contents/Resources/NATIVE-NOTICES.txt"

# Sign inside-out after install_name_tool has finished rewriting paths.
for image in "$contents"/Frameworks/*.dylib; do
    codesign --force --sign - --timestamp=none "$image"
done
codesign --force --sign - --timestamp=none "$renderer_app"
codesign --force --sign - --timestamp=none "$app"
codesign --verify --deep --strict "$app"
env -i PATH=/usr/bin:/bin "$executables/torrplayer" --surface-version

rm -rf -- "$out/TorrPlayer.app"
mv -- "$app" "$out/TorrPlayer.app"
mv -- "$staging/homebrew-kegs.txt" "$out/homebrew-kegs.txt"
printf '%s\n' "$out/TorrPlayer.app"
