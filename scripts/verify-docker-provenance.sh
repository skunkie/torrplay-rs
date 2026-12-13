#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

set -euo pipefail
image=$1
record=$2
gh attestation verify "oci://$image" --repo "$GITHUB_REPOSITORY" --bundle-from-oci \
    --predicate-type "$PREDICATE_TYPE" --signer-workflow "$GITHUB_REPOSITORY/.github/workflows/docker-release.yml" \
    --source-digest "$GITHUB_SHA" --source-ref "$GITHUB_REF" --format json |
    jq -e --slurpfile record "$record" \
        'any(.[]; .verificationResult.statement.predicate == $record[0])' >/dev/null
