#!/usr/bin/env bash
# Builds the Wasm grammar fixtures into ../wasm. The .wasm files are committed, so tests need no
# network or C toolchain. Rebuild with `just wasm-fixtures` after changing grammar.js or a scanner.
# The CLI is pinned to the `tree-sitter` crate version in Cargo.lock and fetches wasi-sdk itself.
set -euo pipefail

# A local wasi-sdk or binaryen would change the bytes.
unset TREE_SITTER_WASI_SDK_PATH TREE_SITTER_BINARYEN_PATH

ts=(npx --yes tree-sitter-cli@0.27.2)
here=$(cd "$(dirname "$0")" && pwd)
out=$(cd "$here/../wasm" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

for variant in ok trap loop debug; do
  dir="$tmp/$variant"
  mkdir -p "$dir/src"
  cp "$here/grammar.js" "$dir/"
  cp "$here/scanners/$variant.c" "$dir/src/scanner.c"
  (cd "$dir" && "${ts[@]}" generate && "${ts[@]}" build --wasm -o "$out/fixture_$variant.wasm")
done
chmod -x "$out"/*.wasm
