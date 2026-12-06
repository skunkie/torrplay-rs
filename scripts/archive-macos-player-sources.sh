#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

set -euo pipefail

out=$(cd "$1" && pwd -P)
mode=${2:-archive}
if [[ "$mode" != archive && "$mode" != --list-source-builds ]]; then
    echo "usage: $0 OUTPUT [--list-source-builds]" >&2
    exit 2
fi
arch=$(lipo -archs "$out/TorrPlayer.app/Contents/MacOS/torrplayer")
case "$arch" in
    arm64|x86_64) archive="torrplayer-macos-$arch-runtime-source.tar.gz" ;;
    *) echo "Expected a single macOS architecture in TorrPlayer, found: $arch" >&2; exit 1 ;;
esac

core=$(brew --repository homebrew/core)
revision=$(git -C "$core" rev-parse HEAD)
if [[ "$revision" != "$HOMEBREW_CORE_REVISION" ||
      -n "$(git -C "$core" status --porcelain)" ]]; then
    echo "::error::Expected a clean checkout of the pinned homebrew/core revision." >&2
    printf 'Expected revision %s, found %s\n' "$HOMEBREW_CORE_REVISION" "$revision" >&2
    git -C "$core" status --short >&2
    exit 1
fi
player="$out/TorrPlayer.app/Contents/Resources"
cellar=$(brew --cellar)

with_installed_recipe() (
    recipe=$(git -C "$core" ls-files -- ":(glob)Formula/**/$formula.rb")
    if [[ -z "$recipe" || ! -f "$core/$recipe" ]]; then
        echo "::error::No unique homebrew/core recipe found for $formula." >&2
        exit 1
    fi
    git -C "$core" diff --quiet HEAD -- "$recipe"
    trap 'git -C "$core" restore --worktree -- "$recipe"' EXIT
    # Old bottles can use an autobump reason that newer Homebrew rejects.
    # Translate that metadata only in the temporary copy that Homebrew loads.
    sed -E -e "/^__END__\$/,\$b" \
        -e 's/^([[:space:]]*no_autobump![[:space:]]+because:[[:space:]]*):requires_manual_review([[:space:]]*(#.*)?)$/\1"requires manual review"\2/' \
        "$installed_recipe" > "$core/$recipe"
    "$@"
)

has_pinned_source_receipt() {
    python3 - "$1" "$revision" <<'PYTHON'
import json
from pathlib import Path
import sys

path = Path(sys.argv[1])
if not path.is_file():
    sys.exit(1)
receipt = json.loads(path.read_text())
source = receipt.get("source") or {}
sys.exit(not (
    receipt.get("poured_from_bottle") is False
    and source.get("tap") == "homebrew/core"
    and source.get("tap_git_head") == sys.argv[2]
))
PYTHON
}

inspect_keg() (
    formula=${keg%/*}
    version=${keg##*/}
    if [[ "$(realpath "$(brew --prefix "$formula")")" != "$cellar/$keg" ]]; then
        echo "::error::The active $formula installation does not match the bundled $version keg." >&2
        exit 1
    fi
    installed_recipe="$player/runtime-notices/$formula/$formula.rb"
    installed_receipt="$player/runtime-notices/$formula/INSTALL_RECEIPT.json"
    official_formula="homebrew/core/$formula"
    # Find tap-local inputs in the installed recipe in its original tap context.
    patches=$(with_installed_recipe brew ruby -e '
      spec = Formula[ARGV.fetch(0)].stable
      patches = spec.patches + spec.resources.values.flat_map(&:patches)
      puts patches.grep(LocalPatch).map { |patch| Pathname(patch.file).cleanpath.to_s }.uniq
    ' -- "$official_formula")
    if [[ -n "$patches" ]] && ! has_pinned_source_receipt "$installed_receipt"; then
        if [[ "$mode" == --list-source-builds ]]; then
            printf '%s\n' "$official_formula"
            exit 0
        fi
        echo "::error::$keg has tap-local patches and was not built from the pinned checkout." >&2
        exit 1
    fi
    if [[ "$mode" == --list-source-builds ]]; then
        exit 0
    fi

    cp "$installed_recipe" "$runtime/formulae/"
    if [[ -n "$patches" ]]; then
        patch_archive="$runtime/tap-files/$formula"
        mkdir -p "$patch_archive"
        printf '%s\n' "$revision" > "$patch_archive/revision.txt"
        while IFS= read -r patch; do
            git -C "$core" archive "$revision" -- "$patch" | tar -xf - -C "$patch_archive"
        done <<< "$patches"
    fi
    with_installed_recipe brew fetch --formula --build-from-source --retry "$official_formula"
)

if [[ "$mode" == --list-source-builds ]]; then
    while IFS= read -r keg; do
        inspect_keg
    done < "$out/homebrew-kegs.txt"
    exit 0
fi

staging=$(mktemp -d "$out/.runtime.XXXXXX")
trap 'rm -rf -- "$staging"' EXIT
runtime="$staging/runtime"
mkdir -p "$runtime/formulae"
cp -R "$player/runtime-notices" "$runtime/notices"
cp "$player/NATIVE-NOTICES.txt" "$runtime/"
export HOMEBREW_CACHE="$runtime/sources"

while IFS= read -r keg; do
    inspect_keg
    printf '%s\n' "${keg%/*}" >> "$runtime/formula-names.txt"
done < "$out/homebrew-kegs.txt"

tar -czf "$staging/$archive" -C "$staging" runtime
mv -f -- "$staging/$archive" "$out/$archive"
