//! Wasm grammars the way a language pack ships them: a package adds one with
//! `maki.treesitter.language.add`, parses with it, and routes `index` to it.

use std::collections::HashMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::Arc;

use maki_agent::AgentMode;
use maki_agent::tools::ToolRegistry;
use maki_agent::tools::test_support::stub_ctx;
use maki_config::PluginsConfig;
use maki_lua::test_support::{
    BUNDLED_LANG_ERR, BUNDLED_PATH_PREFIX, GRAMMAR_NOT_FOUND_ERR, LANG_NOT_FOUND_ERR,
    NO_PACK_DIR_ERR, PACK_PATH_ESCAPE_ERR, PERMISSION_DENIED, load_source_as_bundled, runtime,
};
use maki_lua::{Permission, PluginError, PluginHost, PluginPermissions};
use maki_providers::test_support::isolated_home;
use serde_json::json;
use tempfile::TempDir;
use test_case::test_case;

const FIXTURE_OK: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/wasm/fixture_ok.wasm"
);
const FIXTURE_SYMBOL: &str = "fixture";
const FIXTURE_SOURCE: &str = "ab ! cd";
const FIXTURE_ROOT: &str = "source_file";
const LANG: &str = "fixture_lang";
const GRAMMAR_FILE: &str = "grammar.wasm";
const PACKAGE: &str = "fixture_pack";
const ENTRYPOINT: &str = "plugin/main.lua";
const INDEX_TOOL: &str = "index";
const INDEXED_FILE: &str = "a.fx";
/// What the layer's `extract` makes of the fixture source: two words and a bang.
const EXTRACTED: &str = "words 3";
const UNKNOWN_LANG: &str = "unknown_lang_xyz";
const SUB_DIR: &str = "sub";
#[cfg(unix)]
const LINK_FILE: &str = "link.wasm";
const MISSING_FILE: &str = "missing.wasm";
const MISSING_DIR: &str = "missing";
/// Stands for the fixture grammar in a directory next to the pack.
const OUTSIDE_MARK: &str = "@OUTSIDE@";
/// Stands for a path that leaves the pack, enters the dir next to it, and
/// climbs back to the pack's own grammar through a subdir that exists there.
const CLIMB_EXISTING_MARK: &str = "@CLIMB_EXISTING@";
/// The same climb through a subdir that does not exist.
const CLIMB_MISSING_MARK: &str = "@CLIMB_MISSING@";
const UNSUPPORTED_FX: &str = "Unsupported file type: .fx";
const LANGUAGES_PLUGIN: &str = "languages";
const OTHER_BUILTIN: &str = "index";
const HTML_LANG: &str = "html";
/// The html grammar under a name no built-in plugin ships, so any caller may
/// try it and only the path decides.
const HTML_ALIAS: &str = "html_alias";
const HTML_GRAMMAR: &str = "grammars/html.wasm.zst";
const MISSING_GRAMMAR: &str = "grammars/nope.wasm.zst";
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
const SHADOWED_MODULE: &str = "languages";
const SHADOWED_MODULE_FILE: &str = "lua/languages/init.lua";
const OWN_MODULE_MARK: &str = "the pack's own languages module";
const SHARED_MODULE: &str = "maki.truncate";
/// Shipped by `languages` and loaded by no other test here, so a name binds
/// only where its own test says.
const RUBY_LANG: &str = "ruby";
const ZIG_LANG: &str = "zig";
/// Its grammar exports `tree_sitter_clojure_orchard`, so loading it by name
/// alone proves the symbol is found in the grammar.
const CLOJURE_LANG: &str = "clojure";
const CLOJURE_GRAMMAR: &str = "grammars/clojure.wasm.zst";
const CLOJURE_SOURCE: &str = "(defn inc2 [x] (+ x 2))\n";

/// Routes `.fx` files to the pack's own grammar, adding it under `@LANG@` on
/// the first one, the way the language pack docs do.
const FX_PACK_SRC: &str = r#"
local spec

maki.api.set_slot("index.languages", function(prev, file, U)
  if file.ext ~= "fx" then
    return prev(file, U)
  end
  if not spec then
    local ok, err = maki.treesitter.language.add("@LANG@", {
      path = assert(maki.pack.path("@GRAMMAR@")),
      symbol_name = "@SYMBOL@",
    })
    if not ok then
      return nil, err
    end
    spec = {
      version = 1,
      parser = "@LANG@",
      extract = function(_, root)
        return "words " .. root:named_child_count() .. "\n"
      end,
    }
  end
  return { spec }
end)
"#;

fn registry() -> Arc<ToolRegistry> {
    Arc::new(ToolRegistry::new())
}

fn permissions(fs_read: bool) -> PluginPermissions {
    let mut permissions = PluginPermissions::denied();
    permissions.set(Permission::FsRead, fs_read);
    permissions
}

/// A package directory with {src} as its one entrypoint and the fixture
/// grammar at its root.
fn pack(src: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    let entrypoint = dir.path().join(ENTRYPOINT);
    fs::create_dir_all(entrypoint.parent().unwrap()).unwrap();
    fs::write(entrypoint, src).unwrap();
    fs::copy(FIXTURE_OK, dir.path().join(GRAMMAR_FILE)).unwrap();
    dir
}

fn load(host: &PluginHost, pack: &TempDir, fs_read: bool) -> Result<(), PluginError> {
    host.load_package(
        PACKAGE,
        pack.path(),
        permissions(fs_read),
        Default::default(),
    )
}

/// A pack that adds the grammar at `sub/../{rel}` and parses with it. The
/// detour through `sub` is there because `maki.pack.path` refuses `..`, and
/// `add` must not. The marks in {rel} reach into a dir next to the pack,
/// which holds a copy of the grammar and a `sub` dir. Returns the pack and
/// that dir, which must outlive the load.
fn pack_adding(rel: &str) -> (TempDir, TempDir) {
    let outside = TempDir::new().unwrap();
    fs::copy(FIXTURE_OK, outside.path().join(GRAMMAR_FILE)).unwrap();
    fs::create_dir(outside.path().join(SUB_DIR)).unwrap();
    let pack = pack("");
    fs::create_dir(pack.path().join(SUB_DIR)).unwrap();
    let name = |dir: &TempDir| dir.path().file_name().unwrap().to_str().unwrap().to_owned();
    let (outside_name, pack_name) = (name(&outside), name(&pack));
    let climb = |via: &str| format!("../{outside_name}/{via}/../../{pack_name}/{GRAMMAR_FILE}");
    let rel = rel
        .replace(OUTSIDE_MARK, &format!("../{outside_name}/{GRAMMAR_FILE}"))
        .replace(CLIMB_EXISTING_MARK, &climb(SUB_DIR))
        .replace(CLIMB_MISSING_MARK, &climb(MISSING_DIR));
    let src = format!(
        r#"
local path = assert(maki.pack.path({SUB_DIR:?})) .. "/../" .. {rel:?}
assert(maki.treesitter.language.add({LANG:?}, {{ path = path, symbol_name = {FIXTURE_SYMBOL:?} }}))
local parser = assert(maki.treesitter.get_parser({FIXTURE_SOURCE:?}, {LANG:?}))
local root = assert(parser:parse())[1]:root()
assert(root:type() == {FIXTURE_ROOT:?}, root:type())
assert(not root:has_error(), "the fixture source parsed with errors")
"#
    );
    fs::write(pack.path().join(ENTRYPOINT), src).unwrap();
    (pack, outside)
}

/// Every default builtin, with `languages` left out when it is not enabled.
fn builtins_host(languages_enabled: bool) -> PluginHost {
    let mut host = PluginHost::new(registry()).unwrap();
    let mut config = PluginsConfig::from_plugins(HashMap::new());
    if !languages_enabled {
        config.names.retain(|name| name != LANGUAGES_PLUGIN);
    }
    host.load_builtins(&config).unwrap();
    host
}

fn assert_load(pack: &TempDir, fs_read: bool, expected_err: Option<&str>) {
    let host = PluginHost::new(registry()).unwrap();

    assert_outcome(load(&host, pack, fs_read), expected_err);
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

#[test_case(GRAMMAR_FILE, false, None ; "inside_needs_no_grant")]
#[test_case(OUTSIDE_MARK, false, Some(PERMISSION_DENIED) ; "outside_needs_fs_read")]
#[test_case(OUTSIDE_MARK, true, None ; "outside_with_fs_read")]
#[test_case(MISSING_FILE, false, Some(PERMISSION_DENIED) ; "missing_is_denied_like_outside")]
#[test_case(MISSING_FILE, true, Some(GRAMMAR_NOT_FOUND_ERR) ; "missing_with_fs_read_is_not_found")]
#[test_case(CLIMB_EXISTING_MARK, false, None ; "climb_back_through_existing_dir")]
#[test_case(CLIMB_MISSING_MARK, false, None ; "climb_back_through_missing_dir_answers_the_same")]
fn add_grammar(rel: &str, fs_read: bool, expected_err: Option<&str>) {
    let _home = isolated_home();
    let (pack, _outside) = pack_adding(rel);

    assert_load(&pack, fs_read, expected_err);
}

#[cfg(unix)]
#[test_case(false, None ; "staying_inside")]
#[test_case(true, Some(PERMISSION_DENIED) ; "leading_out")]
fn ungranted_add_follows_symlink(leads_out: bool, expected_err: Option<&str>) {
    let _home = isolated_home();
    let (pack, outside) = pack_adding(LINK_FILE);
    let target_dir = if leads_out {
        outside.path()
    } else {
        pack.path()
    };
    symlink(target_dir.join(GRAMMAR_FILE), pack.path().join(LINK_FILE)).unwrap();

    assert_load(&pack, false, expected_err);
}

#[test_case(UNKNOWN_LANG ; "unknown")]
#[test_case("c-sharp" ; "invalid_name")]
fn add_without_path_answers_not_found(lang: &str) {
    let src = format!(
        r#"
local ok, err = maki.treesitter.language.add({lang:?})
assert(ok == nil, "found " .. {lang:?})
assert(err == {LANG_NOT_FOUND_ERR:?} .. ": " .. {lang:?}, err)
"#
    );
    let host = PluginHost::new(registry()).unwrap();

    host.load_source("lang_lookup", &src).unwrap();
}

#[test_case("../x" ; "parent_dir")]
#[test_case("/x" ; "absolute")]
fn pack_path_refuses_escapes(rel: &str) {
    let src = format!(
        r#"
local path, err = maki.pack.path({rel:?})
assert(path == nil, "escaped to " .. tostring(path))
assert(err == {PACK_PATH_ESCAPE_ERR:?}, tostring(err))
"#
    );
    let host = PluginHost::new(registry()).unwrap();

    load(&host, &pack(&src), false).unwrap();
}

#[test]
fn pack_path_needs_a_plugin_dir() {
    let src = format!(
        r#"
local path, err = maki.pack.path({GRAMMAR_FILE:?})
assert(path == nil, "resolved to " .. tostring(path))
assert(err == {NO_PACK_DIR_ERR:?}, tostring(err))
"#
    );
    let host = PluginHost::new(registry()).unwrap();

    host.load_source("no_dir", &src).unwrap();
}

/// Adds the html grammar `languages` ships by its `builtin:` path, from the
/// built-in plugin `builtin`, or from a package when that is `None`.
#[test_case(Some(LANGUAGES_PLUGIN), HTML_GRAMMAR, false, None ; "own_grammar_needs_no_grant")]
#[test_case(Some(LANGUAGES_PLUGIN), MISSING_GRAMMAR, false, Some(GRAMMAR_NOT_FOUND_ERR) ; "own_missing_grammar_is_not_found")]
#[test_case(Some(OTHER_BUILTIN), HTML_GRAMMAR, false, Some(PERMISSION_DENIED) ; "other_builtin_needs_fs_read")]
#[test_case(None, HTML_GRAMMAR, false, Some(PERMISSION_DENIED) ; "package_needs_fs_read")]
#[test_case(None, HTML_GRAMMAR, true, Some(GRAMMAR_NOT_FOUND_ERR) ; "package_never_reaches_embedded_bytes")]
fn add_builtin_grammar(
    builtin: Option<&str>,
    rel: &str,
    fs_read: bool,
    expected_err: Option<&str>,
) {
    let _home = isolated_home();
    let path = format!("{BUNDLED_PATH_PREFIX}{LANGUAGES_PLUGIN}/{rel}");
    let src = format!(
        r#"
assert(maki.treesitter.language.add({HTML_ALIAS:?}, {{ path = {path:?}, symbol_name = {HTML_LANG:?} }}))
local parser = assert(maki.treesitter.get_parser({HTML_SOURCE:?}, {HTML_ALIAS:?}))
local root = assert(parser:parse())[1]:root()
assert(root:type() == {HTML_ROOT:?}, root:type())
assert(not root:has_error(), "the html source parsed with errors")
"#
    );
    let host = PluginHost::new(registry()).unwrap();

    let result = match builtin {
        Some(name) => load_source_as_bundled(&host, name, &src, permissions(fs_read)),
        None => host.load_source_with_permissions(PACKAGE, &src, permissions(fs_read)),
    };

    assert_outcome(result, expected_err);
}

/// A pack can't take a name `languages` ships, even with a grammar of its
/// own, and so can't decide what `index` gets for it.
#[test]
fn builtin_language_stays_with_its_plugin() {
    let _home = isolated_home();
    let pack_src = format!(
        r#"
local ok, err = maki.treesitter.language.add({HTML_LANG:?}, {{
  path = assert(maki.pack.path({GRAMMAR_FILE:?})),
  symbol_name = {FIXTURE_SYMBOL:?},
}})
assert(ok == nil, "a pack took a built-in plugin's language")
assert(err:find({BUNDLED_LANG_ERR:?}, 1, true), err)
"#
    );
    let owner_src = format!(
        "assert(maki.treesitter.language.add({HTML_LANG:?}, {{ path = assert(maki.pack.path({HTML_GRAMMAR:?})) }}))"
    );
    let host = PluginHost::new(registry()).unwrap();

    load(&host, &pack(&pack_src), false).unwrap();

    load_source_as_bundled(&host, LANGUAGES_PLUGIN, &owner_src, permissions(false)).unwrap();
}

/// A disabled `languages` gives its names back, so a pack can ship its own
/// grammar under one.
#[test_case(true, Some(BUNDLED_LANG_ERR) ; "owner_enabled")]
#[test_case(false, None ; "owner_disabled")]
fn builtin_language_is_reserved_while_its_plugin_is_enabled(
    languages_enabled: bool,
    expected_err: Option<&str>,
) {
    let _home = isolated_home();
    let src = format!(
        r#"
assert(maki.treesitter.language.add({RUBY_LANG:?}, {{
  path = assert(maki.pack.path({GRAMMAR_FILE:?})),
  symbol_name = {FIXTURE_SYMBOL:?},
}}))
"#
    );
    let host = builtins_host(languages_enabled);

    assert_outcome(load(&host, &pack(&src), false), expected_err);
}

/// Any plugin may load a grammar `languages` ships by its name alone, with
/// no grant. The owner's own add of that file then finds the name bound to
/// the same grammar, whichever comes first.
#[test_case(false ; "before_the_owner")]
#[test_case(true ; "after_the_owner")]
fn add_by_name_loads_a_shipped_grammar(owner_first: bool) {
    let _home = isolated_home();
    let by_name = format!(
        r#"
assert(maki.treesitter.language.add({CLOJURE_LANG:?}))
local parser = assert(maki.treesitter.get_parser({CLOJURE_SOURCE:?}, {CLOJURE_LANG:?}))
local root = assert(parser:parse())[1]:root()
assert(not root:has_error(), "the clojure source parsed with errors")
"#
    );
    let by_owner = format!(
        "assert(maki.treesitter.language.add({CLOJURE_LANG:?}, {{ path = assert(maki.pack.path({CLOJURE_GRAMMAR:?})) }}))"
    );
    let host = PluginHost::new(registry()).unwrap();
    let add_by_owner =
        || load_source_as_bundled(&host, LANGUAGES_PLUGIN, &by_owner, permissions(false));

    if owner_first {
        add_by_owner().unwrap();
    }
    host.load_source_with_permissions(PACKAGE, &by_name, permissions(false))
        .unwrap();
    if !owner_first {
        add_by_owner().unwrap();
    }
}

#[test]
fn add_by_name_skips_a_disabled_plugin() {
    let _home = isolated_home();
    let src = format!(
        r#"
local ok, err = maki.treesitter.language.add({ZIG_LANG:?})
assert(ok == nil, "a disabled plugin's grammar loaded")
assert(err == {LANG_NOT_FOUND_ERR:?} .. ": " .. {ZIG_LANG:?}, err)
"#
    );
    let host = builtins_host(false);

    host.load_source_with_permissions(PACKAGE, &src, permissions(false))
        .unwrap();
}

/// A pack copied from `languages` keeps its module layout, and must run its
/// own copy rather than the built-in one.
#[test]
fn own_module_wins_over_a_bundled_one() {
    let src = format!(
        r#"
assert(require({SHADOWED_MODULE:?}) == {OWN_MODULE_MARK:?}, "the bundled module won")
assert(require({SHARED_MODULE:?}), "shared modules stay reachable")
"#
    );
    let pack = pack(&src);
    let module = pack.path().join(SHADOWED_MODULE_FILE);
    fs::create_dir_all(module.parent().unwrap()).unwrap();
    fs::write(module, format!("return {OWN_MODULE_MARK:?}")).unwrap();
    let host = PluginHost::new(registry()).unwrap();

    load(&host, &pack, false).unwrap();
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

/// Indexes an `.fx` file with every builtin loaded plus the `.fx` pack.
fn index_fx(fs_read: bool) -> Result<String, String> {
    let reg = registry();
    let host = PluginHost::with_all_builtins(Arc::clone(&reg)).unwrap();
    let src = FX_PACK_SRC
        .replace("@LANG@", LANG)
        .replace("@GRAMMAR@", GRAMMAR_FILE)
        .replace("@SYMBOL@", FIXTURE_SYMBOL);
    let pack = pack(&src);
    load(&host, &pack, fs_read).unwrap();
    let work = TempDir::new().unwrap();
    let file = work.path().join(INDEXED_FILE);
    fs::write(&file, FIXTURE_SOURCE).unwrap();
    index(&reg, &file)
}

#[test]
fn index_uses_a_pack_language() {
    let _home = isolated_home();

    let output = index_fx(true).expect("index failed");

    assert!(output.contains(EXTRACTED), "{output}");
}

#[test]
fn ungranted_layer_is_skipped() {
    let _home = isolated_home();

    let err = index_fx(false).expect_err("an unentitled layer must not route .fx");

    assert!(err.starts_with(UNSUPPORTED_FX), "{err}");
}

/// The built-in `languages` plugin answers through the real `index` tool,
/// routed by extension and by file name.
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
