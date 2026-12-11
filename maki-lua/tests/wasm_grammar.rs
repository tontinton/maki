//! Wasm grammars the way a language pack ships them: a package adds one with
//! `maki.treesitter.language.add`, parses with it, and routes `index` to it.

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::Arc;

use maki_agent::AgentMode;
use maki_agent::tools::ToolRegistry;
use maki_agent::tools::test_support::stub_ctx;
use maki_lua::test_support::{
    GRAMMAR_NOT_FOUND_ERR, LANG_NOT_FOUND_ERR, NO_PACK_DIR_ERR, PACK_PATH_ESCAPE_ERR,
    PERMISSION_DENIED, runtime,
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

fn assert_load(pack: &TempDir, fs_read: bool, expected_err: Option<&str>) {
    let host = PluginHost::new(registry()).unwrap();

    let result = load(&host, pack, fs_read);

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
