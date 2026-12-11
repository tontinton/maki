use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use tokio::sync::{OnceCell, Semaphore};
use tokio::task;
use tree_sitter::{Language as TsLanguage, WasmStore};
use tree_sitter_language::LanguageFn;

use crate::grammar::{self, GrammarSource, WORKER_LOST_ERR};

pub const BUILT_IN_ERR: &str = "compiled-in languages can't be replaced";
pub const NAME_BOUND_ERR: &str = "language is already loaded from another path";
pub const BAD_NAME_ERR: &str = "language names may only use ASCII letters, digits and '_'";

/// Grammars compiled into maki, under the names plugins use. Moving one out
/// to a pack means deleting its row and its crate.
const BUILT_IN: &[(&str, LanguageFn)] = &[
    ("bash", tree_sitter_bash::LANGUAGE),
    ("c", tree_sitter_c::LANGUAGE),
    ("c_sharp", tree_sitter_c_sharp::LANGUAGE),
    ("cpp", tree_sitter_cpp::LANGUAGE),
    ("go", tree_sitter_go::LANGUAGE),
    ("java", tree_sitter_java::LANGUAGE),
    ("javascript", tree_sitter_javascript::LANGUAGE),
    ("json", tree_sitter_json::LANGUAGE),
    ("lua", tree_sitter_lua::LANGUAGE),
    ("markdown", tree_sitter_md::LANGUAGE),
    // Markdown parses only blocks and leaves the text inside them (emphasis,
    // code spans, links) to this second grammar.
    ("markdown_inline", tree_sitter_md::INLINE_LANGUAGE),
    ("php", tree_sitter_php::LANGUAGE_PHP),
    ("python", tree_sitter_python::LANGUAGE),
    ("rust", tree_sitter_rust::LANGUAGE),
    ("toml", tree_sitter_toml_ng::LANGUAGE),
    ("tsx", tree_sitter_typescript::LANGUAGE_TSX),
    ("typescript", tree_sitter_typescript::LANGUAGE_TYPESCRIPT),
    ("yaml", tree_sitter_yaml::LANGUAGE),
];

/// Grammars added at runtime. Each name is leaked once, so a `Language` can
/// carry it around without allocating. Rows are never removed, so the leak
/// can't grow past the rows themselves.
static ROWS: LazyLock<Mutex<HashMap<&'static str, Arc<Row>>>> = LazyLock::new(Mutex::default);

/// A runtime name stays bound to its first grammar path. The first load's
/// outcome, good or bad, stands until restart, so a broken grammar doesn't
/// recompile on every call. Only a load that never got an outcome, like a
/// thread that failed to start, is tried again.
struct Row {
    source: GrammarSource,
    loaded: OnceCell<Result<TsLanguage, String>>,
    /// One permit, so a looping grammar strands at most one thread and a
    /// parse's deadline never counts time spent waiting behind another.
    /// Closed for good once the grammar hangs, which also turns away every
    /// parse still waiting.
    parse_gate: Arc<Semaphore>,
    /// The gate lets one parse at a time borrow it. It starts as the store
    /// the load used, and a failed parse drops it, so the next parse starts
    /// with a fresh one. The lock is never held across Lua or an `.await`.
    store: Mutex<Option<WasmStore>>,
}

impl Row {
    fn store(&self) -> MutexGuard<'_, Option<WasmStore>> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A tree-sitter grammar under the name plugins look it up by.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Language {
    name: &'static str,
    ts: TsLanguage,
}

impl Language {
    pub fn get(name: &str) -> Option<Self> {
        Self::built_in(name).or_else(|| {
            let rows = lock_rows();
            let (&name, row) = rows.get_key_value(name)?;
            let ts = row.loaded.get()?.as_ref().ok()?.clone();
            Some(Self { name, ts })
        })
    }

    /// Only the grammars compiled into maki, for callers that parse
    /// synchronously and so could never stop a looping Wasm scanner.
    pub fn built_in(name: &str) -> Option<Self> {
        BUILT_IN
            .iter()
            .find(|(row, _)| *row == name)
            .map(|&(name, ts)| Self {
                name,
                ts: ts.into(),
            })
    }

    pub fn name(&self) -> &str {
        self.name
    }

    pub fn ts(&self) -> &TsLanguage {
        &self.ts
    }
}

/// The symbol goes to `WasmStore::load_language`, which panics on a NUL.
/// Names follow the same rule because a name is the default symbol.
pub(crate) fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn check_name(name: &str) -> Result<(), String> {
    is_valid_name(name)
        .then_some(())
        .ok_or_else(|| BAD_NAME_ERR.to_owned())
}

/// Binds `name` to the grammar `source` and loads it once.
/// The load runs in its own task, so a caller that stops waiting doesn't
/// cancel it, and later adds of the name wait on that same load. Without a
/// `symbol`, the load finds it in the grammar.
pub(crate) async fn add_wasm(
    name: &str,
    source: GrammarSource,
    symbol: Option<String>,
) -> Result<(), String> {
    check_name(name)?;
    if let Some(symbol) = &symbol {
        check_name(symbol)?;
    }
    if Language::built_in(name).is_some() {
        return Err(format!("{BUILT_IN_ERR}: '{name}'"));
    }
    let row = bind(name, source)?;
    // Answering a repeat add without yielding keeps it usable where Lua can't yield.
    if let Some(loaded) = row.loaded.get() {
        return outcome(loaded);
    }
    let lang = name.to_owned();
    let loading = task::spawn(async move {
        row.loaded
            .get_or_try_init(|| async {
                let loading = grammar::load(row.source.clone(), lang, symbol).await;
                loading.map(|loaded| {
                    loaded.map(|(ts, store)| {
                        *row.store() = Some(store);
                        ts
                    })
                })
            })
            .await
            .and_then(outcome)
    });
    loading
        .await
        .unwrap_or_else(|_| Err(WORKER_LOST_ERR.to_owned()))
}

fn outcome(loaded: &Result<TsLanguage, String>) -> Result<(), String> {
    loaded.as_ref().map(|_| ()).map_err(Clone::clone)
}

fn bind(name: &str, source: GrammarSource) -> Result<Arc<Row>, String> {
    let mut rows = lock_rows();
    if let Some(row) = rows.get(name) {
        return if row.source.path() == source.path() {
            Ok(Arc::clone(row))
        } else {
            Err(format!(
                "{NAME_BOUND_ERR}: '{name}' is loaded from {}, not {}",
                row.source.path().display(),
                source.path().display()
            ))
        };
    }
    let row = Arc::new(Row {
        source,
        loaded: OnceCell::new(),
        parse_gate: Arc::new(Semaphore::new(1)),
        store: Mutex::new(None),
    });
    let name: &'static str = name.to_owned().leak();
    rows.insert(name, Arc::clone(&row));
    Ok(row)
}

pub(crate) fn parse_gate(name: &str) -> Option<Arc<Semaphore>> {
    lock_rows().get(name).map(|row| Arc::clone(&row.parse_gate))
}

pub(crate) fn take_store(name: &str) -> Option<WasmStore> {
    lock_rows().get(name)?.store().take()
}

/// A store comes back only while its language still parses. A parse the
/// watchdog gave up on may still finish later, and its store, grown to its
/// high-water mark, would then sit in a row nothing can use again. Both
/// this and `mark_hung` hold the rows lock, so one always sees the other.
pub(crate) fn keep_store(name: &str, store: WasmStore) {
    let rows = lock_rows();
    if let Some(row) = rows.get(name)
        && !row.parse_gate.is_closed()
    {
        *row.store() = Some(store);
    }
}

pub(crate) fn mark_hung(name: &str) {
    let stale = lock_rows().get(name).and_then(|row| {
        row.parse_gate.close();
        row.store().take()
    });
    // Freed after the rows lock is released, since a store can be large.
    drop(stale);
}

fn lock_rows() -> MutexGuard<'static, HashMap<&'static str, Arc<Row>>> {
    ROWS.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use futures::FutureExt;
    use maki_providers::test_support::isolated_home;
    use test_case::test_case;
    use tree_sitter::Parser;

    use super::{
        BAD_NAME_ERR, BUILT_IN, BUILT_IN_ERR, Language, NAME_BOUND_ERR, add_wasm, keep_store,
        mark_hung, take_store,
    };
    use crate::grammar::GrammarSource;
    use crate::grammar::tests::{FIXTURE_SYMBOL, OK_FIXTURE, TRAP_FIXTURE, fixture_path};

    const JSX_SOURCE: &str = "export const x = <T a={<B c={d} />} />;";
    // The TSX grammar reads `<T>` as an unclosed tag, so this catches the
    // typescript row pointing at the TSX grammar.
    const TYPE_ASSERTION_SOURCE: &str = "const x = <T>y;";
    const UNKNOWN_NAME: &str = "cobol";
    const BUILT_IN_NAME: &str = "rust";
    const NUL_NAME: &str = "a\0b";
    const RUNTIME_NAME: &str = "fixture_runtime";
    const HUNG_AFTER_KEEP_NAME: &str = "fixture_hung_after_keep";
    const HUNG_BEFORE_KEEP_NAME: &str = "fixture_hung_before_keep";

    #[test_case("tsx", JSX_SOURCE)]
    #[test_case("typescript", TYPE_ASSERTION_SOURCE)]
    fn named_grammar_parses_cleanly(name: &str, source: &str) {
        let lang = Language::get(name).unwrap();
        let mut parser = Parser::new();
        parser.set_language(lang.ts()).unwrap();
        assert!(!parser.parse(source, None).unwrap().root_node().has_error());
    }

    #[test]
    fn every_built_in_row_loads() {
        for &(name, _) in BUILT_IN {
            let lang = Language::get(name).unwrap();
            assert_eq!(lang.name(), name);
            Parser::new()
                .set_language(lang.ts())
                .unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }

    #[test]
    fn unknown_name_is_none() {
        assert!(Language::get(UNKNOWN_NAME).is_none());
    }

    #[test_case(BUILT_IN_NAME, None, Some(BUILT_IN_ERR) ; "built_in_name")]
    #[test_case(NUL_NAME, None, Some(BAD_NAME_ERR) ; "nul_in_name")]
    #[test_case(RUNTIME_NAME, Some(OK_FIXTURE), None ; "same_path_twice")]
    #[test_case(RUNTIME_NAME, Some(TRAP_FIXTURE), Some(NAME_BOUND_ERR) ; "another_path")]
    #[tokio::test]
    async fn add_wasm_binds_a_name_once(
        name: &str,
        bound_to: Option<&str>,
        expected_err: Option<&str>,
    ) {
        let _home = isolated_home();
        if let Some(variant) = bound_to {
            add_wasm(
                name,
                GrammarSource::File(fixture_path(variant)),
                Some(FIXTURE_SYMBOL.to_owned()),
            )
            .await
            .unwrap();
        }
        let added = add_wasm(
            name,
            GrammarSource::File(fixture_path(OK_FIXTURE)),
            Some(FIXTURE_SYMBOL.to_owned()),
        )
        .now_or_never()
        .expect("an add after the first load answers without yielding");
        match expected_err {
            None => added.unwrap(),
            Some(expected) => {
                let err = added.unwrap_err();
                assert!(err.starts_with(expected), "{err}");
            }
        }
    }

    #[tokio::test]
    async fn add_wasm_rejects_a_nul_in_the_symbol() {
        let added = add_wasm(
            RUNTIME_NAME,
            GrammarSource::File(fixture_path(OK_FIXTURE)),
            Some(NUL_NAME.to_owned()),
        )
        .await;
        assert_eq!(added.unwrap_err(), BAD_NAME_ERR);
    }

    /// A parse the watchdog gave up on can still finish later. Whichever
    /// comes first, its store must not stay with a language that never
    /// parses again.
    #[test_case(HUNG_AFTER_KEEP_NAME, true ; "store_kept_before_hang")]
    #[test_case(HUNG_BEFORE_KEEP_NAME, false ; "store_kept_after_hang")]
    #[tokio::test]
    async fn hung_language_drops_its_store(name: &str, kept_first: bool) {
        let _home = isolated_home();
        add_wasm(
            name,
            GrammarSource::File(fixture_path(OK_FIXTURE)),
            Some(FIXTURE_SYMBOL.to_owned()),
        )
        .await
        .unwrap();
        let late = take_store(name).expect("the load leaves its store");

        if kept_first {
            keep_store(name, late);
            mark_hung(name);
        } else {
            mark_hung(name);
            keep_store(name, late);
        }

        assert!(take_store(name).is_none());
    }
}
