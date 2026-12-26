#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

set -euo pipefail
if (($# != 3)); then
    echo "Usage: $0 <stage|tag|notes|rehearse> <release work directory> <image repository>" >&2
    exit 2
fi
operation=$1
root=$(realpath "$2")
image=$3
release=$root/release
record=$release/release-record.json
digest=$(jq -er '.index_digest | select(test("^sha256:[a-f0-9]{64}$"))' "$record")
version=$(jq -er '.version | select(test("^(0|[1-9][0-9]*)\\.(0|[1-9][0-9]*)\\.(0|[1-9][0-9]*)$"))' "$record")
tag=v$version
index_type=application/vnd.oci.image.index.v1+json
manifest_type=application/vnd.oci.image.manifest.v1+json
docker_list_type=application/vnd.docker.distribution.manifest.list.v2+json
docker_manifest_type=application/vnd.docker.distribution.manifest.v2+json
sbom_type=application/spdx+json
scratch=$(mktemp -d)
registry=
trap 'if [[ -n $registry ]]; then docker rm -f "$registry" >/dev/null || true; fi; rm -r "$scratch"' EXIT

oras_flags=()
skopeo_flags=()
pull_flags=()
curl_headers=()
if [[ $operation == rehearse ]]; then
    registry=torrplay-release-${scratch##*.}
    docker run -d --name "$registry" -p 127.0.0.1::5000 \
        registry:2.8.3@sha256:a3d8aaa63ed8681a604f1dea0aa03f100d5895b6a58ace528858a7b332415373 >/dev/null
    endpoint=$(docker port "$registry" 5000/tcp)
    deadline=$((SECONDS + 25))
    until curl --noproxy '*' --silent --fail --max-time 2 "http://$endpoint/v2/" >/dev/null; do
        ((SECONDS < deadline)) || { echo 'The rehearsal registry failed to start.' >&2; exit 1; }
        sleep 1
    done
    image=$endpoint/torrplay-rs
    api=http://$endpoint/v2/torrplay-rs
    oras_flags=(--plain-http)
    skopeo_flags=(--dest-tls-verify=false)
    pull_flags=(--src-tls-verify=false)
else
    [[ $image == "ghcr.io/${GITHUB_REPOSITORY,,}" ]]
    api=https://ghcr.io/v2/${image#ghcr.io/}
    token=$(curl -fsS --retry 2 --max-time 15 --user "$GITHUB_ACTOR:$GH_TOKEN" \
        --get --data-urlencode "service=ghcr.io" \
        --data-urlencode "scope=repository:${image#ghcr.io/}:pull,push" https://ghcr.io/token |
        jq -er '.token | select(length > 0)')
    curl_headers=(-H "Authorization: Bearer $token")
fi

get() {
    curl --noproxy '*' --silent --show-error --location --max-time 30 "${curl_headers[@]}" \
        -H "Accept: $index_type,$manifest_type,$docker_list_type,$docker_manifest_type" \
        -o "$2" -w '%{http_code}' "$api/$1"
}

check_tag() {
    local code
    code=$(get "manifests/$tag" "$scratch/tag.json") || return
    case "$code" in
        404) tag_exists=false ;;
        200)
            if ! cmp -s "$release/index.json" "$scratch/tag.json"; then
                printf 'The version tag %s already points to a different index.\n' "$tag" >&2
                return 1
            fi
            tag_exists=true
            ;;
        *) printf 'Could not read %s (HTTP %s).\n' "$tag" "$code" >&2; return 1 ;;
    esac
}

find_attachment() {
    local subject=$1 type=$2 status fallback=$scratch/referrers.json
    status=$(get "referrers/$subject" "$fallback")
    if [[ $status == 404 ]]; then
        status=$(get "manifests/${subject/:/-}" "$fallback")
    fi
    case "$status" in
        404) printf '\n' ;;
        200)
            jq -er --arg type "$type" '
                [.manifests[] | select(.artifactType == $type)]
                | select(length <= 1)
                | if length == 0 then "" else .[0].digest | select(test("^sha256:[a-f0-9]{64}$")) end
            ' "$fallback"
            ;;
        *) printf 'Could not read referrers for %s (HTTP %s).\n' "$subject" "$status" >&2; return 1 ;;
    esac
}

ensure_attachment() {
    local subject=$1 type=$2 file=$3 referrer layer
    referrer=$(find_attachment "$subject" "$type")
    if [[ -z $referrer ]]; then
        (
            cd "$release"
            attachment_flags=("${oras_flags[@]}")
            if [[ $operation == rehearse ]]; then
                attachment_flags+=(--distribution-spec v1.1-referrers-tag)
            fi
            oras attach "${attachment_flags[@]}" --artifact-type "$type" "$image@$subject" "$file:application/json"
        )
        referrer=$(find_attachment "$subject" "$type")
    fi
    [[ -n $referrer && $(get "manifests/$referrer" "$scratch/attachment.json") == 200 ]]
    [[ "sha256:$(sha256sum < "$scratch/attachment.json" | cut -d ' ' -f 1)" == "$referrer" ]]
    layer=$(jq -er --arg subject "$subject" --arg type "$type" '
        select(.subject.digest == $subject and .artifactType == $type and (.layers | length == 1))
        | .layers[0].digest | select(test("^sha256:[a-f0-9]{64}$"))
    ' "$scratch/attachment.json")
    [[ $(get "blobs/$layer" "$scratch/attachment-content.json") == 200 ]]
    cmp "$release/$file" "$scratch/attachment-content.json"
}

platform_digest() {
    jq -er --arg arch "$1" '.platforms[$arch].build.manifest_digest' "$record"
}

stage() {
    local arch manifest
    check_tag
    for arch in amd64 arm64; do
        manifest=$(platform_digest "$arch")
        skopeo copy --preserve-digests "${skopeo_flags[@]}" --digestfile "$scratch/copied" \
            "oci-archive:$root/images/$arch/image.tar" "docker://$image@@unknown-digest@@"
        [[ $(cat "$scratch/copied") == "$manifest" ]]
        [[ $(get "manifests/$manifest" "$scratch/manifest.json") == 200 ]]
        [[ "sha256:$(sha256sum < "$scratch/manifest.json" | cut -d ' ' -f 1)" == "$manifest" ]]
    done
    oras manifest push "${oras_flags[@]}" --media-type "$index_type" "$image@$digest" "$release/index.json"
    [[ $(get "manifests/$digest" "$scratch/index.json") == 200 ]]
    cmp "$release/index.json" "$scratch/index.json"
    for arch in amd64 arm64; do
        manifest=$(platform_digest "$arch")
        jq -e --arg manifest "${manifest#sha256:}" '
            any(.packages[]; .SPDXID == "SPDXRef-Image"
                and any(.checksums[]; .algorithm == "SHA256" and .checksumValue == $manifest))
        ' "$release/$arch.spdx.json" >/dev/null
        ensure_attachment "$manifest" "$sbom_type" "$arch.spdx.json"
    done
}

verify_anonymous_pulls() {
    local arch manifest
    printf '{}\n' > "$scratch/anonymous.json"
    mkdir "$scratch/anonymous-docker"
    for arch in amd64 arm64; do
        manifest=$(platform_digest "$arch")
        DOCKER_CONFIG="$scratch/anonymous-docker" skopeo copy "${pull_flags[@]}" \
            --src-authfile "$scratch/anonymous.json" --preserve-digests \
            --digestfile "$scratch/anonymous-digest" "docker://$image@$manifest" "oci:$scratch/pull-$arch:verified"
        [[ $(cat "$scratch/anonymous-digest") == "$manifest" ]]
    done
}

assign_tag() {
    check_tag || return
    if [[ $tag_exists == false ]]; then
        oras tag "${oras_flags[@]}" "$image@$digest" "$tag" || return
        check_tag || return
    fi
    [[ $tag_exists == true ]]
}

write_notes() {
    check_tag
    [[ $tag_exists == true ]]
    {
        printf '## Docker image\n\n'
        printf 'Image %s:%s\n\n' "$image" "$tag"
        printf 'OCI index %s\n\n' "$digest"
        printf 'Pull by digest with docker pull %s@%s\n\n' "$image" "$digest"
        printf 'Verify build provenance with gh attestation verify oci://%s@%s --repo %s --bundle-from-oci --predicate-type %s --signer-workflow %s/.github/workflows/docker-release.yml\n' \
            "$image" "$digest" "$GITHUB_REPOSITORY" "$PREDICATE_TYPE" "$GITHUB_REPOSITORY"
    } > "$release/release-notes.md"
}

rehearse_conflicting_tag() {
    local tag=conflicting-release manifest size
    # An ARM64-only Docker list exposes registries' legacy AMD64 fallback.
    skopeo copy --format v2s2 "${skopeo_flags[@]}" --digestfile "$scratch/conflict-digest" \
        "oci-archive:$root/images/arm64/image.tar" "docker://$image:conflicting-arm64"
    manifest=$(cat "$scratch/conflict-digest")
    [[ $(get "manifests/$manifest" "$scratch/conflict-manifest.json") == 200 ]]
    size=$(wc -c < "$scratch/conflict-manifest.json")
    jq -n --arg list "$docker_list_type" --arg media "$docker_manifest_type" \
        --arg digest "$manifest" --argjson size "$size" '
        {schemaVersion:2, mediaType:$list, manifests:[{
            mediaType:$media, digest:$digest, size:$size, platform:{os:"linux", architecture:"arm64"}
        }]}
    ' > "$scratch/conflict-index.json"
    oras manifest push "${oras_flags[@]}" --media-type "$docker_list_type" "$image:$tag" "$scratch/conflict-index.json"
    if assign_tag; then
        printf 'Publication accepted a conflicting version tag.\n' >&2
        return 1
    fi
    [[ $(get "manifests/$tag" "$scratch/conflict-after.json") == 200 ]]
    cmp "$scratch/conflict-index.json" "$scratch/conflict-after.json"
}

case "$operation" in
    stage) stage ;;
    tag)
        verify_anonymous_pulls
        assign_tag
        ;;
    notes) write_notes ;;
    rehearse)
        stage
        ensure_attachment "$digest" application/vnd.torrplay.test-build-record+json release-record.json
        verify_anonymous_pulls
        (assign_tag && exit 75) || [[ $? == 75 ]]
        [[ ! -e $release/release-notes.md ]]
        # Complete the pending notes on retry after checking the tag and attachments.
        (stage; ensure_attachment "$digest" application/vnd.torrplay.test-build-record+json release-record.json; write_notes)
        grep -Fxq "OCI index $digest" "$release/release-notes.md"
        rehearse_conflicting_tag
        printf 'Publication retry completed the release notes for %s.\n' "$digest"
        ;;
    *) echo "Unknown publication operation: $operation" >&2; exit 2 ;;
esac
