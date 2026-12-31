use std::fs;
use std::sync::Arc;

use maki_agent::tools::ToolRegistry;
use maki_lua::PluginHost;
use maki_lua::test_support::{BundledLoad, load_source_as_bundled};
use test_case::test_case;

const LANGUAGES_PLUGIN: &str = "languages";
/// The languages specs run on index's test helpers.
const LANGUAGES_ALSO_REQUIRES: &[&str] = &["index"];
const LANGUAGES_HARNESS: &str = r#"require("tests.harness")"#;
const REPORT: &str = r#"require("maki.test_helpers").report()"#;
const LANG_SPEC_DIR: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../plugins/languages/tests/lang"
);
const THIS_FILE: &str = include_str!("spec.rs");

#[test_case("completion", include_str!("../../plugins/completion/tests/spec.lua") ; "completion_plugin_spec")]
#[test_case("edit", include_str!("../../plugins/edit/tests/spec.lua") ; "edit_plugin_spec")]
#[test_case("index", include_str!("../../plugins/index/tests/spec.lua") ; "index_plugin_spec")]
#[test_case("lib", include_str!("../../plugins/lib/tests/spec.lua") ; "lib_spec")]
#[test_case("list", include_str!("../../plugins/list/tests/spec.lua") ; "list_plugin_spec")]
#[test_case("memory", include_str!("../../plugins/memory/tests/spec.lua") ; "memory_plugin_spec")]
#[test_case("question", include_str!("../../plugins/question/tests/spec.lua") ; "question_plugin_spec")]
#[test_case("skill", include_str!("../../plugins/skill/tests/spec.lua") ; "skill_plugin_spec")]
#[test_case("task", include_str!("../../plugins/task/tests/spec.lua") ; "task_plugin_spec")]
#[test_case("reverse_search", include_str!("../../plugins/reverse_search/tests/spec.lua") ; "reverse_search_plugin_spec")]
#[test_case("thinking", include_str!("../../plugins/thinking/tests/spec.lua") ; "thinking_plugin_spec")]
#[test_case("view_image", include_str!("../../plugins/view_image/tests/spec.lua") ; "view_image_plugin_spec")]
#[test_case("websearch", include_str!("../../plugins/websearch/tests/spec.lua") ; "websearch_plugin_spec")]
#[test_case("write", include_str!("../../plugins/write/tests/spec.lua") ; "write_plugin_spec")]
fn plugin_spec(name: &str, spec: &str) {
    let host = PluginHost::new(Arc::new(ToolRegistry::new())).unwrap();
    load_source_as_bundled(&host, name, spec, BundledLoad::default())
        .unwrap_or_else(|e| panic!("{name} spec failed:\n{e}"));
}

/// One case per language, so each cold Wasm compile gets its own test slot.
#[test_case("routes" ; "routes")]
#[test_case("lang.bazel" ; "lang_bazel")]
#[test_case("lang.clojure" ; "lang_clojure")]
#[test_case("lang.containerfile" ; "lang_containerfile")]
#[test_case("lang.css" ; "lang_css")]
#[test_case("lang.dart" ; "lang_dart")]
#[test_case("lang.elixir" ; "lang_elixir")]
#[test_case("lang.gleam" ; "lang_gleam")]
#[test_case("lang.hcl" ; "lang_hcl")]
#[test_case("lang.html" ; "lang_html")]
#[test_case("lang.kotlin" ; "lang_kotlin")]
#[test_case("lang.make" ; "lang_make")]
#[test_case("lang.nix" ; "lang_nix")]
#[test_case("lang.ruby" ; "lang_ruby")]
#[test_case("lang.scala" ; "lang_scala")]
#[test_case("lang.sql" ; "lang_sql")]
#[test_case("lang.swift" ; "lang_swift")]
#[test_case("lang.v" ; "lang_v")]
#[test_case("lang.zig" ; "lang_zig")]
fn languages_plugin_spec(module: &str) {
    let host = PluginHost::new(Arc::new(ToolRegistry::new())).unwrap();
    let source = format!("{LANGUAGES_HARNESS}\nrequire(\"tests.{module}\")\n{REPORT}");
    load_source_as_bundled(
        &host,
        LANGUAGES_PLUGIN,
        &source,
        BundledLoad {
            also_requires: LANGUAGES_ALSO_REQUIRES,
            ..BundledLoad::default()
        },
    )
    .unwrap_or_else(|e| panic!("{LANGUAGES_PLUGIN} {module} spec failed:\n{e}"));
}

/// The cases above are listed by hand, so a new `tests/lang/<x>.lua` would
/// otherwise never run.
#[test]
fn every_language_spec_has_a_case() {
    let missing: Vec<String> = fs::read_dir(LANG_SPEC_DIR)
        .unwrap()
        .filter_map(|entry| {
            let stem = entry.unwrap().path().file_stem()?.to_str()?.to_owned();
            let case = format!("\"lang.{stem}\"");
            (!THIS_FILE.contains(&case)).then_some(stem)
        })
        .collect();

    assert!(
        missing.is_empty(),
        "no languages_plugin_spec case for {missing:?}"
    );
}
