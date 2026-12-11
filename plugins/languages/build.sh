#!/usr/bin/env bash
# Builds parser/<name>.wasm.zst, its LICENSE and any NOTICE from the crates.io
# sources pinned in grammars.tsv. Columns: name, symbol, crate, version, crate
# sha256, SPDX id, sha256 of the built .wasm, and a license URL for crates that
# ship no LICENSE, pinned to the crate's commit.
# Run it with `just languages-wasm` and commit what it writes. A build whose
# .wasm differs from its row prints the new hash and fails, so a deliberate
# bump updates grammars.tsv too.
# Needs node, GNU sed, coreutils and zstd. The CLI fetches wasi-sdk itself,
# and its version matches the `tree-sitter` crate so the Wasm ABI lines up.
set -euo pipefail

# A local wasi-sdk or binaryen would change the bytes.
unset TREE_SITTER_WASI_SDK_PATH TREE_SITTER_BINARYEN_PATH

ts=(npx --yes tree-sitter-cli@0.27.2)
here=$(cd "$(dirname "$0")" && pwd)
out="$here/parser"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
# Built aside and swapped in at the end, so parser/ matches the manifest exactly.
built="$tmp/parser"
mkdir "$built"
mismatched=0

# The manifest comes in on fd 3, so npx and curl can't eat it from stdin.
while IFS=$'\t' read -r -u 3 name symbol crate version crate_sha256 _ wasm_sha256 license_url; do
  archive="$tmp/$crate-$version.crate"
  curl -fsSL --retry 3 "https://static.crates.io/crates/$crate/$crate-$version.crate" -o "$archive"
  echo "$crate_sha256  $archive" | sha256sum -c --quiet
  tar -xzf "$archive" -C "$tmp"
  dir="$tmp/$crate-$version"
  # A Wasm scanner can't call stdio or exit, so swift's out-of-memory path traps instead.
  if [[ $name == swift ]]; then
    scanner="$dir/src/scanner.c"
    grep -q 'exit(1);' "$scanner" || { echo "build.sh: swift scanner patch is stale" >&2; exit 1; }
    sed -i 's/fprintf(stderr, .*);//; s/exit(1);/__builtin_trap();/' "$scanner"
    ! grep -Eq '\b(fprintf|exit|abort)\(' "$scanner" || { echo "build.sh: swift scanner still calls stdio or exit" >&2; exit 1; }
  fi
  # Some crates ship no grammar.json, but the CLI reads the grammar name from it.
  [[ -f "$dir/src/grammar.json" ]] || echo "{\"name\": \"$symbol\", \"rules\": {}}" > "$dir/src/grammar.json"
  (cd "$dir" && "${ts[@]}" build --wasm -o "$built/$name.wasm")
  # Hashed before compressing, so the zstd version does not matter.
  actual=$(sha256sum "$built/$name.wasm" | cut -d' ' -f1)
  if [[ $actual != "$wasm_sha256" ]]; then
    echo "build.sh: $name built $actual, grammars.tsv has $wasm_sha256" >&2
    mismatched=1
  fi
  zstd -19 -q --rm "$built/$name.wasm"
  if [[ -n "$license_url" ]]; then
    curl -fsSL --retry 3 "$license_url" -o "$built/$name.LICENSE"
  else
    cat "$dir"/LICENSE* > "$built/$name.LICENSE"
  fi
  if compgen -G "$dir/NOTICE*" > /dev/null; then
    cat "$dir"/NOTICE* > "$built/$name.NOTICE"
  fi
done 3< "$here/grammars.tsv"
(( mismatched == 0 )) || exit 1
chmod -x "$built"/*
rm -rf "$out"
mv "$built" "$out"
