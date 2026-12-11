use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use maki_lua_macro::{lua_fn, lua_table};
use mlua::{Lua, Table, Value as LuaValue};

use crate::api::util::convert::TableExt;
use crate::api::util::pair::{Pair, pair};
use crate::language::{self, LANG_NOT_FOUND_ERR, Language};
use crate::plugin_permissions::{Permission, PluginPermissions, require};

struct LangRegistry {
    lang_to_filetypes: HashMap<String, Vec<String>>,
    filetype_to_lang: HashMap<String, String>,
}

/// Registers {lang} for use with tree-sitter, like `vim.treesitter.language.add`.
///
/// Without `path`, it makes {lang} available by name. A language compiled
/// into maki, or one already added this session, is ready at once.
/// Otherwise it looks for `parser/{lang}.wasm`, then
/// `parser/{lang}.wasm.zst`, in each enabled built-in plugin and then in
/// each package, in load order, and loads the first one it finds. A grammar
/// from a package needs that package to hold `run`.
///
/// With `path`, it loads that Wasm grammar (built with
/// `tree-sitter build --wasm`) under {lang}, and the calling plugin needs
/// `run`. A compiled-in language cannot be replaced, and neither can one an
/// enabled built-in plugin ships. Disable that plugin to use your own
/// grammar.
///
/// A name stays bound to the first grammar it loaded until `/reload`. A
/// failed add binds nothing, so you can fix the file and add it again.
/// `init.lua` runs before the built-in plugins register their grammars. A
/// name it adds from a path at the top level stays its own. A top-level add
/// by name, like `add("html")`, answers not found there, so call it lazily,
/// once the plugins have loaded.
///
/// The first add of a Wasm grammar compiles it and yields while it does, so
/// call it lazily, where Lua can wait. Parsing with a Wasm grammar yields
/// too.
///
/// A grammar is native code. A broken or hostile one can crash maki or read
/// its memory, so only add grammars you trust.
///
/// @param lang string Language name, e.g. `"rust"`.
/// @param opts table? Options:
///   `path` (string?) the grammar's `.wasm` file, or the same compressed
///     with zstd as `.wasm.zst`.
///   `symbol_name` (string?) the name the grammar was generated with, when
///     it differs from {lang}. Default: {lang}, or else the one language the
///     grammar exports, so a fork that kept its own name loads without it.
///     Both names may only use ASCII letters, digits and `_`.
/// @return (boolean?, string?) `true`, or nil plus an error if {lang} is
///   unknown, its package lacks `run`, or its grammar fails to load. Raises
///   when `path` is given and the plugin lacks `run`.
/// @example
/// if not maki.treesitter.language.add("lua") then return end
/// local ok, err = maki.treesitter.language.add("haskell")
/// ok, err = maki.treesitter.language.add("elm", {
///   path = "/opt/grammars/elm.wasm",
/// })
#[lua_fn]
async fn add(
    lua: Lua,
    #[ctx] permissions: PluginPermissions,
    lang: String,
    opts: Option<Table>,
) -> mlua::Result<Pair<bool>> {
    let symbol = opts.as_ref().opt::<String>("symbol_name")?;
    let added = match opts.as_ref().opt::<String>("path")? {
        None => language::add_by_name(&lua, &lang, symbol).await,
        Some(path) => {
            require(&lua, &permissions, Permission::Run)?;
            language::add_from_path(&lua, &lang, Path::new(&path), symbol).await
        }
    };
    Ok(pair(added.map(|()| true)))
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
    lua: &Lua,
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
    if Language::get(lua, &filetype).is_some() {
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
    let registered = Language::get(lua, &lang)
        .ok_or_else(|| mlua::Error::runtime(format!("{LANG_NOT_FOUND_ERR}: {lang}")))?;
    let language = registered.ts();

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
    extend "maki.treesitter.language" => fn language_fns(
        reg: Arc<Mutex<LangRegistry>>,
        permissions: PluginPermissions,
    ), DOCS [
        add(permissions), register(reg), get_lang(reg), get_filetypes(reg), inspect,
    ]
}

pub(crate) fn create_language_module(
    lua: &Lua,
    permissions: PluginPermissions,
) -> mlua::Result<Table> {
    let reg = Arc::new(Mutex::new(LangRegistry {
        lang_to_filetypes: HashMap::new(),
        filetype_to_lang: HashMap::new(),
    }));
    let t = lua.create_table()?;
    language_fns(&t, lua, reg, permissions)?;
    Ok(t)
}
