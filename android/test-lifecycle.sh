#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
# SPDX-License-Identifier: MIT

set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p target
# Android supplies org.json on device. Use its JVM counterpart only here.
json=target/json-20250517.jar
checksum=3ea61b2a06e31edf1c91134fe9106b0ebb16628be169f3db75bc7a2b06b45796
verify_json() {
  printf '%s  %s\n' "$checksum" "$1" | sha256sum --check --strict --status
}
if [[ ! -f "$json" ]] || ! verify_json "$json"; then
  tmp=$(mktemp "$json.XXXXXX")
  trap 'rm -f -- "$tmp"' EXIT
  curl --proto '=https' --proto-redir '=https' --retry 3 --max-time 60 -fsSL \
    https://repo.maven.apache.org/maven2/org/json/json/20250517/json-20250517.jar \
    -o "$tmp"
  verify_json "$tmp"
  mv -- "$tmp" "$json"
  trap - EXIT
fi
kotlinc -Werror -classpath "$json" \
  android/native/{AndroidCheckpointFile,ArchiveSession,DocumentWorkers,FullscreenSession,CheckpointCoordinator,Checkpoints,BridgeAdmission,LanController,TransferMessages,TransferRequests,LifecycleCoordinator,TorrentImport}.kt \
  android/tests/*.kt -include-runtime -d target/android-lifecycle-tests.jar
java -Xmx64m -cp "target/android-lifecycle-tests.jar:$json" org.torrplay.android.LifecycleTestKt
