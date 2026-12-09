#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Stage the Ubuntu service build and exercise the exact exported manifest on
# its native architecture. The registry is local to the test runner.
set -euo pipefail

if (($# != 2)); then
    echo "Usage: $0 <amd64|arm64> <artifact directory>" >&2
    exit 2
fi
arch=$1
artifacts=$2
case "$arch:$(uname -m)" in
    amd64:x86_64) machine='Advanced Micro Devices X86-64'; service_arch=x86_64 ;;
    arm64:aarch64) machine=AArch64; service_arch=arm64 ;;
    *) echo "The runner is not native to linux/$arch." >&2; exit 1 ;;
esac

mkdir -p "$artifacts"
scratch=$(mktemp -d)
builder=torrplay-${scratch##*.}
registry=$builder-registry

cleanup() {
    docker buildx rm "$builder" >/dev/null 2>&1 || true
    docker rm -f "$registry" >/dev/null 2>&1 || true
    rm -r "$scratch"
}
trap cleanup EXIT

notices=target/package-notices/THIRD-PARTY-NOTICES.txt
producer=target/release/ubuntu-service-build.json
context=$scratch/context
bash scripts/stage-docker-image.sh target/release/torrplay "$notices" "$context"
LC_ALL=C readelf -h "$context/torrplay" | grep -E "Machine:[[:space:]]+$machine$"
revision=$(git rev-parse HEAD)
binary_sha=$(sha256sum < "$context/torrplay" | cut -d ' ' -f 1)
web_sha=$(bash scripts/hash-docker-web-bundle.sh client/dist)
jq -e --arg arch "$service_arch" --arg revision "$revision" --arg binary "$binary_sha" \
    --arg web "$web_sha" --arg caller "$GITHUB_WORKFLOW_REF" \
    --arg run "$GITHUB_RUN_ID" --arg attempt "$GITHUB_RUN_ATTEMPT" '
    .architecture == $arch and .revision == $revision
    and .service_sha256 == $binary and .web_bundle_sha256 == $web
    and (.workflow | .path == ".github/workflows/ubuntu-packages.yml"
         and .job == "ubuntu-service-build" and .caller_ref == $caller and .run_id == $run
         and (.attempt | test("^[1-9][0-9]*$") and tonumber <= ($attempt | tonumber)))
' "$producer" >/dev/null
version=$("$context/torrplay" --version)
[[ $version == 'torrplay '* ]]
version=${version#torrplay }

buildkit=moby/buildkit:buildx-stable-1@sha256:baf6138eb8c37644800c7c913fba051e840ebb9ba13eaf92d92ef9a1712d0b4c
docker buildx create --name "$builder" --driver docker-container --driver-opt "image=$buildkit" >/dev/null
docker buildx build --builder "$builder" --platform "linux/$arch" \
    --build-arg "SOURCE_URL=${SOURCE_URL:-https://github.com/skunkie/torrplay-rs}" \
    --build-arg "REVISION=$revision" --build-arg "VERSION=$version" \
    --provenance=false --sbom=false --output "type=oci,dest=$artifacts/image.tar" "$context"

digest=$(tar -xOf "$artifacts/image.tar" index.json | jq -er '
    select(.manifests | length == 1)
    | .manifests[0].digest | select(test("^sha256:[a-f0-9]{64}$"))
')
registry_image=registry:2.8.3@sha256:a3d8aaa63ed8681a604f1dea0aa03f100d5895b6a58ace528858a7b332415373
docker run -d --name "$registry" --publish 127.0.0.1::5000 "$registry_image" >/dev/null
endpoint=$(docker port "$registry" 5000/tcp)
deadline=$((SECONDS + 20))
until curl --silent --fail --max-time 2 "http://$endpoint/v2/" >/dev/null; do
    ((SECONDS < deadline)) || { echo 'The local registry failed to start.' >&2; exit 1; }
    sleep 1
done
repository=$endpoint/torrplay-rs
skopeo copy --preserve-digests --digestfile "$scratch/pushed-digest" --dest-tls-verify=false \
    "oci-archive:$artifacts/image.tar" "docker://$repository:$arch"
[[ $(cat "$scratch/pushed-digest") == "$digest" ]]
docker pull "$repository@$digest"
[[ $(docker image inspect --format '{{.Os}}/{{.Architecture}}' "$repository@$digest") == "linux/$arch" ]]
[[ $(docker run --rm --network none "$repository@$digest" --version) == "torrplay $version" ]]
chmod +x target/release/torrplay-bench
bash scripts/test-docker-image.sh "$repository@$digest" target/release/torrplay-bench
bash scripts/test-docker-bridge.sh "$repository@$digest"

sources=ubuntu-sources.tsv
docker run --rm --network none --entrypoint /bin/cat "$repository@$digest" \
    "/usr/share/doc/torrplay/$sources" > "$artifacts/$sources"
awk -F '\t' '
    NR == 1 { if ($0 != "package\tarchitecture\tversion\tsource_package\tsource_version") exit 1; next }
    NF != 5 || !$1 || !$2 || !$3 || !$4 || !$5 { exit 1 }
    { installed[$1] = 1 }
    END { if (!installed["base-files"] || !installed["curl"] ||
              !installed["ca-certificates"] || !installed["libgcc-s1"]) exit 1 }
' "$artifacts/$sources"
sources_sha=$(sha256sum < "$artifacts/$sources" | cut -d ' ' -f 1)

base=$(awk '$1 == "FROM" { print $2; exit }' "$context/Dockerfile")
runtime_digest=$(skopeo inspect --raw "docker://docker.io/library/$base" |
    jq -er --arg arch "$arch" '.manifests[] | select(.platform.os == "linux" and .platform.architecture == $arch) | .digest')
jq -n --arg platform "linux/$arch" --arg digest "$digest" --arg version "$version" \
    --arg revision "$revision" --arg binary "$binary_sha" \
    --arg notices "$(sha256sum < "$context/THIRD-PARTY-NOTICES.txt" | cut -d ' ' -f 1)" --arg web "$web_sha" \
    --arg base "$base" --arg runtime_digest "$runtime_digest" --arg sources "$sources_sha" \
    --arg caller "$GITHUB_WORKFLOW_REF" --arg run "$GITHUB_RUN_ID" \
    --arg attempt "$GITHUB_RUN_ATTEMPT" --arg job "$GITHUB_JOB" --slurpfile producer "$producer" '
    {platform: $platform, manifest_digest: $digest, version: $version, revision: $revision,
     inputs: {service_sha256: $binary, notices_sha256: $notices, web_bundle_sha256: $web,
              runtime_base: $base, runtime_manifest_digest: $runtime_digest, ubuntu_sources_sha256: $sources},
     producer: $producer[0],
     test: {path:".github/workflows/docker-image.yml", caller_ref:$caller,
            run_id:$run, attempt:$attempt, job:$job}}
' > "$artifacts/build.json"
(
    cd "$artifacts"
    sha256sum image.tar build.json "$sources" > SHA256SUMS
)
