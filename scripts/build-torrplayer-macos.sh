#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

set -euo pipefail

if [[ "$(uname -s)" != Darwin ]]; then
    echo "Build TorrPlayer on a Mac." >&2
    exit 1
fi
arch=$(uname -m)
case "$arch" in
    arm64) target=aarch64-apple-darwin ;;
    x86_64) target=x86_64-apple-darwin ;;
    *) echo "Unsupported macOS architecture: $arch" >&2; exit 1 ;;
esac

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$repo"

xcrun --find metal >/dev/null
xcrun --find metallib >/dev/null
xcrun --find actool >/dev/null
mpv_prefix=$(brew --prefix mpv)
mpv_includedir="$mpv_prefix/include"
mpv_libdir="$mpv_prefix/lib"
if [[ ! -f "$mpv_includedir/mpv/render.h" || ! -f "$mpv_libdir/libmpv.dylib" ]]; then
    echo "Install the Homebrew mpv formula (brew install mpv)." >&2
    exit 1
fi
target_dir="$repo/target/gpui-player"
out="$repo/target/torrplayer-macos"
export MACOSX_DEPLOYMENT_TARGET="${TORRPLAY_MACOS_MINIMUM:-26.0}"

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
# The hosted macOS 15 runners use the fallback icon because Icon Composer fails there.
if [[ "$MACOSX_DEPLOYMENT_TARGET" != 15.0 ]]; then
    # Use the catalog name the standard TorrPlay bundler uses.
    cp -R desktop/icons/torrplayer.icon "$staging/Icon.icon"
    catalog="$staging/catalog"
    mkdir "$catalog"
    xcrun actool "$staging/Icon.icon" --compile "$catalog" \
        --output-format human-readable-text --notices --warnings \
        --output-partial-info-plist "$catalog/Info.plist" \
        --app-icon Icon --include-all-app-icons \
        --enable-on-demand-resources NO --development-region en \
        --target-device mac --minimum-deployment-target "$MACOSX_DEPLOYMENT_TARGET" --platform macosx
    icon_name=$(assetutil --info "$catalog/Assets.car" | python3 -c '
import json, sys
for asset in json.load(sys.stdin):
    if asset.get("AssetType") == "Icon Image" and asset.get("Name"):
        print(asset["Name"])
        break
else:
    sys.exit("the TorrPlayer catalog has no app icon")
')
    cp "$catalog/Assets.car" "$contents/Resources/"
    plutil -insert CFBundleIconName -string "$icon_name" "$contents/Info.plist"
fi
plutil -lint "$contents/Info.plist" "$renderer_app/Contents/Info.plist"
bash scripts/check-macos-icon.sh "$app" desktop/icons/torrplayer.icns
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
