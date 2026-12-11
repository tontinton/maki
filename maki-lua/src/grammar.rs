//! Wasm grammars from packs: loading them, and parsing with them under a
//! deadline.
//!
//! tree-sitter creates the wasmtime `Store` itself, so we can't give it fuel
//! or an epoch, and nothing can stop a scanner stuck in a loop. So Wasm work
//! runs on a thread we are ready to abandon. A spawned task, not the caller,
//! waits out the deadline and writes down what happened. A caller that gives
//! up early (Esc, a shorter tool timeout) still leaves a stuck grammar marked
//! as hung, so the next call doesn't burn another thread on it.

use std::borrow::Cow;
use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::oneshot;
use tokio::task;
use tokio::time::timeout;
use tracing::{info, warn};
use tree_sitter::{Language as TsLanguage, ParseOptions, ParseState, Parser, Tree, WasmStore};
use wasmparser::{BinaryReaderError, ExternalKind, Parser as WasmParser, Payload, TypeRef};
use wasmtime::{Cache, CacheConfig, Config, Engine};

use crate::language::{self, Language, is_valid_name};

const NOT_WASM_ERR: &str = "grammar must be a .wasm or .wasm.zst file";
const NOT_ZSTD_ERR: &str = "grammar is not valid zstd";
const NOT_A_MODULE_ERR: &str = "grammar is not a Wasm module";
const DEBUG_HOOK_IMPORT: &str = "tree_sitter_debug_message";
const DEBUG_HOOK_ERR: &str = "grammar imports a debug hook that writes to stdout";
const BAD_EXPORT_ERR: &str = "grammar export has the wrong signature";
const NO_ENGINE_ERR: &str = "Wasm grammars are unavailable on this host";
const PARSE_FAILED_ERR: &str = "grammar failed to parse";
const HUNG_ERR: &str = "grammar stopped responding and is disabled until maki restarts";
pub(crate) const WORKER_LOST_ERR: &str = "grammar thread ended without an answer";
const THREAD_SPAWN_ERR: &str = "grammar thread failed to start";
const LANGUAGE_FN_PREFIX: &str = "tree_sitter_";
/// Marks the scanner functions some grammars export next to the language one.
const EXTERNAL_SCANNER_MARK: &str = "_external_scanner_";
/// Exports tree-sitter runs while loading a grammar, when the module has them.
const INITIALIZERS: &[&str] = &[
    "_initialize",
    "__wasm_apply_data_relocs",
    "__wasm_call_ctors",
];
/// Grammars run as Cranelift-compiled code, so even a `max_file_size_mb` file
/// parses in well under a second. A parse still going after this is stuck.
const PARSE_DEADLINE: Duration = Duration::from_secs(10);
/// A cold compile was measured at ~15s, and slow hosts need headroom.
const LOAD_DEADLINE: Duration = Duration::from_secs(60);
const WASM_SUFFIX: &str = ".wasm";
const ZSTD_SUFFIX: &str = ".zst";
const CACHE_SUBDIR: &str = "wasmtime";
const THREAD_NAME: &str = "maki-grammar";

/// Lazy, so maki pays nothing until a pack adds a grammar.
static ENGINE: LazyLock<Result<Engine, String>> = LazyLock::new(new_engine);

/// Where a grammar's bytes live. `path` is the grammar's identity either way:
/// a name stays bound to it, and logs and errors show it.
#[derive(Clone)]
pub(crate) enum GrammarSource {
    File(PathBuf),
    /// Shipped inside the binary by a built-in plugin, under a `builtin:` path.
    Bundled {
        path: PathBuf,
        bytes: &'static [u8],
    },
}

impl GrammarSource {
    pub(crate) fn path(&self) -> &Path {
        match self {
            Self::File(path) | Self::Bundled { path, .. } => path,
        }
    }

    /// Always the plain module, so the compile cache keys on the same bytes
    /// whether a grammar ships compressed or not.
    fn bytes(&self) -> Result<Cow<'static, [u8]>, String> {
        let path = self.path();
        let Some((_, compressed)) = grammar_file_name(path) else {
            return Err(format!("{NOT_WASM_ERR}, got {}", path.display()));
        };
        let raw = match self {
            Self::File(path) => {
                Cow::Owned(fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?)
            }
            Self::Bundled { bytes, .. } => Cow::Borrowed(*bytes),
        };
        if !compressed {
            return Ok(raw);
        }
        zstd::decode_all(&*raw)
            .map(Cow::Owned)
            .map_err(|e| format!("{NOT_ZSTD_ERR}: {}: {e}", path.display()))
    }
}

/// The language a grammar file is named after, `html` for both `html.wasm`
/// and `html.wasm.zst`, and whether the file is compressed.
pub(crate) fn grammar_file_name(path: &Path) -> Option<(&str, bool)> {
    let file = path.file_name()?.to_str()?;
    let (file, compressed) = match file.strip_suffix(ZSTD_SUFFIX) {
        Some(file) => (file, true),
        None => (file, false),
    };
    let name = file.strip_suffix(WASM_SUFFIX)?;
    (!name.is_empty()).then_some((name, compressed))
}

fn new_engine() -> Result<Engine, String> {
    let mut config = Config::new();
    match new_cache() {
        Ok(cache) => {
            config.cache(Some(cache));
        }
        Err(error) => warn!(%error, "wasm grammar cache unavailable, compiling uncached"),
    }
    Engine::new(&config).map_err(|e| format!("{NO_ENGINE_ERR}: {e}"))
}

fn new_cache() -> Result<Cache, String> {
    let dir = maki_storage::paths::cache_dir()
        .map_err(|e| e.to_string())?
        .join(CACHE_SUBDIR);
    let mut config = CacheConfig::new();
    config.with_directory(&dir);
    Cache::new(config).map_err(|e| format!("{e} (dir {})", dir.display()))
}

/// A store's linear memory grows by the data of every grammar it ever
/// instantiates and never shrinks, so each language gets a store of its own.
fn new_store() -> Result<WasmStore, String> {
    let engine = ENGINE.as_ref().map_err(Clone::clone)?;
    WasmStore::new(engine).map_err(|e| e.to_string())
}

/// The inner result is the grammar's own outcome, worth remembering. A load
/// past `LOAD_DEADLINE` counts as hung, just like a parse. The outer error
/// means the load never got that far, so a later add may try again. The
/// store comes back too, because it already holds an instance of the
/// grammar and so saves the first parse from making one. Without a
/// `symbol`, `check_module` picks one.
pub(crate) async fn load(
    source: GrammarSource,
    lang: String,
    symbol: Option<String>,
) -> Result<Result<(TsLanguage, WasmStore), String>, String> {
    let worker_source = source.clone();
    let loading =
        spawn_grammar_thread(move || load_wasm(&worker_source, &lang, symbol.as_deref()))?;
    match timeout(LOAD_DEADLINE, loading).await {
        Ok(Ok(loaded)) => Ok(loaded),
        Ok(Err(_)) => Err(WORKER_LOST_ERR.to_owned()),
        Err(_) => {
            warn!(
                path = %source.path().display(),
                limit_ms = LOAD_DEADLINE.as_millis() as u64,
                "wasm grammar load timed out, disabling the language"
            );
            Ok(Err(HUNG_ERR.to_owned()))
        }
    }
}

/// Blocking.
fn load_wasm(
    source: &GrammarSource,
    lang: &str,
    symbol: Option<&str>,
) -> Result<(TsLanguage, WasmStore), String> {
    let started = Instant::now();
    let path = source.path();
    let bytes = source.bytes()?;
    let symbol = check_module(&bytes, lang, symbol)?;
    let mut store = new_store()?;
    let ts = store
        .load_language(&symbol, &bytes)
        .map_err(|e| e.to_string())?;
    info!(
        symbol = symbol.as_str(),
        lang,
        path = %path.display(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "wasm grammar loaded"
    );
    Ok((ts, store))
}

/// tree-sitter calls the language function and the initializers with no
/// arguments, then `ts_assert`s that the call worked. A wrong signature would
/// abort maki, so we check them first. The debug hook `printf`s straight into
/// maki's terminal, so a grammar that even imports it is turned away.
///
/// Returns the symbol to load. Without one, that is {lang} when the module
/// has its language function, or else the module's only language function,
/// since a fork often keeps its own name (`tree_sitter_clojure_orchard`).
/// With none or several, {lang} stays, and the load says it is missing.
fn check_module(bytes: &[u8], lang: &str, symbol: Option<&str>) -> Result<String, String> {
    let not_a_module = |e: BinaryReaderError| format!("{NOT_A_MODULE_ERR}: {e}");
    // Each with whether it has the shape tree-sitter calls it with.
    let mut language_fns: Vec<(&str, bool)> = Vec::new();
    let mut arities = Vec::new();
    let mut func_types = Vec::new();
    for payload in WasmParser::new(0).parse_all(bytes) {
        match payload.map_err(not_a_module)? {
            Payload::TypeSection(reader) => {
                for ty in reader.into_iter_err_on_gc_types() {
                    let ty = ty.map_err(not_a_module)?;
                    arities.push((ty.params().len(), ty.results().len()));
                }
            }
            Payload::ImportSection(reader) => {
                for import in reader.into_imports() {
                    let import = import.map_err(not_a_module)?;
                    if import.name == DEBUG_HOOK_IMPORT {
                        return Err(format!("{DEBUG_HOOK_ERR}: {DEBUG_HOOK_IMPORT}"));
                    }
                    if let TypeRef::Func(ty) | TypeRef::FuncExact(ty) = import.ty {
                        func_types.push(ty);
                    }
                }
            }
            Payload::FunctionSection(reader) => {
                for ty in reader {
                    func_types.push(ty.map_err(not_a_module)?);
                }
            }
            Payload::ExportSection(reader) => {
                for export in reader {
                    let export = export.map_err(not_a_module)?;
                    let is_func =
                        matches!(export.kind, ExternalKind::Func | ExternalKind::FuncExact);
                    let arity = func_types
                        .get(export.index as usize)
                        .and_then(|&ty| arities.get(ty as usize));
                    let has_shape = |results| is_func && arity == Some(&(0, results));
                    if INITIALIZERS.contains(&export.name) {
                        if !has_shape(0) {
                            return Err(format!("{BAD_EXPORT_ERR}: {}", export.name));
                        }
                    } else if let Some(name) = export.name.strip_prefix(LANGUAGE_FN_PREFIX)
                        && !name.contains(EXTERNAL_SCANNER_MARK)
                    {
                        language_fns.push((name, has_shape(1)));
                    }
                }
            }
            _ => {}
        }
    }
    let symbol = symbol.unwrap_or_else(|| detect_symbol(lang, &language_fns));
    match language_fns.iter().find(|&&(name, _)| name == symbol) {
        Some((_, false)) => Err(format!("{BAD_EXPORT_ERR}: {LANGUAGE_FN_PREFIX}{symbol}")),
        _ => Ok(symbol.to_owned()),
    }
}

/// Only a valid name is picked, because `load_language` panics on a NUL.
fn detect_symbol<'a>(lang: &'a str, language_fns: &[(&'a str, bool)]) -> &'a str {
    if language_fns.iter().any(|&(name, _)| name == lang) {
        return lang;
    }
    match language_fns {
        [(only, _)] if is_valid_name(only) => only,
        _ => lang,
    }
}

/// Every parser that may meet a Wasm language is built here. The language's
/// store goes back to it only after a parse that produced a tree, because a
/// trap or a cancel can leave it in a bad state. Without one, a fresh store
/// is made, and `set_language` instantiates the grammar into it.
fn parse_once(lang: &Language, source: &str, deadline: Option<Instant>) -> Result<Tree, String> {
    let mut parser = Parser::new();
    if lang.ts().is_wasm() {
        let store = match language::take_store(lang.name()) {
            Some(store) => store,
            None => new_store()?,
        };
        parser.set_wasm_store(store).map_err(|e| e.to_string())?;
    }
    parser.set_language(lang.ts()).map_err(|e| e.to_string())?;
    let source = source.as_bytes();
    let tree = match deadline {
        None => parser.parse(source, None),
        Some(deadline) => {
            let mut progress = |_: &ParseState| {
                if Instant::now() < deadline {
                    ControlFlow::Continue(())
                } else {
                    ControlFlow::Break(())
                }
            };
            parser.parse_with_options(
                &mut |offset, _| source.get(offset..).unwrap_or_default(),
                None,
                Some(ParseOptions::new().progress_callback(&mut progress)),
            )
        }
    }
    .ok_or_else(|| PARSE_FAILED_ERR.to_owned())?;
    if let Some(store) = parser.take_wasm_store() {
        language::keep_store(lang.name(), store);
    }
    Ok(tree)
}

pub(crate) async fn parse(lang: &Language, source: Arc<str>) -> Result<Tree, String> {
    parse_within(lang, source, PARSE_DEADLINE).await
}

/// A native parse runs inline and never awaits. Nothing could stop it
/// anyway, and staying synchronous keeps it usable where Lua can't yield.
/// Wasm parses of one language take turns, and `limit` starts on this
/// parse's turn. One that has no tree by then, stuck or cancelled by the
/// progress callback, disables its language until maki restarts.
async fn parse_within(lang: &Language, source: Arc<str>, limit: Duration) -> Result<Tree, String> {
    if !lang.ts().is_wasm() {
        return parse_once(lang, &source, None);
    }
    let Some(gate) = language::parse_gate(lang.name()) else {
        return Err(HUNG_ERR.to_owned());
    };
    let Ok(permit) = gate.acquire_owned().await else {
        return Err(HUNG_ERR.to_owned());
    };
    let deadline = Instant::now() + limit;
    let worker_lang = lang.clone();
    let parsing = spawn_grammar_thread(move || parse_once(&worker_lang, &source, Some(deadline)))?;
    let lang = lang.clone();
    // The watchdog keeps the permit until the thread answers or the grammar
    // is marked hung, so a caller that gives up can't let the next parse in early.
    let watchdog = task::spawn(async move {
        let _permit = permit;
        match timeout(limit, parsing).await {
            Ok(Ok(Ok(tree))) => Ok(tree),
            Ok(Ok(Err(failed))) if Instant::now() < deadline => Err(failed),
            Ok(Err(_)) => Err(WORKER_LOST_ERR.to_owned()),
            Ok(Ok(Err(_))) | Err(_) => {
                language::mark_hung(lang.name());
                warn!(
                    lang = lang.name(),
                    limit_ms = limit.as_millis() as u64,
                    "wasm grammar parse timed out, disabling the language"
                );
                Err(HUNG_ERR.to_owned())
            }
        }
    });
    watchdog
        .await
        .unwrap_or_else(|_| Err(WORKER_LOST_ERR.to_owned()))
}

/// A plain thread, not `spawn_blocking`. Dropping the tokio runtime waits for
/// its blocking tasks, so one stuck grammar would hang maki on exit.
fn spawn_grammar_thread<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<oneshot::Receiver<T>, String> {
    let (tx, rx) = oneshot::channel();
    thread::Builder::new()
        .name(THREAD_NAME.to_owned())
        .spawn(move || {
            let _ = tx.send(work());
        })
        .map_err(|e| format!("{THREAD_SPAWN_ERR}: {e}"))?;
    Ok(rx)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs;
    use std::iter;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use futures::{FutureExt, join, poll};
    use maki_providers::test_support::isolated_home;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::time::{self, Instant};

    use super::{
        BAD_EXPORT_ERR, DEBUG_HOOK_ERR, GrammarSource, HUNG_ERR, NOT_A_MODULE_ERR, NOT_WASM_ERR,
        NOT_ZSTD_ERR, PARSE_FAILED_ERR, WASM_SUFFIX, check_module, grammar_file_name, load_wasm,
        parse, parse_within,
    };
    use crate::language::{self, Language, add_wasm};

    pub(crate) const FIXTURE_SYMBOL: &str = "fixture";
    pub(crate) const OK_FIXTURE: &str = "ok";
    pub(crate) const TRAP_FIXTURE: &str = "trap";
    const LOOP_FIXTURE: &str = "loop";
    const FIXTURES_DIR: &str = "tests/fixtures/wasm";
    const SOURCE: &str = "ab ! cd";
    const ROOT_KIND: &str = "source_file";
    const GRAMMAR_FILE: &str = "grammar.wasm";
    const ZSTD_GRAMMAR_FILE: &str = "grammar.wasm.zst";
    const NOT_WASM_FILE: &str = "grammar.so";
    const BARE_ZSTD_FILE: &str = "grammar.zst";
    const GRAMMAR_NAME: &str = "grammar";
    const NAMELESS_FILE: &str = ".wasm";
    const ZSTD_FILE_NAME: &str = "fixture_zstd_file";
    const ZSTD_BUNDLED_NAME: &str = "fixture_zstd_bundled";
    const KEPT_STORE_NAME: &str = "fixture_store_kept";
    const DISCARDED_STORE_NAME: &str = "fixture_store_discarded";
    const GARBAGE: &[u8] = b"not a wasm module";
    const DEBUG_WASM: &[u8] = include_bytes!("../tests/fixtures/wasm/fixture_debug.wasm");
    /// The loop never ends, so any limit times out.
    const LOOP_LIMIT: Duration = Duration::from_millis(100);
    const QUEUED_LIMIT: Duration = Duration::from_secs(10);
    const AWAITED_LOOP_NAME: &str = "fixture_loop_awaited";
    const DROPPED_LOOP_NAME: &str = "fixture_loop_dropped";
    const LANGUAGE_FN: &str = "tree_sitter_fixture";
    const INITIALIZER: &str = "_initialize";
    const OTHER_EXPORT: &str = "other";
    const FORK_LANGUAGE_FN: &str = "tree_sitter_fixture_fork";
    const FORK_SYMBOL: &str = "fixture_fork";
    const GIVEN_SYMBOL: &str = "given";
    const SCANNER_FN: &str = "tree_sitter_fixture_fork_external_scanner_scan";
    const WASM_HEADER: &[u8] = b"\0asm\x01\0\0\0";
    const TYPE_SECTION: u8 = 1;
    const FUNCTION_SECTION: u8 = 3;
    const EXPORT_SECTION: u8 = 7;
    const CODE_SECTION: u8 = 10;
    const FUNC_TYPE: u8 = 0x60;
    const I32: u8 = 0x7f;
    const END: u8 = 0x0b;
    const EXPORT_FUNC: u8 = 0;
    const EXPORT_GLOBAL: u8 = 3;

    pub(crate) fn fixture_path(variant: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(FIXTURES_DIR)
            .join(format!("fixture_{variant}{WASM_SUFFIX}"))
    }

    async fn fixture(variant: &str) -> Language {
        let name = format!("fixture_{variant}");
        add_wasm(
            &name,
            GrammarSource::File(fixture_path(variant)),
            Some(FIXTURE_SYMBOL.to_owned()),
        )
        .await
        .unwrap();
        Language::get(&name).unwrap()
    }

    /// One empty function of `params -> results` i32s, exported as `name`
    /// with `kind`. Only its shape is checked, so nothing else is needed.
    fn module_exporting(name: &str, kind: u8, params: usize, results: usize) -> Vec<u8> {
        let mut types = vec![1, FUNC_TYPE, params as u8];
        types.extend(iter::repeat_n(I32, params));
        types.push(results as u8);
        types.extend(iter::repeat_n(I32, results));
        let mut exports = vec![1, name.len() as u8];
        exports.extend(name.as_bytes());
        exports.extend([kind, 0]);
        let sections = [
            (TYPE_SECTION, types),
            (FUNCTION_SECTION, vec![1, 0]),
            (EXPORT_SECTION, exports),
            (CODE_SECTION, vec![1, 2, 0, END]),
        ];
        let mut module = WASM_HEADER.to_vec();
        for (id, section) in sections {
            module.extend([id, section.len() as u8]);
            module.extend(section);
        }
        module
    }

    /// A bundled source's path is never written, so its bytes can only come
    /// from memory: a read from disk would fail with a different error.
    #[test_case(NOT_WASM_FILE, GARBAGE, false, NOT_WASM_ERR ; "wrong_extension")]
    #[test_case(ZSTD_GRAMMAR_FILE, GARBAGE, false, NOT_ZSTD_ERR ; "not_zstd")]
    #[test_case(GRAMMAR_FILE, GARBAGE, false, NOT_A_MODULE_ERR ; "not_a_module")]
    #[test_case(GRAMMAR_FILE, DEBUG_WASM, false, DEBUG_HOOK_ERR ; "debug_hook_import")]
    #[test_case(ZSTD_GRAMMAR_FILE, GARBAGE, true, NOT_ZSTD_ERR ; "bundled_not_zstd")]
    #[test_case(GRAMMAR_FILE, GARBAGE, true, NOT_A_MODULE_ERR ; "bundled_not_a_module")]
    fn load_rejects(file: &str, bytes: &'static [u8], bundled: bool, expected: &str) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(file);
        let source = if bundled {
            GrammarSource::Bundled { path, bytes }
        } else {
            fs::write(&path, bytes).unwrap();
            GrammarSource::File(path)
        };
        let Err(err) = load_wasm(&source, FIXTURE_SYMBOL, None) else {
            panic!("the grammar loaded");
        };
        assert!(err.starts_with(expected), "{err}");
    }

    #[test_case(GRAMMAR_FILE, Some((GRAMMAR_NAME, false)) ; "plain")]
    #[test_case(ZSTD_GRAMMAR_FILE, Some((GRAMMAR_NAME, true)) ; "compressed")]
    #[test_case(BARE_ZSTD_FILE, None ; "zstd_without_wasm")]
    #[test_case(NOT_WASM_FILE, None ; "other_extension")]
    #[test_case(NAMELESS_FILE, None ; "no_name")]
    fn grammar_file_name_reads_the_language(file: &str, expected: Option<(&str, bool)>) {
        assert_eq!(grammar_file_name(Path::new(file)), expected);
    }

    #[test_case(LANGUAGE_FN, EXPORT_FUNC, 0, 1, true ; "language_fn")]
    #[test_case(LANGUAGE_FN, EXPORT_FUNC, 1, 1, false ; "language_fn_with_an_argument")]
    #[test_case(LANGUAGE_FN, EXPORT_FUNC, 0, 0, false ; "language_fn_without_a_result")]
    #[test_case(LANGUAGE_FN, EXPORT_GLOBAL, 0, 1, false ; "language_fn_not_a_function")]
    #[test_case(INITIALIZER, EXPORT_FUNC, 0, 0, true ; "initializer")]
    #[test_case(INITIALIZER, EXPORT_FUNC, 0, 1, false ; "initializer_with_a_result")]
    #[test_case(OTHER_EXPORT, EXPORT_FUNC, 2, 2, true ; "unrelated_export")]
    fn check_module_guards_called_exports(
        export: &str,
        kind: u8,
        params: usize,
        results: usize,
        accepted: bool,
    ) {
        let checked = check_module(
            &module_exporting(export, kind, params, results),
            FIXTURE_SYMBOL,
            Some(FIXTURE_SYMBOL),
        );
        assert_eq!(checked.is_ok(), accepted, "{checked:?}");
        if let Err(err) = checked {
            assert!(err.starts_with(BAD_EXPORT_ERR), "{err}");
        }
    }

    #[test_case(LANGUAGE_FN, None, FIXTURE_SYMBOL ; "own_language_fn")]
    #[test_case(FORK_LANGUAGE_FN, None, FORK_SYMBOL ; "only_language_fn")]
    #[test_case(FORK_LANGUAGE_FN, Some(GIVEN_SYMBOL), GIVEN_SYMBOL ; "given_symbol_wins")]
    #[test_case(SCANNER_FN, None, FIXTURE_SYMBOL ; "scanner_fn_is_no_language")]
    #[test_case(OTHER_EXPORT, None, FIXTURE_SYMBOL ; "no_language_fn")]
    fn check_module_picks_the_symbol(export: &str, symbol: Option<&str>, expected: &str) {
        let module = module_exporting(export, EXPORT_FUNC, 0, 1);

        let picked = check_module(&module, FIXTURE_SYMBOL, symbol).unwrap();

        assert_eq!(picked, expected);
    }

    #[tokio::test]
    async fn valid_grammar_parses_cleanly() {
        let _home = isolated_home();
        let lang = fixture(OK_FIXTURE).await;
        let tree = parse(&lang, SOURCE.into()).await.unwrap();
        assert!(!tree.root_node().has_error());
        assert_eq!(tree.root_node().kind(), ROOT_KIND);
    }

    /// Compressed here, so the fixtures stay plain `.wasm` like a grammar build
    /// writes them.
    #[test_case(ZSTD_FILE_NAME, false ; "file")]
    #[test_case(ZSTD_BUNDLED_NAME, true ; "bundled")]
    #[tokio::test]
    async fn compressed_grammar_parses_cleanly(name: &str, bundled: bool) {
        let _home = isolated_home();
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(ZSTD_GRAMMAR_FILE);
        let plain = fs::read(fixture_path(OK_FIXTURE)).unwrap();
        let compressed = zstd::encode_all(plain.as_slice(), 0).unwrap();
        let source = if bundled {
            GrammarSource::Bundled {
                path,
                bytes: compressed.leak(),
            }
        } else {
            fs::write(&path, compressed).unwrap();
            GrammarSource::File(path)
        };
        add_wasm(name, source, Some(FIXTURE_SYMBOL.to_owned()))
            .await
            .unwrap();
        let lang = Language::get(name).unwrap();
        let tree = parse(&lang, SOURCE.into()).await.unwrap();
        assert!(!tree.root_node().has_error());
        assert_eq!(tree.root_node().kind(), ROOT_KIND);
    }

    /// The load hands its store to the language, and a parse borrows it.
    #[test_case(KEPT_STORE_NAME, OK_FIXTURE, None ; "healthy_parse_keeps_it")]
    #[test_case(DISCARDED_STORE_NAME, TRAP_FIXTURE, Some(PARSE_FAILED_ERR) ; "trap_discards_it")]
    #[tokio::test]
    async fn language_keeps_one_store(name: &str, variant: &str, expected_err: Option<&str>) {
        let _home = isolated_home();
        add_wasm(
            name,
            GrammarSource::File(fixture_path(variant)),
            Some(FIXTURE_SYMBOL.to_owned()),
        )
        .await
        .unwrap();
        let lang = Language::get(name).unwrap();
        let loaded = language::take_store(name).expect("the load leaves its store");
        language::keep_store(name, loaded);

        let parsed = parse(&lang, SOURCE.into()).await;
        assert_eq!(parsed.as_ref().err().map(String::as_str), expected_err);
        assert_eq!(language::take_store(name).is_some(), expected_err.is_none());
    }

    /// Paused time jumps ahead whenever the runtime idles, so the watchdog's
    /// deadline passes without a real wait. Dropping the first parse is what
    /// a user pressing Esc does, and the grammar must end up hung either way.
    /// The queued parse has a longer limit, so answering before it proves it
    /// never got a thread of its own.
    #[test_case(AWAITED_LOOP_NAME, false ; "awaited")]
    #[test_case(DROPPED_LOOP_NAME, true ; "dropped")]
    #[tokio::test]
    async fn looping_scanner_disables_its_language(name: &str, drop_first: bool) {
        let _home = isolated_home();
        add_wasm(
            name,
            GrammarSource::File(fixture_path(LOOP_FIXTURE)),
            Some(FIXTURE_SYMBOL.to_owned()),
        )
        .await
        .unwrap();
        let lang = Language::get(name).unwrap();
        time::pause();
        let started = Instant::now();

        let mut first = Box::pin(parse_within(&lang, SOURCE.into(), LOOP_LIMIT));
        assert!(
            poll!(&mut first).is_pending(),
            "the parse must still be running"
        );
        let queued = parse_within(&lang, SOURCE.into(), QUEUED_LIMIT);
        let queued = if drop_first {
            drop(first);
            queued.await
        } else {
            let (first, queued) = join!(first, queued);
            assert_eq!(first.unwrap_err(), HUNG_ERR);
            queued
        };
        assert_eq!(queued.unwrap_err(), HUNG_ERR);
        assert!(
            started.elapsed() < QUEUED_LIMIT,
            "the queued parse must not start a thread"
        );

        let retried = parse_within(&lang, SOURCE.into(), LOOP_LIMIT).now_or_never();
        assert_eq!(
            retried
                .expect("a hung grammar answers without a thread")
                .unwrap_err(),
            HUNG_ERR
        );
    }
}
