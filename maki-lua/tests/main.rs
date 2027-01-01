//! All integration tests of this crate in one binary. Each file as a binary of its own
//! would compile the same generics and link all of maki-lua once per file.

mod background_move;
mod background_task;
mod bash_background;
mod batch_policy;
mod code_execution_policy;
mod code_of_a_host;
mod common;
mod compaction_plugin;
mod events_slots;
mod languages_grammars;
mod output_capture;
mod plugin_host;
mod programmatic_output;
mod provider_plugin;
mod provider_replay;
mod real_plugins_restore;
mod session_move;
mod spec;
mod task_policy;
mod task_stop;
mod treesitter_compat;
mod uv_api;
mod wasm_grammar;

use std::fs;
use std::path::Path;

const TESTS_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests");
const THIS_FILE: &str = include_str!("main.rs");

/// The files above are listed by hand, so a new one would otherwise never run.
#[test]
fn every_test_file_is_in_this_binary() {
    let missing: Vec<String> = fs::read_dir(TESTS_DIR)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| is_module(path))
        .filter_map(|path| Some(path.file_stem()?.to_str()?.to_owned()))
        .filter(|name| !THIS_FILE.contains(&format!("\nmod {name};")))
        .collect();
    assert!(missing.is_empty(), "no `mod` in main.rs for {missing:?}");
}

fn is_module(path: &Path) -> bool {
    path.join("mod.rs").exists()
        || path.extension().is_some_and(|ext| ext == "rs") && !path.ends_with("main.rs")
}
