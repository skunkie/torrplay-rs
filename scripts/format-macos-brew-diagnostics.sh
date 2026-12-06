#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

set -euo pipefail

# These advisories describe the hosted runner and the pinned build recipes.
# Keep their text, including any paths brew reports, in the job log.
while IFS= read -r line || [[ -n "$line" ]]; do
  # Match the literal backticks in Homebrew's messages.
  # shellcheck disable=SC2016
  case "${line%%'%0A'*}" in
    '::warning::You are using macOS on Intel x86_64.' | \
    '::warning::building from source is not supported!' | \
    '::warning::Calling `ln_sf` in an install steps block is deprecated! Use `symlink` instead.' | \
    '::warning::These files were overwritten during the `brew link` step:')
      message=${line#::warning::}
      # Homebrew encodes multiline annotations as a single Actions command.
      message=${message//%0D/$'\r'}
      message=${message//%0A/$'\nHomebrew: '}
      printf 'Homebrew advisory: %s\n' "${message//%25/%}"
      ;;
    *) printf '%s\n' "$line" ;;
  esac
done
