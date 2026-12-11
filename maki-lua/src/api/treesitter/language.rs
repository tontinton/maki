use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use maki_lua_macro::{lua_fn, lua_table};
use maki_storage::paths::{canonicalize_strict, normalize_path};
use mlua::{Lua, Table, Value as LuaValue};

use crate::api::pack::{PackDir, bundled_root};
use crate::api::util::convert::TableExt;
use crate::api::util::pair::{Pair, err_pair, pair, try_pair};
use crate::grammar::GrammarSource;
use crate::language::{Language, add_wasm};
use crate::loader::shipped_grammar;
use crate::plugin_permissions::{Permission, PluginPermissions, require};

pub const LANG_NOT_FOUND_ERR: &str = "language not found";
pub const GRAMMAR_NOT_FOUND_ERR: &str = "grammar not found";
pub const BUNDLED_LANG_ERR: &str = "languages shipped by a built-in plugin can't be replaced";

struct LangRegistry {
    lang_to_filetypes: HashMap<String, Vec<String>>,
    filetype_to_lang: HashMap<String, String>,
}

/// Registers {lang} for use with tree-sitter, like `vim.treesitter.language.add`.
///
/// Without `path` it checks that {lang} is available. A language compiled
/// into maki or already loaded is. So is one an enabled built-in plugin
/// ships a grammar for, which this loads the way that plugin would, with no
/// permission needed. With `path` it loads a Wasm grammar (built with
/// `tree-sitter build --wasm`) under {lang}, so `get_parser` and queries can
/// use it. The first add of a Wasm grammar compiles it and yields while it
/// does, so call it where Lua can wait. Parsing with a Wasm grammar yields
/// too.
///
/// A grammar inside this plugin (see `maki.pack.path`) needs no permission.
/// Anywhere else, including through a symlink that leads out of the
/// plugin's directory, it needs `fs_read`. Without it, a missing file is
/// denied too.
///
/// A compiled-in language cannot be replaced. The name of a grammar a
/// built-in plugin ships is reserved for that plugin while it is enabled, so
/// no other plugin can add it from a path. Disable the built-in plugin to
/// ship your own grammar under that name. A name stays bound to the first
/// file it was loaded from, and the outcome of that load, success or
/// failure, stands until restart.
///
/// @param lang string Language name, e.g. `"rust"`.
/// @param opts table? `path` (string?) - the grammar's `.wasm` file, or the
///   same compressed with zstd as `.wasm.zst`.
///   `symbol_name` (string?) - the name the grammar was generated with, when
///   it differs from {lang}. Default: {lang}, or else the one language the
///   grammar exports, so a fork that kept its own name loads without it.
///   Both names may only use ASCII letters, digits and `_`.
/// @return (boolean?, string?) `true`, or nil plus an error if {lang} is
///   unknown or its grammar fails to load. Raises when the grammar needs
///   `fs_read` and the plugin lacks it.
/// @example
/// if not maki.treesitter.language.add("lua") then return end
/// local ok, err = maki.treesitter.language.add("haskell", {
///   path = assert(maki.pack.path("grammars/haskell.wasm")),
/// })
#[lua_fn]
async fn add(
    lua: Lua,
    #[ctx] permissions: PluginPermissions,
    #[ctx] pack_dir: Option<PackDir>,
    lang: String,
    opts: Option<Table>,
) -> mlua::Result<Pair<bool>> {
    let symbol = opts.as_ref().opt::<String>("symbol_name")?;
    let Some(path) = opts.as_ref().opt::<String>("path")? else {
        if Language::get(&lang).is_some() {
            return Ok((Some(true), None));
        }
        let Some(source) = shipped_source(&lua, &lang) else {
            return Ok(err_pair(format!("{LANG_NOT_FOUND_ERR}: {lang}")));
        };
        return Ok(add_grammar(&lang, source, symbol).await);
    };

    try_pair!(check_owner(&lua, &lang, pack_dir.as_ref()));

    if let Some(bundled) = bundled_grammar(pack_dir.as_ref(), &path) {
        let source = try_pair!(bundled);
        return Ok(add_grammar(&lang, source, symbol).await);
    }

    let path = PathBuf::from(path);
    let lexical = normalize_path(&path);
    let in_pack = |p: &Path| matches!(&pack_dir, Some(PackDir::Disk(dir)) if p.starts_with(dir));
    // Only a path that is inside the pack on paper ever reaches the fs here,
    // and the resolved one must stay inside too, so a symlink cannot sneak
    // out. Every other outcome, a missing file included, is the same denial,
    // so a pack without fs_read learns nothing about what exists outside.
    let free = in_pack(&lexical)
        .then(|| canonicalize_strict(&lexical).ok())
        .flatten()
        .filter(|canonical| in_pack(canonical));
    let canonical = match free {
        Some(canonical) => canonical,
        None => {
            require(&lua, &permissions, Permission::FsRead)?;
            let found = canonicalize_strict(&lexical)
                .map_err(|e| format!("{GRAMMAR_NOT_FOUND_ERR}: {}: {e}", path.display()));
            try_pair!(found)
        }
    };
    Ok(add_grammar(&lang, GrammarSource::File(canonical), symbol).await)
}

async fn add_grammar(lang: &str, source: GrammarSource, symbol: Option<String>) -> Pair<bool> {
    pair(add_wasm(lang, source, symbol).await.map(|()| true))
}

/// Checked before the path, because no file or grant could make the add work.
fn check_owner(lua: &Lua, lang: &str, pack_dir: Option<&PackDir>) -> Result<(), String> {
    let Some((owner, _)) = shipped_grammar(lua, lang) else {
        return Ok(());
    };
    match pack_dir {
        Some(PackDir::Bundled(plugin)) if plugin.name == owner.name => Ok(()),
        _ => Err(format!(
            "{BUNDLED_LANG_ERR}: '{lang}' ships with '{}'",
            owner.name
        )),
    }
}

/// The grammar an enabled built-in plugin ships for {lang}, under the same
/// path `maki.pack.path` gives that plugin, so whichever adds it first, the
/// other finds the name bound to the same grammar.
fn shipped_source(lua: &Lua, lang: &str) -> Option<GrammarSource> {
    let (plugin, file) = shipped_grammar(lua, lang)?;
    Some(GrammarSource::Bundled {
        path: bundled_root(plugin).join(file.path()),
        bytes: file.contents(),
    })
}

/// A built-in plugin's `builtin:` path to one of its own files. Its bytes
/// ship in the binary, so they are looked up there and never on disk. Every
/// other path, a `builtin:` one from any other plugin included, is `None`
/// and goes through the permission check like any file.
fn bundled_grammar(
    pack_dir: Option<&PackDir>,
    path: &str,
) -> Option<Result<GrammarSource, String>> {
    let Some(PackDir::Bundled(plugin)) = pack_dir else {
        return None;
    };
    let rel = Path::new(path).strip_prefix(bundled_root(plugin)).ok()?;
    let found = plugin.dir.get_file(rel).map(|file| GrammarSource::Bundled {
        path: PathBuf::from(path),
        bytes: file.contents(),
    });
    Some(found.ok_or_else(|| format!("{GRAMMAR_NOT_FOUND_ERR}: {path}")))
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
    if Language::get(&filetype).is_some() {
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
    let registered = Language::get(&lang)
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
        pack_dir: Option<PackDir>,
    ), DOCS [
        add(permissions, pack_dir), register(reg), get_lang(reg), get_filetypes(reg), inspect,
    ]
}

pub(crate) fn create_language_module(
    lua: &Lua,
    permissions: PluginPermissions,
    pack_dir: Option<PackDir>,
) -> mlua::Result<Table> {
    let reg = Arc::new(Mutex::new(LangRegistry {
        lang_to_filetypes: HashMap::new(),
        filetype_to_lang: HashMap::new(),
    }));
    let t = lua.create_table()?;
    language_fns(&t, lua, reg, permissions, pack_dir)?;
    Ok(t)
}
