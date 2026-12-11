use std::sync::{Arc, OnceLock};

use crate::api::util::pair::{Pair, try_pair};
use crate::grammar;
use crate::language::Language;
use maki_lua_macro::{lua_class, lua_fn};
use mlua::{Function, Lua, Result as LuaResult, Table, UserDataRef, Value as LuaValue};
use tree_sitter::Tree;

use super::tree::LuaTree;

pub(crate) struct LuaLanguageTree {
    /// A parse in flight keeps its own handle to this cell, because it lets
    /// go of the userdata while it waits. `destroy` swaps in a fresh cell, so
    /// a parse that lands late can't bring the old tree back.
    tree: Arc<OnceLock<Arc<Tree>>>,
    source: Arc<str>,
    lang: Language,
}

impl LuaLanguageTree {
    pub(crate) fn new(source: Arc<str>, lang: Language) -> Self {
        Self {
            tree: Arc::default(),
            source,
            lang,
        }
    }
}

/// Lets go of the userdata before awaiting, so `destroy` can still borrow it
/// mutably during a slow Wasm parse. When two parses race, the first tree
/// wins.
async fn parsed(this: UserDataRef<LuaLanguageTree>) -> Result<Arc<Tree>, String> {
    if let Some(tree) = this.tree.get() {
        return Ok(Arc::clone(tree));
    }
    let cell = Arc::clone(&this.tree);
    let lang = this.lang.clone();
    let source = Arc::clone(&this.source);
    drop(this);
    let tree = Arc::new(grammar::parse(&lang, source).await?);
    Ok(Arc::clone(cell.get_or_init(|| tree)))
}

fn trees_table(lua: &Lua, tree: Option<&Arc<Tree>>) -> LuaResult<Table> {
    let result = lua.create_table()?;
    if let Some(tree) = tree {
        result.raw_set(
            1,
            LuaTree {
                inner: Arc::clone(tree),
            },
        )?;
    }
    Ok(result)
}

/// Parses the source. The tree is cached, so calling this again is cheap.
///
/// A Wasm grammar's parse yields, so call it where Lua can wait.
///
/// @param range table Unused. Accepted for API compatibility.
/// @return (table|nil, string|nil) Array with one Tree element, or nil and an
///   error when the grammar fails to parse.
/// @example
/// local root = assert(parser:parse())[1]:root()
#[lua_fn]
async fn parse(
    lua: Lua,
    this: UserDataRef<LuaLanguageTree>,
    range: Option<LuaValue>,
) -> LuaResult<Pair<Table>> {
    let _ = range;
    let tree = try_pair!(parsed(this).await);
    Ok((Some(trees_table(&lua, Some(&tree))?), None))
}

/// Returns the language name this parser was created with.
///
/// @return (string) Language name, e.g. `"lua"`.
#[lua_fn]
fn lang(_lua: &Lua, this: &LuaLanguageTree) -> LuaResult<String> {
    Ok(this.lang.name().to_owned())
}

/// Returns child LanguageTrees for injected languages.
/// Not yet implemented, always returns an empty table.
///
/// @return (table) Empty table.
#[lua_fn]
fn children(lua: &Lua, this: &LuaLanguageTree) -> LuaResult<Table> {
    let _ = this;
    lua.create_table()
}

/// Returns all parsed trees as a table (at most one for now).
/// Returns an empty table if `parse()` has not been called yet.
///
/// @return (table) Array of Tree.
#[lua_fn]
fn trees(lua: &Lua, this: &LuaLanguageTree) -> LuaResult<Table> {
    trees_table(lua, this.tree.get())
}

/// Returns the source string this parser was created with.
///
/// @return (string) The original source text.
#[lua_fn]
fn source(_lua: &Lua, this: &LuaLanguageTree) -> LuaResult<String> {
    Ok(this.source.to_string())
}

/// Checks whether the parse tree is still valid.
/// Not yet implemented, always returns true.
///
/// @param exclude_children boolean Unused.
/// @param range table Unused.
/// @return (boolean) Always true.
#[lua_fn]
fn is_valid(
    _lua: &Lua,
    this: &LuaLanguageTree,
    exclude_children: Option<LuaValue>,
    range: Option<LuaValue>,
) -> LuaResult<bool> {
    let _ = (this, exclude_children, range);
    Ok(true)
}

/// Calls {fn} with `(tree, nil)` for each tree already parsed. Like Neovim,
/// it never parses, so call `parse()` first.
///
/// @param fn function Callback receiving `(Tree, nil)`.
/// @return
/// @example
/// assert(parser:parse())
/// parser:for_each_tree(function(tree, _)
///   print(tree:root():type())
/// end)
#[lua_fn]
fn for_each_tree(_lua: &Lua, this: &LuaLanguageTree, r#fn: Function) -> LuaResult<()> {
    if let Some(tree) = this.tree.get() {
        r#fn.call::<()>((
            LuaTree {
                inner: Arc::clone(tree),
            },
            LuaValue::Nil,
        ))?;
    }
    Ok(())
}

/// Returns the regions this parser covers.
/// Not yet implemented, always returns a table with one empty region.
///
/// @return (table) Array with one empty table.
#[lua_fn]
fn included_regions(lua: &Lua, this: &LuaLanguageTree) -> LuaResult<Table> {
    let _ = this;
    let result = lua.create_table()?;
    result.raw_set(1, lua.create_table()?)?;
    Ok(result)
}

/// Checks whether this parser covers the given {range}.
/// Not yet implemented, always returns true.
///
/// @param range table Range to check (currently unused).
/// @return (boolean) Always true.
#[lua_fn]
fn contains(_lua: &Lua, this: &LuaLanguageTree, range: LuaValue) -> LuaResult<bool> {
    let _ = (this, range);
    Ok(true)
}

/// Drops the cached parse tree and frees its memory.
/// After calling this, the next `parse()` will re-parse from scratch.
///
/// @return
#[lua_fn]
fn destroy(_lua: &Lua, this: &mut LuaLanguageTree) -> LuaResult<()> {
    this.tree = Arc::default();
    Ok(())
}

lua_class! {
    /// Manages parsing of a source string for a single language.
    ///
    /// Obtained from `maki.treesitter.get_parser()` or `maki.treesitter.get_string_parser()`.
    /// Call `:parse()` to get the syntax tree, then use `:root()` on the tree to start walking nodes.
    ///
    /// ```lua
    /// local parser, err = maki.treesitter.get_parser(source, "lua")
    /// if not err then
    ///   local trees = assert(parser:parse())
    ///   local root = trees[1]:root()
    /// end
    /// ```
    "maki.treesitter.LanguageTree" => LuaLanguageTree, DOCS [parse, lang, children, trees, source, is_valid, for_each_tree, included_regions, contains, destroy]
}
