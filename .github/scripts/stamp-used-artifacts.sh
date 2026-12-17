#!/usr/bin/env bash
# Swatinem/rust-cache restores a cache saved for another Cargo.lock by first
# deleting every target entry older than a week. Deps that never change are
# built once and keep that mtime, so a week after the last cold build every
# lockfile bump rebuilds all of them. Stamp the entries this build used before
# the cache is saved, and leave the stale ones to age out.
#
# Every file of every used unit gets the same mtime: cargo marks a unit dirty
# when a dependency's output is newer than its own.
#
# Usage: cargo <same command as the build> --message-format=json | stamp-used-artifacts.sh
set -euo pipefail

profile_dir=${CARGO_TARGET_DIR:-target}/debug

hashes=$(jq -r 'select(.reason == "compiler-artifact" or .reason == "build-script-executed")
    | (.filenames // [])[], .out_dir // empty' | grep -oE -- '-[0-9a-f]{16}' | sort -u || true)
[ -n "$hashes" ] || { echo "no artifacts in cargo's output" >&2; exit 1; }

stamp=@$(date +%s)
# shellcheck disable=SC2016
find "$profile_dir"/{deps,build,.fingerprint} -mindepth 1 -maxdepth 1 \
    | grep -F -e "$hashes" \
    | xargs -r -d '\n' sh -c 'find "$@" -exec touch -h -c -d "$0" {} +' "$stamp"
