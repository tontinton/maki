//! Wasm grammars the way a language pack ships them: a package puts one in
//! `parser/`, adds it with `maki.treesitter.language.add`, parses with it,
//! and routes `index` to it.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use maki_agent::AgentMode;
use maki_agent::tools::ToolRegistry;
use maki_agent::tools::test_support::stub_ctx;
use maki_config::PluginsConfig;
use maki_lua::test_support::{
    BUILT_IN_ERR, BUILTIN_SHIPS_ERR, GRAMMAR_NEEDS_RUN_ERR, GRAMMAR_NOT_FOUND_ERR,
    LANG_NOT_FOUND_ERR, PERMISSION_DENIED, runtime,
};
use maki_lua::{Permission, PluginError, PluginHost, PluginPermissions};
use maki_providers::plugin;
use maki_providers::test_support::isolated_home;
use serde_json::json;
use tempfile::TempDir;
use test_case::test_case;

const FIXTURE_OK: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/wasm/fixture_ok.wasm"
);
const FIXTURE_TRAP: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/wasm/fixture_trap.wasm"
);
const MISSING_GRAMMAR: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/wasm/missing.wasm"
);
const FIXTURE_SOURCE: &str = "ab ! cd";
const FIXTURE_ROOT: &str = "source_file";
/// The fixture grammar exports one language under another name, so adding
/// it as this one also proves its symbol is found without `symbol_name`.
const LANG: &str = "fx";
const FILETYPE: &str = "fx_filetype";
/// The fixture source, split where the `word` captures start and end.
const HIGHLIGHTED: &str = "ab| ! |cd";
const PARSER_DIR: &str = "parser";
const GRAMMAR_SUFFIX: &str = ".wasm";
const PACKAGE: &str = "fixture_pack";
const ENTRYPOINT: &str = "plugin/main.lua";
const INDEX_TOOL: &str = "index";
const INDEXED_FILE: &str = "a.fx";
const UNKNOWN_LANG: &str = "unknown_lang_xyz";
const INVALID_LANG: &str = "c-sharp";
const UNSUPPORTED_FX: &str = "Unsupported file type: .fx";
const LANGUAGES_PLUGIN: &str = "languages";
const HTML_LANG: &str = "html";
const HTML_ROOT: &str = "document";
const HTML_FILE: &str = "page.html";
const HTML_SOURCE: &str = r#"<html>
<body>
  <div id="myId" class="cls1 cls2">
    <section class="intro">
      <p>Text</p>
    </section>
  </div>
</body>
</html>
"#;
const HTML_NEEDLE: &str = "<div#myId.cls1.cls2>";
const MAKE_FILE: &str = "Makefile";
const MAKE_SOURCE: &str = "build: src/main.rs\n\tcargo build --release\n\tstrip target/release/bin\n\ninstall: build\n\tcp target/release/bin /usr/local/bin\n";
const MAKE_NEEDLE: &str = "install: [5-6]";
const RUST_LANG: &str = "rust";
const LOOKUP_PLUGIN: &str = "lang_lookup";
const EMPTY_SRC: &str = "";
const FAILING_SRC: &str = "error('the load fails')";
const LANG_MARK: &str = "@LANG@";
const SPEC_MARK: &str = "@SPEC@";

/// Routes `.fx` files to the pack's own grammar, adding it by name on the
/// first one, after whatever the lower layers answer, the way the language
/// pack docs do.
const FX_PACK_SRC: &str = r#"
local SPEC = @SPEC@

maki.api.set_slot("index.languages", function(prev, file)
  local specs, err = prev(file)
  specs = specs or { err }
  if file.ext == "fx" then
    local ok, add_err = maki.treesitter.language.add("@LANG@")
    table.insert(specs, ok and SPEC or add_err)
  end
  return specs
end)
"#;
const EXTRACT_SPEC: &str = r#"{
  version = 1,
  parser = "@LANG@",
  extract = function(_, root)
    return "words " .. root:named_child_count() .. "\n"
  end,
}"#;
/// What `EXTRACT_SPEC` makes of the fixture source: two words and a bang.
const EXTRACTED: &str = "words 3";
const QUERY_SPEC: &str = r#"{
  version = 1,
  parser = "@LANG@",
  import_separator = ".",
  scopes = { source_file = true },
  query = [[((word) @name @definition.function (#set! suffix "()"))]],
}"#;
/// The last word of the fixture source, as `QUERY_SPEC` words a function.
const QUERIED: &str = "cd()";

fn registry() -> Arc<ToolRegistry> {
    Arc::new(ToolRegistry::new())
}

fn permissions(granted: &[Permission]) -> PluginPermissions {
    let mut permissions = PluginPermissions::denied();
    for &permission in granted {
        permissions.set(permission, true);
    }
    permissions
}

/// A package directory with {src} as its one entrypoint, shipping the
/// fixture grammar as `parser/{lang}.wasm`.
fn pack(src: &str, lang: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    let entrypoint = dir.path().join(ENTRYPOINT);
    fs::create_dir_all(entrypoint.parent().unwrap()).unwrap();
    fs::write(entrypoint, src).unwrap();
    let parser_dir = dir.path().join(PARSER_DIR);
    fs::create_dir(&parser_dir).unwrap();
    fs::copy(
        FIXTURE_OK,
        parser_dir.join(format!("{lang}{GRAMMAR_SUFFIX}")),
    )
    .unwrap();
    dir
}

fn load(host: &PluginHost, pack: &TempDir, granted: &[Permission]) -> Result<(), PluginError> {
    host.load_package(
        PACKAGE,
        pack.path(),
        permissions(granted),
        Default::default(),
    )
}

/// Lua that adds {lang} with {opts} and checks a parse of the fixture source
/// has {root} at the top.
fn add_and_parse(lang: &str, opts: &str, root: &str) -> String {
    format!(
        r#"
assert(maki.treesitter.language.add({lang:?}, {opts}))
local parser = assert(maki.treesitter.get_parser({FIXTURE_SOURCE:?}, {lang:?}))
local root = assert(parser:parse())[1]:root()
assert(root:type() == {root:?}, root:type())
"#
    )
}

/// Every default builtin, with `languages` left out when it is not enabled.
/// A new generation like the one `/reload` builds: the provider window opens
/// afresh, so the builtins re-register what an earlier host declared.
fn builtins_host(languages_enabled: bool) -> PluginHost {
    plugin::begin_load();
    let mut host = PluginHost::new(registry()).unwrap();
    let mut config = PluginsConfig::from_plugins(HashMap::new());
    if !languages_enabled {
        config.names.retain(|name| name != LANGUAGES_PLUGIN);
    }
    host.load_builtins(&config).unwrap();
    host
}

fn assert_outcome(result: Result<(), PluginError>, expected_err: Option<&str>) {
    match expected_err {
        None => result.unwrap(),
        Some(expected) => {
            let err = result.expect_err("the grammar loaded").to_string();
            assert!(err.contains(expected), "{err}");
        }
    }
}

/// A grammar is native code, so the pack that ships it must hold `run`,
/// whoever asks for it by name.
#[test_case(&[Permission::Run], None ; "with_run")]
#[test_case(&[], Some(GRAMMAR_NEEDS_RUN_ERR) ; "without_run")]
fn add_by_name_from_a_pack(granted: &[Permission], expected_err: Option<&str>) {
    let _home = isolated_home();
    let pack = pack(&add_and_parse(LANG, "nil", FIXTURE_ROOT), LANG);
    let host = PluginHost::new(registry()).unwrap();

    assert_outcome(load(&host, &pack, granted), expected_err);
}

#[test_case(LANG, MISSING_GRAMMAR, &[], false, Some(PERMISSION_DENIED) ; "needs_run")]
#[test_case(LANG, MISSING_GRAMMAR, &[Permission::Run], false, Some(GRAMMAR_NOT_FOUND_ERR) ; "missing_file")]
#[test_case(LANG, FIXTURE_OK, &[Permission::Run], false, None ; "loads_with_run")]
#[test_case(RUST_LANG, MISSING_GRAMMAR, &[Permission::Run], false, Some(BUILT_IN_ERR) ; "compiled_in_name_before_path")]
#[test_case(HTML_LANG, MISSING_GRAMMAR, &[Permission::Run], true, Some(BUILTIN_SHIPS_ERR) ; "builtin_name_before_path")]
#[test_case(HTML_LANG, FIXTURE_OK, &[Permission::Run], true, Some(BUILTIN_SHIPS_ERR) ; "builtin_keeps_its_language")]
#[test_case(HTML_LANG, FIXTURE_OK, &[Permission::Run], false, None ; "disabled_builtin_frees_its_language")]
fn explicit_path(
    lang: &str,
    path: &str,
    granted: &[Permission],
    languages_enabled: bool,
    expected_err: Option<&str>,
) {
    let _home = isolated_home();
    let opts = format!("{{ path = {path:?} }}");
    let pack = pack(&add_and_parse(lang, &opts, FIXTURE_ROOT), LANG);
    let host = builtins_host(languages_enabled);

    assert_outcome(load(&host, &pack, granted), expected_err);
}

/// Lua that gives the grammar at {path} a highlights query, then checks how
/// `maki.ui.highlight` splits the fixture source into spans.
fn highlight_spans(path: &str, opts: &str, expected: &str) -> String {
    format!(
        r#"
assert(maki.treesitter.language.add({LANG:?}, {{ path = {path:?} }}))
assert(maki.treesitter.query.set({LANG:?}, "highlights", "(word) @comment"))
maki.treesitter.language.register({LANG:?}, {FILETYPE:?})
local lines = maki.ui.highlight({FIXTURE_SOURCE:?}, {FILETYPE:?}, {opts})
assert(#lines == 1, "lines: " .. #lines)
local texts = {{}}
for _, span in ipairs(lines[1]) do
  table.insert(texts, span[1])
end
local got = table.concat(texts, "|")
assert(got == {expected:?}, got)
"#
    )
}

/// A grammar that fails to parse leaves the text whole, the way syntect
/// shows a language it doesn't know.
#[test_case(FIXTURE_OK, "nil", HIGHLIGHTED ; "whole")]
#[test_case(FIXTURE_OK, "{ prefix = 'ab' }", HIGHLIGHTED ; "after_a_prefix")]
#[test_case(FIXTURE_OK, "{ independent = true }", HIGHLIGHTED ; "independent_lines")]
#[test_case(FIXTURE_TRAP, "nil", FIXTURE_SOURCE ; "falls_back_when_the_parse_fails")]
fn highlight_uses_a_wasm_grammar(path: &str, opts: &str, expected: &str) {
    let _home = isolated_home();
    let pack = pack(&highlight_spans(path, opts, expected), LANG);
    let host = PluginHost::new(registry()).unwrap();

    load(&host, &pack, &[Permission::Run]).unwrap();
}

/// Chat renders code blocks synchronously, where a looping scanner could not
/// be stopped, so it must never parse with a Wasm grammar.
#[test]
fn chat_code_blocks_skip_wasm_grammars() {
    let _home = isolated_home();
    let pack = pack(&highlight_spans(FIXTURE_OK, "nil", HIGHLIGHTED), LANG);
    let host = PluginHost::new(registry()).unwrap();
    load(&host, &pack, &[Permission::Run]).unwrap();

    let block = maki_highlight::highlight_block(LANG, FIXTURE_SOURCE);

    assert_eq!(block[0].len(), 1, "{block:?}");
}

/// `/reload` builds a fresh host, which binds names afresh: with `languages`
/// enabled its html grammar answers before the pack's, and once disabled the
/// same pack gets its own.
#[test]
fn fresh_host_rebinds() {
    let _home = isolated_home();

    for (languages_enabled, root) in [(true, HTML_ROOT), (false, FIXTURE_ROOT)] {
        let pack = pack(&add_and_parse(HTML_LANG, "nil", root), HTML_LANG);
        let host = builtins_host(languages_enabled);

        load(&host, &pack, &[Permission::Run]).unwrap();
    }
}

/// Lua that adds {lang} by name and checks it is not found.
fn add_not_found(lang: &str) -> String {
    format!(
        r#"
local ok, err = maki.treesitter.language.add({lang:?})
assert(ok == nil, "found " .. {lang:?})
assert(err == {LANG_NOT_FOUND_ERR:?} .. ": " .. {lang:?}, err)
"#
    )
}

#[test_case(UNKNOWN_LANG ; "unknown")]
#[test_case(INVALID_LANG ; "invalid_name")]
fn add_without_path_answers_not_found(lang: &str) {
    let host = PluginHost::new(registry()).unwrap();

    host.load_source(LOOKUP_PLUGIN, &add_not_found(lang))
        .unwrap();
}

/// A pack's grammar is found only while the pack is loaded, so neither a
/// failed load nor an unload leaves it for another plugin to add.
#[test_case(true ; "failed_load")]
#[test_case(false ; "unload")]
fn gone_pack_ships_no_grammar(load_fails: bool) {
    let _home = isolated_home();
    let src = if load_fails { FAILING_SRC } else { EMPTY_SRC };
    let pack = pack(src, LANG);
    let host = PluginHost::new(registry()).unwrap();

    let loaded = load(&host, &pack, &[Permission::Run]);
    if load_fails {
        loaded.unwrap_err();
    } else {
        loaded.unwrap();
        host.unload(PACKAGE).unwrap();
    }

    host.load_source(LOOKUP_PLUGIN, &add_not_found(LANG))
        .unwrap();
}

fn index(reg: &ToolRegistry, path: &Path) -> Result<String, String> {
    let entry = reg.get(INDEX_TOOL).expect("index is a builtin");
    let invocation = entry
        .tool
        .parse(&json!({ "path": path.to_str().unwrap() }))
        .expect("index input");
    runtime()
        .block_on(invocation.execute(&stub_ctx(&AgentMode::Build)))
        .output
        .map(|output| output.as_text())
}

/// Indexes an `.fx` file with every builtin loaded plus the `.fx` pack
/// answering with {spec}.
fn index_fx(spec: &str, granted: &[Permission]) -> Result<String, String> {
    let reg = registry();
    let host = PluginHost::with_all_builtins(Arc::clone(&reg)).unwrap();
    let src = FX_PACK_SRC
        .replace(SPEC_MARK, spec)
        .replace(LANG_MARK, LANG);
    let pack = pack(&src, LANG);
    load(&host, &pack, granted).unwrap();
    let work = TempDir::new().unwrap();
    let file = work.path().join(INDEXED_FILE);
    fs::write(&file, FIXTURE_SOURCE).unwrap();
    index(&reg, &file)
}

/// The layer needs `fs_read` to be asked at all, and the grammar `run` to
/// load. A failed add is the layer's answer, shown when nothing indexes.
#[test_case(EXTRACT_SPEC, &[Permission::FsRead, Permission::Run], Ok(EXTRACTED) ; "extract_spec")]
#[test_case(QUERY_SPEC, &[Permission::FsRead, Permission::Run], Ok(QUERIED) ; "query_spec")]
#[test_case(EXTRACT_SPEC, &[Permission::Run], Err(UNSUPPORTED_FX) ; "ungranted_layer_is_skipped")]
#[test_case(EXTRACT_SPEC, &[Permission::FsRead], Err(GRAMMAR_NEEDS_RUN_ERR) ; "grammar_without_run_is_reported")]
fn index_uses_a_pack_language(spec: &str, granted: &[Permission], expected: Result<&str, &str>) {
    let _home = isolated_home();

    match (index_fx(spec, granted), expected) {
        (Ok(output), Ok(needle)) | (Err(output), Err(needle)) => {
            assert!(output.contains(needle), "{output}")
        }
        (got, _) => panic!("expected {expected:?}, got {got:?}"),
    }
}

/// The built-in `languages` plugin answers through the real `index` tool,
/// routed by extension and by file name, from its own `parser/` dir.
#[test_case(HTML_FILE, HTML_SOURCE, HTML_NEEDLE ; "html_by_extension")]
#[test_case(MAKE_FILE, MAKE_SOURCE, MAKE_NEEDLE ; "make_by_file_name")]
fn index_uses_a_builtin_wasm_language(file_name: &str, source: &str, needle: &str) {
    let _home = isolated_home();
    let reg = registry();
    let _host = PluginHost::with_all_builtins(Arc::clone(&reg)).unwrap();
    let work = TempDir::new().unwrap();
    let file = work.path().join(file_name);
    fs::write(&file, source).unwrap();

    let output = index(&reg, &file).expect("index failed");

    assert!(output.contains(needle), "{output}");
}
