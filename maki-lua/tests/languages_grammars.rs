//! The committed grammar blobs of the `languages` plugin match `grammars.tsv`, the manifest
//! `plugins/languages/build.sh` builds them from.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

const PLUGIN_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../plugins/languages");
const MANIFEST: &str = "grammars.tsv";
const PARSER_DIR: &str = "parser";
const GRAMMAR_SUFFIX: &str = ".wasm.zst";
const LICENSE_SUFFIX: &str = ".LICENSE";
const DENY_TOML: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../deny.toml");
const SPDX_OR: &str = " OR ";
const SPDX_AND: &str = " AND ";

struct Row {
    name: String,
    spdx: String,
    wasm_sha256: String,
}

fn rows() -> Vec<Row> {
    let manifest = fs::read_to_string(Path::new(PLUGIN_DIR).join(MANIFEST)).unwrap();
    manifest
        .lines()
        .map(|line| {
            let columns: Vec<&str> = line.split('\t').collect();
            let [
                name,
                _symbol,
                _crate,
                _version,
                _crate_sha256,
                spdx,
                wasm_sha256,
                ..,
            ] = columns[..]
            else {
                panic!("{MANIFEST} row has too few columns: {line}");
            };
            Row {
                name: name.to_owned(),
                spdx: spdx.to_owned(),
                wasm_sha256: wasm_sha256.to_owned(),
            }
        })
        .collect()
}

fn parser_file(name: &str, suffix: &str) -> PathBuf {
    Path::new(PLUGIN_DIR)
        .join(PARSER_DIR)
        .join(format!("{name}{suffix}"))
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[test]
fn committed_grammars_match_the_manifest() {
    for row in rows() {
        let blob = File::open(parser_file(&row.name, GRAMMAR_SUFFIX)).unwrap();
        let wasm = zstd::decode_all(blob).unwrap();
        assert_eq!(sha256_hex(&wasm), row.wasm_sha256, "{}", row.name);
        assert!(
            parser_file(&row.name, LICENSE_SUFFIX).is_file(),
            "{} has no license",
            row.name
        );
    }
}

#[test]
fn grammar_licenses_are_allowed() {
    let deny: toml::Value = toml::from_str(&fs::read_to_string(DENY_TOML).unwrap()).unwrap();
    let allowed: BTreeSet<&str> = deny["licenses"]["allow"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap())
        .collect();
    for row in rows() {
        for id in row.spdx.split(SPDX_OR).flat_map(|id| id.split(SPDX_AND)) {
            assert!(
                allowed.contains(id),
                "{}: {id} is not in deny.toml",
                row.name
            );
        }
    }
}

#[test]
fn parser_dir_holds_exactly_the_manifest() {
    let committed: BTreeSet<String> = fs::read_dir(Path::new(PLUGIN_DIR).join(PARSER_DIR))
        .unwrap()
        .filter_map(|entry| {
            let file_name = entry.unwrap().file_name().into_string().unwrap();
            file_name.strip_suffix(GRAMMAR_SUFFIX).map(str::to_owned)
        })
        .collect();
    let listed: BTreeSet<String> = rows().into_iter().map(|row| row.name).collect();
    assert_eq!(committed, listed);
}
