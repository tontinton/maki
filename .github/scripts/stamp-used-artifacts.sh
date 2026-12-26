#!/usr/bin/env bash
# Swatinem/rust-cache restores a cache saved for another Cargo.lock by first
# deleting every target entry older than a week. Deps that never change are
# built once and keep that mtime, so a week after the last cold build every
# lockfile bump rebuilds all of them. Stamp the entries this build used before
# the cache is saved.
#
# Cargo keeps each unit in build/<package>/<hash>, and rust-cache only ages the
# package directories, so stamping one keeps all of its units. Prune the units
# that went unused for a week here instead.
#
# Every file of every used unit gets the same mtime: cargo marks a unit dirty
# when a dependency's output is newer than its own.
#
# Runs on macOS too, so no GNU-only flags (`xargs -d`, `touch -d @epoch`).
#
# Usage: cargo <same command as the build> --message-format=json | stamp-used-artifacts.sh
set -euo pipefail

STALE_AFTER_MINUTES=$((7 * 24 * 60))

build_dir=${CARGO_TARGET_DIR:-target}/debug/build

units=$(jq -r 'select(.reason == "compiler-artifact" or .reason == "build-script-executed")
    | (.filenames // [])[], .out_dir // empty | gsub("\\\\"; "/")' \
    | sed -nE "s|.*/build/([^/]+/[0-9a-f]{16})/.*|$build_dir/\1|p" | sort -u)
[ -n "$units" ] || { echo "no units under $build_dir in cargo's output" >&2; exit 1; }

stamp=$(date +%Y%m%d%H%M.%S)
# shellcheck disable=SC2016
xargs bash -c 'find "$@" -exec touch -h -t "$0" {} + && touch -h -t "$0" "${@%/*}"' "$stamp" <<< "$units"

find "$build_dir" -mindepth 2 -maxdepth 2 -type d -mmin +"$STALE_AFTER_MINUTES" -exec rm -rf {} +
