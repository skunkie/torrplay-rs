#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Assemble the index from the two tested archives, then pull it as an ordinary
# Docker client on the current runner. Both matrix runners produce the same index.
set -euo pipefail

if (($# != 4)); then
    echo "Usage: $0 <amd64|arm64> <amd64 artifact> <arm64 artifact> <output directory>" >&2
    exit 2
fi
native_arch=$1
amd64_artifact=$2
arm64_artifact=$3
output=$4

scratch=$(mktemp -d)
registry=torrplay-index-${scratch##*.}
container=

cleanup() {
    if [[ -n $container ]]; then
        docker rm -f "$container" >/dev/null 2>&1 || true
    fi
    docker rm -f "$registry" >/dev/null 2>&1 || true
    rm -r "$scratch"
}
trap cleanup EXIT

registry_image=registry:2.8.3@sha256:a3d8aaa63ed8681a604f1dea0aa03f100d5895b6a58ace528858a7b332415373
docker run -d --name "$registry" --publish 127.0.0.1::5000 "$registry_image" >/dev/null
endpoint=$(docker port "$registry" 5000/tcp)
deadline=$((SECONDS + 20))
until curl --silent --fail --max-time 2 "http://$endpoint/v2/" >/dev/null; do
    ((SECONDS < deadline)) || { echo 'The local registry failed to start.' >&2; exit 1; }
    sleep 1
done
repository=$endpoint/torrplay-rs
registry_api=http://$endpoint/v2/torrplay-rs/manifests
index_type=application/vnd.oci.image.index.v1+json
manifest_type=application/vnd.oci.image.manifest.v1+json
revision=$(git rev-parse HEAD)
web_sha=$(bash scripts/hash-docker-web-bundle.sh client/dist)
notices_sha=$(sha256sum < target/package-notices/THIRD-PARTY-NOTICES.txt | cut -d ' ' -f 1)
base=$(awk '$1 == "FROM" { print $2; exit }' packaging/docker/Dockerfile)
base_index=$(skopeo inspect --raw "docker://docker.io/library/$base")

import_manifest() {
    local arch=$1 artifact=$2 attempt=$3 id=$4 digest size base_digest service_arch sources_sha
    [[ $id =~ ^[1-9][0-9]*$ && $attempt =~ ^[1-9][0-9]*$ ]]
    ((attempt <= GITHUB_RUN_ATTEMPT))
    (cd "$artifact" && sha256sum image.tar build.json ubuntu-sources.tsv | cmp SHA256SUMS -)
    sources_sha=$(sha256sum < "$artifact/ubuntu-sources.tsv" | cut -d ' ' -f 1)
    base_digest=$(jq -er --arg arch "$arch" '
        .manifests[] | select(.platform.os == "linux" and .platform.architecture == $arch) | .digest
    ' <<< "$base_index")
    service_arch=$arch
    if [[ $arch == amd64 ]]; then
        service_arch=x86_64
    fi
    digest=$(jq -er --arg arch "$arch" --arg service_arch "$service_arch" \
        --arg revision "$revision" --arg caller "$GITHUB_WORKFLOW_REF" \
        --arg run "$GITHUB_RUN_ID" --arg attempt "$attempt" --arg web "$web_sha" \
        --arg notices "$notices_sha" --arg base "$base" --arg base_digest "$base_digest" \
        --arg sources "$sources_sha" '
        select(.platform == ("linux/" + $arch) and .revision == $revision
               and .test == {path:".github/workflows/docker-image.yml", caller_ref:$caller,
                             run_id:$run, attempt:$attempt, job:"image"}
               and .inputs.web_bundle_sha256 == $web and .inputs.notices_sha256 == $notices
               and .inputs.runtime_base == $base and .inputs.runtime_manifest_digest == $base_digest
               and .inputs.ubuntu_sources_sha256 == $sources)
        | .inputs.service_sha256 as $binary
        | select(.producer | .architecture == $service_arch and .revision == $revision
                 and .service_sha256 == $binary and .web_bundle_sha256 == $web
                 and (.workflow | .path == ".github/workflows/ubuntu-packages.yml"
                      and .job == "ubuntu-service-build" and .caller_ref == $caller and .run_id == $run
                      and (.attempt | test("^[1-9][0-9]*$") and tonumber <= ($attempt | tonumber))))
        | .manifest_digest | select(test("^sha256:[a-f0-9]{64}$"))
    ' "$artifact/build.json")
    skopeo copy --preserve-digests --digestfile "$scratch/pushed" --dest-tls-verify=false \
        "oci-archive:$artifact/image.tar" "docker://$repository:$arch"
    [[ $(cat "$scratch/pushed") == "$digest" ]]
    curl -fsS --max-time 10 -H "Accept: $manifest_type" "$registry_api/$digest" > "$scratch/$arch.manifest"
    [[ "sha256:$(sha256sum < "$scratch/$arch.manifest" | cut -d ' ' -f 1)" == "$digest" ]]
    size=$(wc -c < "$scratch/$arch.manifest")
    jq -n --arg arch "$arch" --arg digest "$digest" --argjson size "$size" --arg type "$manifest_type" '
        {mediaType:$type,digest:$digest,size:$size,platform:{os:"linux",architecture:$arch}}
    ' > "$scratch/$arch.json"
}

import_manifest amd64 "$amd64_artifact" "$AMD64_ATTEMPT" "$AMD64_ARTIFACT_ID"
import_manifest arm64 "$arm64_artifact" "$ARM64_ATTEMPT" "$ARM64_ARTIFACT_ID"
version=$(jq -er .version "$amd64_artifact/build.json")
[[ $(jq -er .version "$arm64_artifact/build.json") == "$version" ]]
mkdir -p "$output"
jq -s --arg type "$index_type" '{schemaVersion:2,mediaType:$type,manifests:.}' \
    "$scratch/amd64.json" "$scratch/arm64.json" > "$output/index.json"
digest=sha256:$(sha256sum < "$output/index.json" | cut -d ' ' -f 1)
curl -fsS --max-time 10 -X PUT -H "Content-Type: $index_type" \
    --data-binary "@$output/index.json" "$registry_api/$digest"
curl -fsS --max-time 10 -H "Accept: $index_type" "$registry_api/$digest" | cmp "$output/index.json" -

unset DOCKER_DEFAULT_PLATFORM
docker pull "$repository@$digest"
container=$(docker create --network none "$repository@$digest" --version)
selected=$(docker container inspect "$container")
expected_manifest=$(jq -er .digest "$scratch/$native_arch.json")
expected_config=$(jq -er .config.digest "$scratch/$native_arch.manifest")
if [[ $(jq -r '.[0].ImageManifestDescriptor.Digest // empty' <<<"$selected") != '' ]]; then
    [[ $(jq -r '.[0].ImageManifestDescriptor.Digest' <<<"$selected") == "$expected_manifest" ]]
else
    # With Docker's classic image store the manifest descriptor is unavailable.
    # The checked index fixes the mapping and each architecture has its own config.
    [[ $(jq -r '.[0].Image' <<<"$selected") == "$expected_config" ]]
fi

native_artifact=$amd64_artifact
if [[ $native_arch == arm64 ]]; then
    native_artifact=$arm64_artifact
fi
native_build=$native_artifact/build.json
producer_binary=$(sha256sum < target/release/torrplay | cut -d ' ' -f 1)
jq -e --slurpfile producer target/release/ubuntu-service-build.json --arg binary "$producer_binary" '
    .producer == $producer[0] and .inputs.service_sha256 == $binary
' "$native_build" >/dev/null
docker cp "$container:/usr/local/bin/torrplay" "$scratch/packaged-binary"
cmp target/release/torrplay "$scratch/packaged-binary"
docker cp "$container:/usr/share/doc/torrplay/THIRD-PARTY-NOTICES.txt" "$scratch/packaged-notices"
cmp target/package-notices/THIRD-PARTY-NOTICES.txt "$scratch/packaged-notices"
docker cp "$container:/usr/share/doc/torrplay/ubuntu-sources.tsv" "$scratch/packaged-sources"
cmp "$native_artifact/ubuntu-sources.tsv" "$scratch/packaged-sources"

native_base=$(jq -er .inputs.runtime_manifest_digest "$native_build")
base_image=${base%@*}
skopeo inspect --config "docker://docker.io/library/$base_image@$native_base" > "$scratch/base-config.json"
curl -fsS --max-time 10 "http://$endpoint/v2/torrplay-rs/blobs/$expected_config" > "$scratch/final-config.json"
jq -e --slurpfile base "$scratch/base-config.json" '
    ($base[0].rootfs.diff_ids | length) as $base_layers
    | $base_layers > 0 and .rootfs.diff_ids[:$base_layers] == $base[0].rootfs.diff_ids
' "$scratch/final-config.json" >/dev/null

[[ $(docker start --attach "$container") == "torrplay $version" ]]
[[ $(docker inspect --format '{{.State.ExitCode}}' "$container") == 0 ]]

jq -n --arg amd64_id "$AMD64_ARTIFACT_ID" --arg amd64_attempt "$AMD64_ATTEMPT" \
    --arg arm64_id "$ARM64_ARTIFACT_ID" --arg arm64_attempt "$ARM64_ATTEMPT" '
    {amd64:{id:$amd64_id,attempt:$amd64_attempt},arm64:{id:$arm64_id,attempt:$arm64_attempt}}
' > "$output/platform-artifacts.json"
printf '%s\n' "$digest" > "$output/index.digest"
(
    cd "$output"
    sha256sum index.json index.digest platform-artifacts.json > SHA256SUMS
)
