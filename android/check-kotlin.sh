#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

set -euo pipefail
cd "$(dirname "$0")/.."
tools=target/kotlin-tools
mkdir -p "$tools"

fetch_tool() {
    local file=$1 checksum=$2 url=$3
    if [[ ! -f "$file" ]]; then
        curl --proto '=https' --proto-redir '=https' --retry 3 --max-time 180 -fsSL \
            "$url" -o "$file.part"
        printf '%s  %s\n' "$checksum" "$file.part" | sha256sum --check --strict
        mv "$file.part" "$file"
    fi
    printf '%s  %s\n' "$checksum" "$file" | sha256sum --check --strict
}

ktlint="$tools/ktlint-2.0.0"
detekt="$tools/detekt-cli-1.23.8-all.jar"
fetch_tool "$ktlint" 863fb449dff3d682a28eef9d00efec86e7da80228a413a11d235eda7472478e5 \
    https://github.com/ktlint/ktlint/releases/download/2.0.0/ktlint
sources=('android/native/**/*.kt' 'android/tests/**/*.kt')
case "${1:-check}" in
    format) exec java -jar "$ktlint" --format "${sources[@]}" ;;
    check) java -jar "$ktlint" "${sources[@]}" ;;
    *) echo 'Expected check or format' >&2; exit 2 ;;
esac

fetch_tool "$detekt" 3afe89a11120303c73c9bdda3d8fe558dd9070a6937d27819ddc04b275381245 \
    "https://repo.maven.apache.org/maven2/io/gitlab/arturbosch/detekt/detekt-cli/1.23.8/${detekt##*/}"
java -jar "$detekt" --input android/native,android/tests --parallel \
    --build-upon-default-config --config android/detekt.yml
