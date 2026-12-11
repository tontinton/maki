use std::collections::HashMap;
use std::convert::identity;
use std::sync::Arc;

use maki_lua_macro::{lua_class, lua_fn, lua_table};
use mlua::{Lua, LuaString, MultiValue, Value as LuaValue, ffi};
use regex::{Error as RegexError, Regex};
use tree_sitter::{Query, QueryCursor, QueryPredicateArg, StreamingIterator};

use crate::api::util::convert::TableExt;
use crate::docs::{FnDoc, ParamDoc};
use crate::grammar::{WORKER_LOST_ERR, spawn_grammar_thread};
use crate::language::Language;

use super::node::LuaNode;

const OPT_MAX_START_DEPTH: &str = "max_start_depth";

const KNOWN_PREDICATES: &[&str] = &[
    "eq?",
    "match?",
    "lua-match?",
    "contains?",
    "has-ancestor?",
    "has-parent?",
];

#[allow(non_upper_case_globals)]
const iter_captures__doc: FnDoc = FnDoc {
    name: "iter_captures",
    args: "{node}, {source}, {start_row?}, {stop_row?}, {opts?}",
    desc: "Iterates over every capture matched by this query. Each call to the returned iterator yields `(capture_index, node, metadata, match, active)`. Use this when you care about individual captures rather than whole pattern matches.",
    params: &[
        ParamDoc {
            name: "{node}",
            ty: "Node",
            desc: "Root node to search within.",
        },
        ParamDoc {
            name: "{source}",
            ty: "string",
            desc: "Source text the tree was parsed from.",
        },
        ParamDoc {
            name: "{start_row?}",
            ty: "integer",
            desc: "Only match rows >= this value (0-based).",
        },
        ParamDoc {
            name: "{stop_row?}",
            ty: "integer",
            desc: "Only match rows < this value (0-based).",
        },
        ParamDoc {
            name: "{opts?}",
            ty: "table",
            desc: "`max_start_depth` (integer?) only match patterns that start at most this deep below {node}. 0 matches at {node} itself, 1 also at its children.",
        },
    ],
    returns: "(function) Iterator yielding (integer, Node, table, table, integer).",
    guard: None,
    value: false,
    example: "local q = maki.treesitter.query.parse(\"lua\", \"(identifier) @id\")\nfor idx, node, meta in q:iter_captures(root, source) do\n  print(idx, node:type())\nend",
};

#[allow(non_upper_case_globals)]
const iter_matches__doc: FnDoc = FnDoc {
    name: "iter_matches",
    args: "{node}, {source}, {start_row?}, {stop_row?}, {opts?}",
    desc: "Iterates over every full pattern match in this query. Each call to the returned iterator yields `(pattern_index, captures, metadata, active)` where captures is a table keyed by capture index. Use this when you need all captures for a pattern together.",
    params: &[
        ParamDoc {
            name: "{node}",
            ty: "Node",
            desc: "Root node to search within.",
        },
        ParamDoc {
            name: "{source}",
            ty: "string",
            desc: "Source text the tree was parsed from.",
        },
        ParamDoc {
            name: "{start_row?}",
            ty: "integer",
            desc: "Only match rows >= this value (0-based).",
        },
        ParamDoc {
            name: "{stop_row?}",
            ty: "integer",
            desc: "Only match rows < this value (0-based).",
        },
        ParamDoc {
            name: "{opts?}",
            ty: "table",
            desc: "`max_start_depth` (integer?) only match patterns that start at most this deep below {node}. 0 matches at {node} itself, 1 also at its children.",
        },
    ],
    returns: "(function) Iterator yielding (integer, table, table, integer).",
    guard: None,
    value: false,
    example: "local q = maki.treesitter.query.parse(\"lua\", \"(function_declaration name: (identifier) @name)\"\n)\nfor pat, captures, meta in q:iter_matches(root, source) do\n  for cap_idx, nodes in pairs(captures) do\n    print(nodes[1]:type())\n  end\nend",
};

pub(crate) struct LuaQuery {
    pub(crate) inner: Arc<Query>,
}

fn query_fields<F: mlua::UserDataFields<LuaQuery>>(fields: &mut F) {
    fields.add_field_method_get("captures", |lua, this| {
        let tbl = lua.create_table()?;
        for (i, name) in this.inner.capture_names().iter().enumerate() {
            tbl.raw_set(i + 1, *name)?;
        }
        Ok(tbl)
    });

    fields.add_field_method_get("info", |lua, _| lua.create_table());
}

fn query_methods<M: mlua::UserDataMethods<LuaQuery>>(methods: &mut M) {
    methods.add_method("iter_captures", |lua, this, args: MultiValue| {
        let parsed = IterArgs::parse(args, "iter_captures")?;
        let results = collect_captures(&this.inner, &parsed)?;
        stateful_iter(lua, results)
    });

    methods.add_method("iter_matches", |lua, this, args: MultiValue| {
        let parsed = IterArgs::parse(args, "iter_matches")?;
        let results = collect_matches(&this.inner, &parsed)?;
        stateful_iter(lua, results)
    });
}

lua_class! {
    /// A compiled tree-sitter query.
    ///
    /// Get one by calling `maki.treesitter.query.parse(lang, query_string)`.
    /// Then use `:iter_captures()` or `:iter_matches()` to run it against a syntax tree.
    ///
    /// ```lua
    /// local q = maki.treesitter.query.parse("lua", "(identifier) @id")
    /// for idx, node, meta in q:iter_captures(root, source) do
    ///   print(node:type())
    /// end
    /// ```
    "maki.treesitter.Query" => LuaQuery, QUERY_DOCS [manual iter_captures, manual iter_matches] fields query_fields, extra query_methods
}

/// Compiles a tree-sitter query string for {lang}.
/// Throws if the language is unknown or the query has a syntax error.
///
/// A big query can take seconds to compile, so where Lua can wait the
/// compile runs off the Lua thread and yields. Where it cannot, like in a
/// `table.sort` comparator, it compiles in place.
///
/// @param lang string Language name, e.g. `"lua"`.
/// @param query string Tree-sitter S-expression query.
/// @return (Query) Compiled query object.
/// @example
/// local q = maki.treesitter.query.parse("lua", "(identifier) @id")
#[lua_fn]
async fn parse(lua: Lua, lang: String, query: String) -> mlua::Result<LuaQuery> {
    let registered = Language::get(&lua, &lang)
        .ok_or_else(|| mlua::Error::runtime(format!("unknown language: {lang}")))?;
    let compile =
        move || Query::new(registered.ts(), &query).map_err(|e| format!("query parse error: {e}"));
    let q = off_lua_thread(&lua, compile)
        .await
        .map_err(mlua::Error::runtime)?;
    Ok(LuaQuery { inner: Arc::new(q) })
}

/// Runs {work} on its own thread while the calling Lua code yields, or in
/// place when that code can't yield.
async fn off_lua_thread<T: Send + 'static>(
    lua: &Lua,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    // SAFETY: this runs in the first poll, inside the call, so the state is
    // the live thread that called, and the check only reads it.
    let can_yield = lua.exec_raw_lua(|raw| unsafe { ffi::lua_isyieldable(raw.state()) } != 0);
    if !can_yield {
        return work();
    }
    spawn_grammar_thread(work, identity)?
        .await
        .map_err(|_| WORKER_LOST_ERR.to_owned())?
        .and_then(identity)
}

/// Looks up a named built-in query for {lang} (not yet implemented, always returns nil).
///
/// @param lang string Language name.
/// @param name string Query name, e.g. `"highlights"`.
/// @return (Query|nil) Query object, or nil if not found.
#[lua_fn]
fn get(_lua: &Lua, lang: String, name: String) -> mlua::Result<Option<LuaQuery>> {
    let _ = (lang, name);
    Ok(None)
}

lua_table! {
    /// Query compilation and lookup.
    ///
    /// Mirrors `vim.treesitter.query`. Use `parse()` to compile a tree-sitter
    /// query string into a `Query` object you can run against parsed trees.
    ///
    /// ```lua
    /// local q = maki.treesitter.query.parse("lua", "(string) @str")
    /// ```
    "maki.treesitter.query" => pub(crate) fn create_query_module(), DOCS [
        parse, get,
    ]
}

struct IterArgs {
    lua_node: LuaNode,
    source: LuaString,
    start_row: Option<usize>,
    stop_row: Option<usize>,
    max_start_depth: Option<u32>,
}

impl IterArgs {
    fn parse(args: MultiValue, fn_name: &str) -> mlua::Result<Self> {
        let mut args_iter = args.into_iter();

        let node_ud = args_iter
            .next()
            .and_then(|v| v.as_userdata().cloned())
            .ok_or_else(|| mlua::Error::runtime(format!("{fn_name}: expected node as arg 1")))?;
        let lua_node = node_ud.borrow::<LuaNode>()?;

        let source = args_iter
            .next()
            .and_then(|v| match v {
                LuaValue::String(s) => Some(s),
                _ => None,
            })
            .ok_or_else(|| mlua::Error::runtime(format!("{fn_name}: expected source as arg 2")))?;

        let start_row = args_iter.next().and_then(lua_to_usize);
        let stop_row = args_iter.next().and_then(lua_to_usize);
        let max_start_depth = match args_iter.next() {
            Some(LuaValue::Table(opts)) => opts.opt(OPT_MAX_START_DEPTH)?,
            _ => None,
        };

        Ok(Self {
            lua_node: lua_node.clone(),
            source,
            start_row,
            stop_row,
            max_start_depth,
        })
    }
}

trait IterEntry: Send + 'static {
    fn into_lua_values(self, lua: &mlua::Lua) -> mlua::Result<MultiValue>;
}

struct CaptureEntry {
    capture_index: u32,
    node: LuaNode,
    metadata: HashMap<String, String>,
}

impl IterEntry for CaptureEntry {
    fn into_lua_values(self, lua: &mlua::Lua) -> mlua::Result<MultiValue> {
        let meta_table = lua.create_table()?;
        for (k, v) in &self.metadata {
            meta_table.set(k.as_str(), v.as_str())?;
        }
        Ok(MultiValue::from_iter([
            lua.pack(self.capture_index + 1)?,
            lua.pack(self.node)?,
            LuaValue::Table(meta_table),
            LuaValue::Table(lua.create_table()?),
            LuaValue::Integer(1),
        ]))
    }
}

struct MatchEntry {
    pattern_index: usize,
    captures: HashMap<u32, Vec<LuaNode>>,
    metadata: HashMap<String, String>,
}

impl IterEntry for MatchEntry {
    fn into_lua_values(self, lua: &mlua::Lua) -> mlua::Result<MultiValue> {
        let captures_table = lua.create_table()?;
        for (cap_idx, nodes) in self.captures {
            let nodes_table = lua.create_table()?;
            for (j, n) in nodes.into_iter().enumerate() {
                nodes_table.raw_set(j + 1, n)?;
            }
            captures_table.raw_set((cap_idx as i64) + 1, nodes_table)?;
        }
        let meta_table = lua.create_table()?;
        for (k, v) in &self.metadata {
            meta_table.set(k.as_str(), v.as_str())?;
        }
        Ok(MultiValue::from_iter([
            lua.pack(self.pattern_index + 1)?,
            LuaValue::Table(captures_table),
            LuaValue::Table(meta_table),
            LuaValue::Integer(1),
        ]))
    }
}

fn stateful_iter<E: IterEntry>(lua: &mlua::Lua, results: Vec<E>) -> mlua::Result<mlua::Function> {
    let mut results = results.into_iter();
    lua.create_function_mut(move |lua, ()| {
        results
            .next()
            .map_or_else(|| Ok(MultiValue::new()), |entry| entry.into_lua_values(lua))
    })
}

fn new_cursor(args: &IterArgs) -> QueryCursor {
    let mut cursor = QueryCursor::new();
    if let Some(start) = args.start_row {
        let end = args.stop_row.unwrap_or(usize::MAX);
        cursor.set_point_range(tree_sitter::Point::new(start, 0)..tree_sitter::Point::new(end, 0));
    }
    cursor.set_max_start_depth(args.max_start_depth);
    cursor
}

fn collect_captures(query: &Query, args: &IterArgs) -> mlua::Result<Vec<CaptureEntry>> {
    let source = args.source.as_bytes();
    let source_bytes: &[u8] = &source;
    let mut cursor = new_cursor(args);
    let mut regex_cache = HashMap::new();
    let mut results = Vec::new();

    let node = args.lua_node.ts_node()?;
    let mut captures = cursor.captures(query, node, source_bytes);
    while let Some((m, capture_idx)) = captures.next() {
        let mut metadata = HashMap::new();
        if !evaluate_predicates(
            query,
            m.pattern_index,
            m.captures(),
            source_bytes,
            &mut metadata,
            &mut regex_cache,
        ) {
            continue;
        }
        let capture = &m.captures()[*capture_idx];
        results.push(CaptureEntry {
            capture_index: capture.index,
            node: LuaNode::new(capture.node, Arc::clone(&args.lua_node.tree)),
            metadata,
        });
    }
    Ok(results)
}

fn collect_matches(query: &Query, args: &IterArgs) -> mlua::Result<Vec<MatchEntry>> {
    let source = args.source.as_bytes();
    let source_bytes: &[u8] = &source;
    let mut cursor = new_cursor(args);
    let mut regex_cache = HashMap::new();
    let mut results = Vec::new();

    let node = args.lua_node.ts_node()?;
    let mut matches = cursor.matches(query, node, source_bytes);
    while let Some(m) = matches.next() {
        let mut metadata = HashMap::new();
        if !evaluate_predicates(
            query,
            m.pattern_index,
            m.captures(),
            source_bytes,
            &mut metadata,
            &mut regex_cache,
        ) {
            continue;
        }
        let mut captures_map: HashMap<u32, Vec<LuaNode>> = HashMap::new();
        for capture in m.captures() {
            captures_map
                .entry(capture.index)
                .or_default()
                .push(LuaNode::new(capture.node, Arc::clone(&args.lua_node.tree)));
        }
        results.push(MatchEntry {
            pattern_index: m.pattern_index,
            captures: captures_map,
            metadata,
        });
    }
    Ok(results)
}

#[derive(Clone, Copy)]
struct PredicateModifiers {
    negated: bool,
    any: bool,
}

fn parse_predicate_op(op: &str) -> (PredicateModifiers, &str) {
    let (negated, rest) = op
        .strip_prefix("not-")
        .map(|r| (true, r))
        .unwrap_or((false, op));
    let (any, base) = rest
        .strip_prefix("any-")
        .map(|r| (true, r))
        .unwrap_or((false, rest));
    (PredicateModifiers { negated, any }, base)
}

fn evaluate_predicates(
    query: &Query,
    pattern_index: usize,
    captures: &[tree_sitter::QueryCapture<'_>],
    source: &[u8],
    metadata: &mut HashMap<String, String>,
    regex_cache: &mut HashMap<String, Option<Regex>>,
) -> bool {
    for prop in query.property_settings(pattern_index) {
        if let Some(val) = &prop.value {
            metadata.insert(prop.key.to_string(), val.to_string());
        }
    }
    predicates_hold(query, pattern_index, captures, source, regex_cache)
}

/// Whether {op}, with its `not-` and `any-` prefixes, is one
/// [`predicates_hold`] knows. Tree-sitter itself only checks `eq?`,
/// `match?` and `any-of?`, and hands the rest over untouched.
pub(crate) fn is_known_predicate(op: &str) -> bool {
    KNOWN_PREDICATES.contains(&parse_predicate_op(op).1)
}

/// The first regex of a `match?` or `lua-match?` in {pattern}, `not-` and
/// `any-` forms included, that [`predicates_hold`] could not compile, since
/// there it only makes the predicate fail.
pub(crate) fn broken_regex(query: &Query, pattern: usize) -> Option<(&str, RegexError)> {
    query
        .general_predicates(pattern)
        .iter()
        .find_map(|predicate| {
            let (_, base_op) = parse_predicate_op(&predicate.operator);
            let ("match?" | "lua-match?", Some(QueryPredicateArg::String(regex))) =
                (base_op, predicate.args.get(1))
            else {
                return None;
            };
            Regex::new(regex).err().map(|e| (regex.as_ref(), e))
        })
}

/// The predicates tree-sitter leaves to its caller. `#set!` never gets
/// here: tree-sitter files it under the pattern's property settings.
pub(crate) fn predicates_hold(
    query: &Query,
    pattern_index: usize,
    captures: &[tree_sitter::QueryCapture<'_>],
    source: &[u8],
    regex_cache: &mut HashMap<String, Option<Regex>>,
) -> bool {
    for predicate in query.general_predicates(pattern_index) {
        let (mods, base_op) = parse_predicate_op(predicate.operator.as_ref());
        let args = &predicate.args;

        match base_op {
            "eq?" if eval_eq(captures, source, args, mods.any) == mods.negated => {
                return false;
            }
            "match?" | "lua-match?"
                if eval_match(captures, source, args, mods.any, regex_cache) == mods.negated =>
            {
                return false;
            }
            "contains?" if eval_contains(captures, source, args, mods.any) == mods.negated => {
                return false;
            }
            "any-of?" if eval_any_of(captures, source, args) == mods.negated => {
                return false;
            }
            "has-ancestor?" if eval_has_ancestor(captures, args) == mods.negated => {
                return false;
            }
            "has-parent?" if eval_has_parent(captures, args) == mods.negated => {
                return false;
            }
            _ => {}
        }
    }
    true
}

fn capture_text<'a>(
    captures: &[tree_sitter::QueryCapture<'_>],
    source: &'a [u8],
    idx: u32,
) -> Option<&'a str> {
    captures
        .iter()
        .find(|c| c.index == idx)
        .and_then(|c| std::str::from_utf8(&source[c.node.start_byte()..c.node.end_byte()]).ok())
}

fn resolve_arg<'a>(
    captures: &[tree_sitter::QueryCapture<'_>],
    source: &'a [u8],
    arg: &'a QueryPredicateArg,
) -> Option<&'a str> {
    match arg {
        QueryPredicateArg::Capture(idx) => capture_text(captures, source, *idx),
        QueryPredicateArg::String(s) => Some(s.as_ref()),
    }
}

fn eval_eq(
    captures: &[tree_sitter::QueryCapture<'_>],
    source: &[u8],
    args: &[QueryPredicateArg],
    any: bool,
) -> bool {
    let (Some(lhs), Some(rhs)) = (
        args.first().and_then(|a| resolve_arg(captures, source, a)),
        args.get(1).and_then(|a| resolve_arg(captures, source, a)),
    ) else {
        return false;
    };
    if any {
        lhs.lines().any(|line| line == rhs)
    } else {
        lhs == rhs
    }
}

fn eval_match(
    captures: &[tree_sitter::QueryCapture<'_>],
    source: &[u8],
    args: &[QueryPredicateArg],
    any: bool,
    regex_cache: &mut HashMap<String, Option<Regex>>,
) -> bool {
    let Some(text) = args.first().and_then(|a| resolve_arg(captures, source, a)) else {
        return false;
    };
    let Some(QueryPredicateArg::String(pattern)) = args.get(1) else {
        return false;
    };
    let re = regex_cache.entry(pattern.to_string()).or_insert_with(|| {
        Regex::new(pattern.as_ref())
            .inspect_err(|_| tracing::debug!(pattern = pattern.as_ref(), "invalid regex predicate"))
            .ok()
    });
    let Some(re) = re else { return false };
    if any {
        text.lines().any(|line| re.is_match(line))
    } else {
        re.is_match(text)
    }
}

fn eval_contains(
    captures: &[tree_sitter::QueryCapture<'_>],
    source: &[u8],
    args: &[QueryPredicateArg],
    any: bool,
) -> bool {
    let Some(text) = args.first().and_then(|a| resolve_arg(captures, source, a)) else {
        return false;
    };
    let Some(needle) = args.get(1).and_then(|a| resolve_arg(captures, source, a)) else {
        return false;
    };
    if any {
        text.lines().any(|line| line.contains(needle))
    } else {
        text.contains(needle)
    }
}

fn eval_any_of(
    captures: &[tree_sitter::QueryCapture<'_>],
    source: &[u8],
    args: &[QueryPredicateArg],
) -> bool {
    let Some(QueryPredicateArg::Capture(idx)) = args.first() else {
        return false;
    };
    let Some(text) = capture_text(captures, source, *idx) else {
        return false;
    };
    args[1..].iter().any(|arg| match arg {
        QueryPredicateArg::String(s) => text == s.as_ref(),
        QueryPredicateArg::Capture(idx) => {
            capture_text(captures, source, *idx).is_some_and(|t| t == text)
        }
    })
}

fn eval_has_ancestor(
    captures: &[tree_sitter::QueryCapture<'_>],
    args: &[QueryPredicateArg],
) -> bool {
    let Some(QueryPredicateArg::Capture(idx)) = args.first() else {
        return false;
    };
    let Some(QueryPredicateArg::String(type_name)) = args.get(1) else {
        return false;
    };
    let Some(cap) = captures.iter().find(|c| c.index == *idx) else {
        return false;
    };
    let mut current = cap.node.parent();
    while let Some(parent) = current {
        if parent.kind() == type_name.as_ref() {
            return true;
        }
        current = parent.parent();
    }
    false
}

fn eval_has_parent(captures: &[tree_sitter::QueryCapture<'_>], args: &[QueryPredicateArg]) -> bool {
    let Some(QueryPredicateArg::Capture(idx)) = args.first() else {
        return false;
    };
    let Some(QueryPredicateArg::String(type_name)) = args.get(1) else {
        return false;
    };
    let Some(cap) = captures.iter().find(|c| c.index == *idx) else {
        return false;
    };
    cap.node
        .parent()
        .is_some_and(|p| p.kind() == type_name.as_ref())
}

fn lua_to_usize(v: LuaValue) -> Option<usize> {
    match v {
        LuaValue::Integer(n) => Some(n as usize),
        LuaValue::Number(n) => Some(n as usize),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    use futures::poll;
    use mlua::Lua;

    use super::off_lua_thread;
    use crate::grammar::GRAMMAR_THREAD_NAME;

    /// Only bounds a broken build that runs the work in place, where nothing
    /// would ever open the gate.
    const GATE_LIMIT: Duration = Duration::from_secs(10);
    const GATE_NEVER_OPENED: &str = "the gate never opened";

    /// A host whose `work()` waits for the gate, then answers the name of the
    /// thread it ran on.
    fn gated_host() -> (Lua, Sender<()>) {
        let lua = Lua::new();
        let (open, gate) = mpsc::channel();
        let gate: Arc<Mutex<Receiver<()>>> = Arc::new(Mutex::new(gate));
        let work = lua
            .create_async_function(move |lua, ()| {
                let gate = Arc::clone(&gate);
                async move {
                    let work = move || {
                        gate.lock()
                            .unwrap()
                            .recv_timeout(GATE_LIMIT)
                            .map_err(|_| GATE_NEVER_OPENED.to_owned())?;
                        Ok(thread::current().name().map(str::to_owned))
                    };
                    off_lua_thread(&lua, work)
                        .await
                        .map_err(mlua::Error::runtime)
                }
            })
            .unwrap();
        lua.globals().set("work", work).unwrap();
        (lua, open)
    }

    #[tokio::test]
    async fn slow_work_leaves_the_lua_thread_free() {
        let (lua, open) = gated_host();
        let call = lua.load("return work()").into_function().unwrap();
        let mut working = Box::pin(call.call_async::<Option<String>>(()));
        assert!(poll!(&mut working).is_pending());

        assert_eq!(lua.load("return 1 + 1").eval::<i64>().unwrap(), 2);

        open.send(()).unwrap();
        assert_eq!(working.await.unwrap().as_deref(), Some(GRAMMAR_THREAD_NAME));
    }

    #[tokio::test]
    async fn work_where_lua_cannot_yield_runs_in_place() {
        let (lua, open) = gated_host();
        open.send(()).unwrap();
        let ran_on: Option<String> = lua
            .load(
                r#"
                local ran_on
                table.sort({ 2, 1 }, function(a, b)
                  ran_on = work()
                  return a < b
                end)
                return ran_on
                "#,
            )
            .into_function()
            .unwrap()
            .call_async(())
            .await
            .unwrap();
        assert_eq!(ran_on.as_deref(), thread::current().name());
    }
}
