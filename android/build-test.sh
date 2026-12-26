#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

# Run after building client/dist. Generate only the disposable Gradle project.
set -euo pipefail
cd "$(dirname "$0")"
: "${ANDROID_HOME:?Set ANDROID_HOME to the Android SDK}"
export NDK_HOME="$ANDROID_HOME/ndk/27.3.13750724"
test -f "$ANDROID_HOME/platforms/android-37.0/android.jar"
test -x "$ANDROID_HOME/build-tools/36.0.0/zipalign"
test -d "$NDK_HOME"
case "${1:-arm64}" in
    arm64) triple=aarch64-linux-android; abi=arm64-v8a; variant=Arm64 ;;
    x86_64) triple=x86_64-linux-android; abi=x86_64; variant=X86_64 ;;
    *) echo 'Expected arm64 or x86_64' >&2; exit 2 ;;
esac
if [[ ! -f gen/android/gradlew ]]; then
    cargo tauri android init --ci --skip-targets-install
fi
python3 test_launcher.py
export WRY_ANDROID_KOTLIN_FILES_OUT_DIR="$PWD/target/bindings/$triple"
python3 prepare.py "$WRY_ANDROID_KOTLIN_FILES_OUT_DIR"
python3 check_notice_inventory.py gen/android/gradlew

# Use Cargo directly so the test package embeds production assets and can
# never connect to a development server. Gradle still signs with the test key.
export TAURI_ANDROID_PROJECT_PATH="$PWD/gen/android"
export WRY_ANDROID_PACKAGE=org.torrplay.android WRY_ANDROID_LIBRARY=torrplay_android
tools="$NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin"
target=${triple//-/_}
linker="CARGO_TARGET_${target^^}_LINKER"
cc="CC_$target"
ar="AR_$target"
export "$linker=${!linker:-$tools/${triple}30-clang}"
export "$cc=${!cc:-$tools/${triple}30-clang}"
export "$ar=${!ar:-$tools/llvm-ar}"
export "CARGO_TARGET_${target^^}_RUSTFLAGS=-C link-arg=-Wl,-z,max-page-size=16384"
build_args=(--locked --target "$triple" --features custom-protocol)
# Host HTTP tests can read client/dist even if the device build would
# silently depend on that directory. Check the actual target graph too.
embedded=$(cargo tree "${build_args[@]}" -i rust-embed --edges no-dev --depth 0 --format '{f}')
if [[ ,$embedded, != *,debug-embed,* ]]; then
    echo 'Android LAN serving requires rust-embed/debug-embed' >&2
    exit 1
fi
cargo build "${build_args[@]}"
python3 kotlin_sources.py "$WRY_ANDROID_KOTLIN_FILES_OUT_DIR"
python3 native_library.py link "$abi" "$triple"
cd gen/android
./gradlew --warning-mode all --no-daemon --no-configuration-cache \
    "-PnoticeVariant=${variant,}Debug" :app:runtimeNoticeInventory
notices=(python3 ../../runtime_notices.py ../../target/notices/THIRD-PARTY-NOTICES.txt app/runtime-notices.tsv)
"${notices[@]}" app/src/main/assets/THIRD-PARTY-NOTICES.txt
./gradlew --warning-mode all --no-daemon --no-configuration-cache \
    ":app:lint${variant}Debug" ":app:assemble${variant}Debug" -x ":app:rustBuild${variant}Debug"
apk=(app/build/outputs/apk/"${variant,,}"/debug/*.apk)
python3 ../../native_library.py verify "$abi" "${apk[0]}"
"${notices[@]}" "${apk[0]}"
java -jar "$ANDROID_HOME/build-tools/36.0.0/lib/apksigner.jar" verify --verbose "${apk[0]}"
"${ZIPALIGN:-$ANDROID_HOME/build-tools/36.0.0/zipalign}" -c -P 16 4 "${apk[0]}"
permissions=$("$ANDROID_HOME/build-tools/36.0.0/aapt2" dump permissions "${apk[0]}")
grep -F "android.permission.USE_BIOMETRIC" <<<"$permissions"
sha256sum "${apk[0]}"
