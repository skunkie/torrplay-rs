#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

set -euo pipefail
: "${ANDROID_HOME:?Set ANDROID_HOME to the Android SDK}"

check_packages() {
    missing=()
    [[ -f "$ANDROID_HOME/platforms/android-37.0/android.jar" ]] || missing+=("platforms;android-37.0")
    local tools="$ANDROID_HOME/build-tools/36.0.0"
    if [[ ! -x "$tools/zipalign" || ! -x "$tools/aapt2" || ! -f "$tools/lib/apksigner.jar" ]]; then
        missing+=("build-tools;36.0.0")
    fi
    [[ -x "$ANDROID_HOME/ndk/27.3.13750724/toolchains/llvm/prebuilt/linux-x86_64/bin/clang" ]] ||
        missing+=("ndk;27.3.13750724")
}

check_packages
if [[ ${1:-} == --install && ${#missing[@]} -gt 0 ]]; then
    manager="$ANDROID_HOME/cmdline-tools/latest/bin/sdkmanager"
    [[ -x "$manager" ]] || { echo "Missing SDK Manager at $manager" >&2; exit 1; }
    "$manager" --sdk_root="$ANDROID_HOME" "${missing[@]}"
    check_packages
fi
if (( ${#missing[@]} )); then
    printf 'Missing Android SDK package: %s\n' "${missing[@]}" >&2
    exit 1
fi
