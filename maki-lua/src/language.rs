use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use tokio::sync::{OnceCell, Semaphore};
use tokio::task;
use tree_sitter::Language as TsLanguage;
use tree_sitter_language::LanguageFn;

use crate::grammar::{self, WORKER_LOST_ERR};

pub const BUILT_IN_ERR: &str = "compiled-in languages can't be replaced";
pub const NAME_BOUND_ERR: &str = "language is already loaded from another path";
pub const BAD_NAME_ERR: &str = "language names may only use ASCII letters, digits and '_'";

/// Grammars compiled into maki, under the names plugins use. Moving one out
/// to a pack means deleting its row and its crate.
const BUILT_IN: &[(&str, LanguageFn)] = &[
    ("bash", tree_sitter_bash::LANGUAGE),
    ("c", tree_sitter_c::LANGUAGE),
    ("c_sharp", tree_sitter_c_sharp::LANGUAGE),
    ("clojure", tree_sitter_clojure_orchard::LANGUAGE),
    ("containerfile", tree_sitter_containerfile::LANGUAGE),
    ("cpp", tree_sitter_cpp::LANGUAGE),
    ("css", tree_sitter_css::LANGUAGE),
    ("dart", tree_sitter_dart::LANGUAGE),
    ("dockerfile", tree_sitter_containerfile::LANGUAGE),
    ("elixir", tree_sitter_elixir::LANGUAGE),
    ("gleam", tree_sitter_gleam::LANGUAGE),
    ("go", tree_sitter_go::LANGUAGE),
    ("hcl", tree_sitter_hcl::LANGUAGE),
    ("html", tree_sitter_html::LANGUAGE),
    ("java", tree_sitter_java::LANGUAGE),
    ("javascript", tree_sitter_javascript::LANGUAGE),
    ("json", tree_sitter_json::LANGUAGE),
    ("kotlin", tree_sitter_kotlin_ng::LANGUAGE),
    ("lua", tree_sitter_lua::LANGUAGE),
    ("make", tree_sitter_make::LANGUAGE),
    ("markdown", tree_sitter_md::LANGUAGE),
    // Markdown parses only blocks and leaves the text inside them (emphasis,
    // code spans, links) to this second grammar.
    ("markdown_inline", tree_sitter_md::INLINE_LANGUAGE),
    ("nix", tree_sitter_nix::LANGUAGE),
    ("php", tree_sitter_php::LANGUAGE_PHP),
    ("python", tree_sitter_python::LANGUAGE),
    ("ruby", tree_sitter_ruby::LANGUAGE),
    ("rust", tree_sitter_rust::LANGUAGE),
    ("scala", tree_sitter_scala::LANGUAGE),
    ("sql", tree_sitter_sequel::LANGUAGE),
    ("starlark", tree_sitter_starlark::LANGUAGE),
    ("swift", tree_sitter_swift::LANGUAGE),
    ("toml", tree_sitter_toml_ng::LANGUAGE),
    ("tsx", tree_sitter_typescript::LANGUAGE_TSX),
    ("typescript", tree_sitter_typescript::LANGUAGE_TYPESCRIPT),
    ("v", tree_sitter_vlang::LANGUAGE),
    ("yaml", tree_sitter_yaml::LANGUAGE),
    ("zig", tree_sitter_zig::LANGUAGE),
];

/// Grammars added at runtime. Each name is leaked once, so a `Language` can
/// carry it around without allocating. Rows are never removed, so the leak
/// can't grow past the rows themselves.
static ROWS: LazyLock<Mutex<HashMap<&'static str, Arc<Row>>>> = LazyLock::new(Mutex::default);

/// A runtime name stays bound to its first canonical path. The first load's
/// outcome, good or bad, stands until restart, so a broken grammar doesn't
/// recompile on every call. Only a load that never got an outcome, like a
/// thread that failed to start, is tried again.
struct Row {
    path: PathBuf,
    loaded: OnceCell<Result<TsLanguage, String>>,
    /// One permit, so a looping grammar strands at most one thread and a
    /// parse's deadline never counts time spent waiting behind another.
    /// Closed for good once the grammar hangs, which also turns away every
    /// parse still waiting.
    parse_gate: Arc<Semaphore>,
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
fn check_name(name: &str) -> Result<(), String> {
    let valid = !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
    valid.then_some(()).ok_or_else(|| BAD_NAME_ERR.to_owned())
}

/// Binds `name` to the grammar at the canonical `path` and loads it once.
/// The load runs in its own task, so a caller that stops waiting doesn't
/// cancel it, and later adds of the name wait on that same load.
pub(crate) async fn add_wasm(name: &str, path: PathBuf, symbol: String) -> Result<(), String> {
    check_name(name)?;
    check_name(&symbol)?;
    if Language::built_in(name).is_some() {
        return Err(format!("{BUILT_IN_ERR}: '{name}'"));
    }
    let row = bind(name, path)?;
    // Answering a repeat add without yielding keeps it usable where Lua can't yield.
    if let Some(loaded) = row.loaded.get() {
        return outcome(loaded);
    }
    let loading = task::spawn(async move {
        row.loaded
            .get_or_try_init(|| grammar::load(row.path.clone(), symbol))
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

fn bind(name: &str, path: PathBuf) -> Result<Arc<Row>, String> {
    let mut rows = lock_rows();
    if let Some(row) = rows.get(name) {
        return if row.path == path {
            Ok(Arc::clone(row))
        } else {
            Err(format!(
                "{NAME_BOUND_ERR}: '{name}' is loaded from {}, not {}",
                row.path.display(),
                path.display()
            ))
        };
    }
    let row = Arc::new(Row {
        path,
        loaded: OnceCell::new(),
        parse_gate: Arc::new(Semaphore::new(1)),
    });
    let name: &'static str = name.to_owned().leak();
    rows.insert(name, Arc::clone(&row));
    Ok(row)
}

pub(crate) fn parse_gate(name: &str) -> Option<Arc<Semaphore>> {
    lock_rows().get(name).map(|row| Arc::clone(&row.parse_gate))
}

pub(crate) fn mark_hung(name: &str) {
    if let Some(row) = lock_rows().get(name) {
        row.parse_gate.close();
    }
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

    use super::{BAD_NAME_ERR, BUILT_IN, BUILT_IN_ERR, Language, NAME_BOUND_ERR, add_wasm};
    use crate::grammar::tests::{FIXTURE_SYMBOL, OK_FIXTURE, TRAP_FIXTURE, fixture_path};

    const JSX_SOURCE: &str = "export const x = <T a={<B c={d} />} />;";
    // The TSX grammar reads `<T>` as an unclosed tag, so this catches the
    // typescript row pointing at the TSX grammar.
    const TYPE_ASSERTION_SOURCE: &str = "const x = <T>y;";
    const CLOJURE_SOURCE: &str = "(ns a.b (:require [c.d :as e]))\n(defn f [x] (inc x))";
    const UNKNOWN_NAME: &str = "cobol";
    const BUILT_IN_NAME: &str = "rust";
    const NUL_NAME: &str = "a\0b";
    const RUNTIME_NAME: &str = "fixture_runtime";

    #[test_case("tsx", JSX_SOURCE)]
    #[test_case("typescript", TYPE_ASSERTION_SOURCE)]
    #[test_case("clojure", CLOJURE_SOURCE)]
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
            add_wasm(name, fixture_path(variant), FIXTURE_SYMBOL.to_owned())
                .await
                .unwrap();
        }
        let added = add_wasm(name, fixture_path(OK_FIXTURE), FIXTURE_SYMBOL.to_owned())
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
        let added = add_wasm(RUNTIME_NAME, fixture_path(OK_FIXTURE), NUL_NAME.to_owned()).await;
        assert_eq!(added.unwrap_err(), BAD_NAME_ERR);
    }
}
