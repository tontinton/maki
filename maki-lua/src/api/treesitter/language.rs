use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use libloading::{Library, Symbol};
use maki_lua_macro::{lua_fn, lua_table};
use mlua::{Lua, Table, Value as LuaValue};
use tree_sitter::{LANGUAGE_VERSION, Language as TsLanguage, MIN_COMPATIBLE_LANGUAGE_VERSION};
use tree_sitter_language::LanguageFn;

use crate::api::fs::make_absolute;
use crate::api::util::convert::TableExt;
use crate::api::util::pair::{Pair, err_pair, try_pair};
use crate::language::Language;
use crate::plugin_permissions::{Permission, PluginPermissions, require};

const SYMBOL_PREFIX: &str = "tree_sitter_";
const LANGUAGE_NOT_FOUND: &str = "language not found";
const LOAD_FAILED: &str = "cannot load";
const BUILT_IN: &str = "is built in, so maki parses it with its own grammar";
const ALREADY_LOADED: &str = "is already loaded from";

type LanguageConstructor = unsafe extern "C" fn() -> *const ();

/// Grammars `add` loaded from a path. Process wide, like the libraries behind them.
static LOADED: LazyLock<Mutex<HashMap<String, Loaded>>> = LazyLock::new(Mutex::default);

struct Loaded {
    path: PathBuf,
    language: TsLanguage,
}

struct LangRegistry {
    lang_to_filetypes: HashMap<String, Vec<String>>,
    filetype_to_lang: HashMap<String, String>,
}

/// Registers {lang} for use with tree-sitter. Like `vim.treesitter.language.add`.
/// Without a `path` it confirms a grammar is available. With one it loads a
/// compiled parser, such as one a distro package, nvim-treesitter or Helix
/// installed, for every plugin until maki exits. That runs native code, so it
/// needs the `run` permission. A built-in language cannot be replaced, and a
/// name stays bound to the first path loaded for it.
///
/// @param lang string Language name, e.g. `"rust"`.
/// @param opts table? Options table:
///   - path (string): parser library to load, e.g. `"/usr/lib/tree_sitter/vim.so"`.
///   - symbol_name (string): constructor to call. Default `tree_sitter_{lang}`.
/// @return (boolean?, string?) `true`, or nil plus an error if {lang} is unknown or fails to load.
/// @example
/// if not maki.treesitter.language.add("lua") then return end
/// maki.treesitter.language.add("vim", { path = "/usr/lib/tree_sitter/vim.so" })
#[lua_fn]
fn add(
    lua: &Lua,
    #[ctx] grants: PluginPermissions,
    lang: String,
    opts: Option<Table>,
) -> mlua::Result<Pair<bool>> {
    let opt = |key| opts.as_ref().map(|o| o.opt::<String>(key)).transpose();
    let Some(path) = opt("path")?.flatten() else {
        if resolve_language(&lang).is_none() {
            return Ok(err_pair(format!("{LANGUAGE_NOT_FOUND}: {lang}")));
        }
        return Ok((Some(true), None));
    };
    require(lua, &grants, Permission::Run)?;
    if Language::from_name(&lang).is_some() {
        return Ok(err_pair(format!("{lang} {BUILT_IN}")));
    }
    let path = try_pair!(make_absolute(&path));
    let symbol = opt("symbol_name")?
        .flatten()
        .unwrap_or_else(|| format!("{SYMBOL_PREFIX}{lang}"));
    let mut loaded = LOADED
        .lock()
        .map_err(|_| mlua::Error::runtime("grammar registry lock poisoned"))?;
    match loaded.entry(lang) {
        Entry::Occupied(entry) if entry.get().path != path => {
            return Ok(err_pair(format!(
                "{} {ALREADY_LOADED} {}",
                entry.key(),
                entry.get().path.display()
            )));
        }
        Entry::Occupied(_) => {}
        Entry::Vacant(slot) => {
            let language = try_pair!(load_grammar(&path, &symbol));
            tracing::info!(
                lang = slot.key(),
                path = %path.display(),
                abi = language.abi_version(),
                "loaded tree-sitter grammar"
            );
            slot.insert(Loaded { path, language });
        }
    }
    Ok((Some(true), None))
}

fn load_grammar(path: &Path, symbol: &str) -> Result<TsLanguage, String> {
    let display = path.display();
    // SAFETY: loading runs the library's initializers, which `run` already trusts.
    let library =
        unsafe { Library::new(path) }.map_err(|e| format!("{LOAD_FAILED} {display}: {e}"))?;
    let language = {
        // SAFETY: tree-sitter grammars export their constructor with this signature.
        let constructor: Symbol<LanguageConstructor> = unsafe { library.get(symbol.as_bytes()) }
            .map_err(|e| format!("no {symbol} in {display}: {e}"))?;
        // SAFETY: the constructor returns a static `TSLanguage` that lives in `library`.
        TsLanguage::new(unsafe { LanguageFn::from_raw(*constructor) })
    };
    let abi = language.abi_version();
    if !(MIN_COMPATIBLE_LANGUAGE_VERSION..=LANGUAGE_VERSION).contains(&abi) {
        return Err(format!(
            "{display} has ABI {abi}, maki reads {MIN_COMPATIBLE_LANGUAGE_VERSION} to {LANGUAGE_VERSION}"
        ));
    }
    // The language points into the library, so the library stays mapped for good.
    mem::forget(library);
    Ok(language)
}

/// A built-in grammar, or one `add` loaded from a path.
pub(crate) fn resolve_language(lang: &str) -> Option<TsLanguage> {
    if let Some(builtin) = Language::from_name(lang) {
        return Some(builtin.ts_language());
    }
    let loaded = LOADED.lock().ok()?;
    loaded.get(lang).map(|grammar| grammar.language.clone())
}

/// Associates {lang} with one or more filetypes, so you can look up the right
/// parser language for a given filetype later with `get_lang()`.
///
/// @param lang string Language name.
/// @param filetype string|table A single filetype string or an array of filetype strings.
/// @example
/// maki.treesitter.language.register("tsx", { "tsx", "jsx" })
#[lua_fn]
fn register(
    _lua: &Lua,
    #[ctx] reg: Arc<Mutex<LangRegistry>>,
    lang: String,
    filetype: LuaValue,
) -> mlua::Result<()> {
    let filetypes: Vec<String> = match filetype {
        LuaValue::String(s) => vec![s.to_str()?.to_owned()],
        LuaValue::Table(tbl) => {
            let mut v = Vec::new();
            for pair in tbl.sequence_values::<String>() {
                v.push(pair?);
            }
            v
        }
        other => {
            return Err(mlua::Error::runtime(format!(
                "register: expected string or table, got {}",
                other.type_name()
            )));
        }
    };
    let mut reg = reg
        .lock()
        .map_err(|_| mlua::Error::runtime("language registry lock poisoned"))?;
    for ft in &filetypes {
        reg.filetype_to_lang.insert(ft.clone(), lang.clone());
    }
    let existing = reg.lang_to_filetypes.entry(lang.clone()).or_default();
    for ft in filetypes {
        if !existing.contains(&ft) {
            existing.push(ft);
        }
    }
    Ok(())
}

/// Looks up the tree-sitter language name for {filetype}.
/// Returns the registered language, or falls back to {filetype} itself if
/// a grammar with that name exists. Returns nil when nothing matches.
///
/// @param filetype string Filetype to look up, e.g. `"ts"`.
/// @return (string|nil) Language name, or nil.
/// @example
/// maki.treesitter.language.register("tsx", { "tsx", "jsx" })
/// local lang = maki.treesitter.language.get_lang("jsx") -- "tsx"
#[lua_fn]
fn get_lang(
    _lua: &Lua,
    #[ctx] reg: Arc<Mutex<LangRegistry>>,
    filetype: String,
) -> mlua::Result<Option<String>> {
    let guard = reg
        .lock()
        .map_err(|_| mlua::Error::runtime("language registry lock poisoned"))?;
    if let Some(lang) = guard.filetype_to_lang.get(&filetype) {
        return Ok(Some(lang.clone()));
    }
    drop(guard);
    if resolve_language(&filetype).is_some() {
        return Ok(Some(filetype));
    }
    Ok(None)
}

/// Returns all filetypes that have been registered for {lang}.
///
/// @param lang string Language name.
/// @return (table) Array of filetype strings.
/// @example
/// local fts = maki.treesitter.language.get_filetypes("tsx")
/// -- { "tsx", "jsx" }
#[lua_fn]
fn get_filetypes(
    lua: &Lua,
    #[ctx] reg: Arc<Mutex<LangRegistry>>,
    lang: String,
) -> mlua::Result<Table> {
    let guard = reg
        .lock()
        .map_err(|_| mlua::Error::runtime("language registry lock poisoned"))?;
    let tbl = lua.create_table()?;
    if let Some(fts) = guard.lang_to_filetypes.get(&lang) {
        for (i, ft) in fts.iter().enumerate() {
            tbl.raw_set(i + 1, ft.as_str())?;
        }
    }
    Ok(tbl)
}

/// Returns metadata about the grammar for {lang}.
/// Useful for debugging or discovering which node types and fields a grammar defines.
///
/// @param lang string Language name.
/// @return (table) Table with keys `abi_version` (integer), `node_types` (string[]), `fields` (string[]).
/// @example
/// local info = maki.treesitter.language.inspect("lua")
/// print("ABI: " .. info.abi_version)
/// for _, nt in ipairs(info.node_types) do print(nt) end
#[lua_fn]
fn inspect(lua: &Lua, lang: String) -> mlua::Result<Table> {
    let language = resolve_language(&lang)
        .ok_or_else(|| mlua::Error::runtime(format!("{LANGUAGE_NOT_FOUND}: {lang}")))?;

    let tbl = lua.create_table()?;
    tbl.raw_set("abi_version", language.abi_version())?;

    let node_types = lua.create_table()?;
    let count = language.node_kind_count();
    let mut idx = 1usize;
    for id in 0..count as u16 {
        if let Some(name) = language.node_kind_for_id(id) {
            node_types.raw_set(idx, name)?;
            idx += 1;
        }
    }
    tbl.raw_set("node_types", node_types)?;

    let fields = lua.create_table()?;
    let field_count = language.field_count();
    let mut fidx = 1usize;
    for id in 1..=field_count as u16 {
        if let Some(name) = language.field_name_for_id(id) {
            fields.raw_set(fidx, name)?;
            fidx += 1;
        }
    }
    tbl.raw_set("fields", fields)?;

    Ok(tbl)
}

lua_table! {
    /// Language registry for tree-sitter grammars.
    ///
    /// Mirrors `vim.treesitter.language`. Use these functions to register grammars,
    /// map filetypes to languages, and inspect available node types.
    ///
    /// ```lua
    /// maki.treesitter.language.add("lua")
    /// maki.treesitter.language.register("lua", "luau")
    /// ```
    extend "maki.treesitter.language" => fn language_fns(reg: Arc<Mutex<LangRegistry>>, grants: PluginPermissions), DOCS [
        add(grants), register(reg), get_lang(reg), get_filetypes(reg), inspect,
    ]
}

pub(crate) fn create_language_module(lua: &Lua, grants: &PluginPermissions) -> mlua::Result<Table> {
    let reg = Arc::new(Mutex::new(LangRegistry {
        lang_to_filetypes: HashMap::new(),
        filetype_to_lang: HashMap::new(),
    }));
    let t = lua.create_table()?;
    language_fns(&t, lua, reg, grants.clone())?;
    Ok(t)
}

#[cfg(test)]
mod tests {
    use mlua::Function;
    use test_case::test_case;

    use super::*;
    use crate::plugin_permissions::PERMISSION_DENIED;

    const MISSING_LIBRARY: &str = "/nonexistent/parser/nu.so";

    fn add_fn(lua: &Lua, grants: &PluginPermissions) -> Function {
        create_language_module(lua, grants)
            .unwrap()
            .get("add")
            .unwrap()
    }

    fn add_from(lua: &Lua, grants: &PluginPermissions, lang: &str) -> mlua::Result<Pair<bool>> {
        let opts = lua.create_table().unwrap();
        opts.set("path", MISSING_LIBRARY).unwrap();
        add_fn(lua, grants).call((lang, opts))
    }

    #[test_case("lua", (Some(true), None) ; "built_in")]
    #[test_case("cobol", (None, Some(format!("{LANGUAGE_NOT_FOUND}: cobol"))) ; "unknown")]
    fn add_without_a_path_needs_no_grant(lang: &str, expected: Pair<bool>) {
        let lua = Lua::new();
        let answer: Pair<bool> = add_fn(&lua, &PluginPermissions::denied())
            .call(lang)
            .unwrap();
        assert_eq!(answer, expected);
    }

    #[test]
    fn add_with_a_path_needs_run() {
        let lua = Lua::new();
        let err = add_from(&lua, &PluginPermissions::denied(), "nu").unwrap_err();
        assert!(err.to_string().contains(PERMISSION_DENIED), "{err}");
    }

    #[test_case("rust", BUILT_IN ; "built_in_language")]
    #[test_case("nu_missing", LOAD_FAILED ; "missing_library")]
    fn add_with_a_path_answers_an_error(lang: &str, reason: &str) {
        let lua = Lua::new();
        let (ok, err) = add_from(&lua, &PluginPermissions::trusted(), lang).unwrap();
        assert_eq!(ok, None);
        assert!(err.as_deref().unwrap().contains(reason), "{err:?}");
    }
}
