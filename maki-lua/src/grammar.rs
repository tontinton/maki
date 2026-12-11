//! Wasm grammars: loading each one once per process, and parsing with it
//! under a deadline.
//!
//! tree-sitter creates the wasmtime `Store` itself, so we can't give it fuel
//! or an epoch, and nothing can stop a scanner stuck in a loop. So Wasm work
//! runs on a thread we are ready to abandon. That thread, not the caller,
//! writes down how the work ended, so a caller that gives up early (Esc, a
//! shorter tool timeout) leaves nothing half done.
//!
//! A grammar is trusted native code. Wasm fences off only the lexer and the
//! scanner, and tree-sitter's C trusts the tables a grammar hands it. The
//! checks here catch honest mistakes, not hostile grammars.

use std::any::Any;
use std::borrow::Cow;
use std::collections::HashMap;
use std::convert::identity;
use std::fs::{self, File};
use std::io::{self, Read};
use std::ops::ControlFlow;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant as StdInstant};

use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::{Notify, oneshot};
use tokio::task;
use tokio::time::{Instant, timeout_at};
use tracing::{info, warn};
use tree_sitter::{
    Language as TsLanguage, ParseOptions, ParseState, Parser, Tree, WasmError, WasmErrorKind,
    WasmStore,
};
use wasmparser::{
    BinaryReaderError, Dylink0Subsection, ExternalKind, KnownCustom, MemInfo, Parser as WasmParser,
    Payload, TypeRef,
};
use wasmtime::{Cache, CacheConfig, Config, Engine};
use zstd::stream::Decoder;

pub(crate) const NOT_WASM_ERR: &str = "grammar must be a .wasm or .wasm.zst file";
pub(crate) const NOT_A_FILE_ERR: &str = "grammar is not a regular file";
pub(crate) const NOT_ZSTD_ERR: &str = "grammar is not valid zstd";
pub(crate) const NOT_A_MODULE_ERR: &str = "grammar is not a Wasm module";
pub(crate) const DEBUG_HOOK_ERR: &str = "grammar imports a debug hook that writes to stdout";
pub(crate) const BAD_EXPORT_ERR: &str = "grammar export has the wrong signature";
pub(crate) const BAD_DYLINK_ERR: &str = "grammar needs a dylink.0 section within the size limits";
pub(crate) const TOO_LARGE_ERR: &str = "grammar is larger than the limit";
pub(crate) const NO_ENGINE_ERR: &str = "Wasm grammars are unavailable on this host";
pub(crate) const PARSE_FAILED_ERR: &str = "grammar failed to parse";
pub(crate) const PARSE_DEADLINE_ERR: &str = "grammar did not finish parsing in time";
pub(crate) const LOAD_DEADLINE_ERR: &str = "grammar did not finish loading in time";
pub(crate) const STUCK_ERR: &str =
    "grammar is still busy with an earlier call that never returned after its deadline";
pub(crate) const PANICKED_ERR: &str = "grammar thread panicked";
pub(crate) const WORKER_LOST_ERR: &str = "grammar thread ended without an answer";
pub(crate) const THREAD_SPAWN_ERR: &str = "grammar thread failed to start";
const UNKNOWN_PANIC: &str = "no message";
pub(crate) const PARSER_DIR: &str = "parser";
const WASM_SUFFIX: &str = ".wasm";
const ZSTD_WASM_SUFFIX: &str = ".wasm.zst";
/// Tried in this order, so a plain build sitting next to a compressed one wins.
pub(crate) const GRAMMAR_SUFFIXES: [&str; 2] = [WASM_SUFFIX, ZSTD_WASM_SUFFIX];
const MIB: u64 = 1 << 20;
/// Mirrors wasm_store.c MAX_MEMORY_SIZE. A grammar's data must fit in it, so
/// neither the module nor its memory can usefully be bigger.
const GRAMMAR_MEMORY_LIMIT: u64 = 128 * MIB;
/// tree-sitter grows the host funcref table by a grammar's whole request at
/// load. Real grammars ask for tens to hundreds of entries.
const MAX_TABLE_SIZE: u32 = 1 << 16;
const DEBUG_HOOK_IMPORT: &str = "tree_sitter_debug_message";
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
/// A slow parse is cancelled by its progress check moments after its
/// deadline. A holder still busy this long past its deadline is in code that
/// never checks, like a looping scanner, so the calls queued behind it give
/// up instead of waiting on it.
const STUCK_GRACE: Duration = Duration::from_secs(2);
const CACHE_SUBDIR: &str = "wasmtime";
/// Panics on these threads are caught and reported as errors, so a
/// process-wide panic hook can tell them apart and let them pass.
pub const GRAMMAR_THREAD_NAME: &str = "maki-grammar";

/// Lazy, so maki pays nothing until a plugin adds a grammar.
static ENGINE: LazyLock<Result<Engine, String>> = LazyLock::new(new_engine);

/// Every grammar this process loaded, kept for its whole life. It is bounded
/// by the distinct grammars, and lets every host share one compile.
static GRAMMARS: LazyLock<Mutex<HashMap<GrammarKey, Compiled>>> = LazyLock::new(Mutex::default);

/// The symbol is part of a grammar's identity, so a wrong `symbol_name`
/// caches its failure for itself alone.
#[derive(Clone, PartialEq, Eq, Hash)]
struct GrammarKey {
    digest: [u8; 32],
    symbol: String,
}

enum Compiled {
    Loading {
        stuck_at: Instant,
        done: Arc<Notify>,
    },
    Ready(Arc<WasmGrammar>),
    Failed(String),
}

/// A verdict is about the grammar and stays cached. An environment error is
/// about this moment, so the next add tries again.
#[derive(Debug, Error)]
enum LoadError {
    #[error("{0}")]
    Verdict(String),
    #[error("{0}")]
    Environment(String),
}

pub(crate) enum GrammarSource {
    /// Shipped inside the binary by a built-in plugin.
    Embedded {
        origin: String,
        bytes: &'static [u8],
    },
    File(PathBuf),
}

impl GrammarSource {
    /// What logs and errors show, and what a host binds a name to.
    pub(crate) fn origin(&self) -> String {
        match self {
            Self::Embedded { origin, .. } => origin.clone(),
            Self::File(path) => path.display().to_string(),
        }
    }
}

struct Prepared {
    key: GrammarKey,
    bytes: Cow<'static, [u8]>,
    origin: String,
}

pub(crate) struct WasmGrammar {
    ts: TsLanguage,
    symbol: String,
    origin: String,
    turn: Mutex<Turn>,
    turn_over: Notify,
}

/// Parses with one grammar take turns, because they share its store.
enum Turn {
    Idle(Option<WasmStore>),
    Busy { stuck_at: Instant },
}

pub(crate) fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// `None` when the file is no grammar, else whether it is compressed.
fn is_compressed(path: &Path) -> Option<bool> {
    let file = path.file_name()?.to_str()?;
    let (stem, compressed) = match file.strip_suffix(ZSTD_WASM_SUFFIX) {
        Some(stem) => (stem, true),
        None => (file.strip_suffix(WASM_SUFFIX)?, false),
    };
    (!stem.is_empty()).then_some(compressed)
}

fn new_engine() -> Result<Engine, String> {
    let mut config = Config::new();
    match new_cache() {
        Ok(cache) => {
            config.cache(Some(cache));
        }
        Err(error) => warn!(%error, "wasm grammar cache unavailable, compiling uncached"),
    }
    // Grammars use none of these, and each one is more for a bad grammar to
    // reach. The dylink check keeps memory under the smaller reservation.
    config
        .memory_reservation(GRAMMAR_MEMORY_LIMIT)
        .wasm_gc(false)
        .wasm_function_references(false)
        .wasm_exceptions(false)
        .wasm_memory64(false)
        .wasm_multi_memory(false)
        .wasm_stack_switching(false)
        .wasm_wide_arithmetic(false)
        .wasm_custom_page_sizes(false)
        .wasm_tail_call(false)
        .wasm_relaxed_simd(false)
        .wasm_simd(false);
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
/// instantiates and never shrinks, so each grammar gets a store of its own.
fn new_store() -> Result<WasmStore, String> {
    let engine = ENGINE.as_ref().map_err(Clone::clone)?;
    WasmStore::new(engine).map_err(|e| e.to_string())
}

/// Loads a grammar once per process. Callers with the same bytes and symbol
/// share one load and one `WasmGrammar`. The deadline bounds only how long a
/// caller waits, since the load lands in the cache whenever it ends. Without
/// a `symbol`, `check_module` picks one.
pub(crate) async fn load(
    source: GrammarSource,
    lang: String,
    symbol: Option<String>,
) -> Result<Arc<WasmGrammar>, String> {
    let prepared = task::spawn_blocking(move || prepare(&source, &lang, symbol.as_deref()))
        .await
        .map_err(|_| WORKER_LOST_ERR.to_owned())??;
    let deadline = loop {
        let (stuck_at, done) = {
            let mut grammars = lock_grammars();
            match grammars.get(&prepared.key) {
                Some(Compiled::Ready(grammar)) => return Ok(Arc::clone(grammar)),
                Some(Compiled::Failed(err)) => return Err(err.clone()),
                Some(Compiled::Loading { stuck_at, .. }) if Instant::now() >= *stuck_at => {
                    return Err(STUCK_ERR.to_owned());
                }
                Some(Compiled::Loading { stuck_at, done }) => {
                    (*stuck_at, Arc::clone(done).notified_owned())
                }
                None => {
                    let deadline = Instant::now() + LOAD_DEADLINE;
                    let loading = Compiled::Loading {
                        stuck_at: deadline + STUCK_GRACE,
                        done: Arc::default(),
                    };
                    grammars.insert(prepared.key.clone(), loading);
                    break deadline;
                }
            }
        };
        let _ = timeout_at(stuck_at, done).await;
    };
    start_load(prepared, deadline).await
}

/// Blocking but bounded, so nothing here is worth caching.
fn prepare(source: &GrammarSource, lang: &str, symbol: Option<&str>) -> Result<Prepared, String> {
    let origin = source.origin();
    let Some(compressed) = is_compressed(Path::new(&origin)) else {
        return Err(format!("{NOT_WASM_ERR}, got {origin}"));
    };
    let raw = match source {
        GrammarSource::Embedded { bytes, .. } => Cow::Borrowed(*bytes),
        GrammarSource::File(path) => Cow::Owned(read_file(path, &origin)?),
    };
    // Always the plain module, so the compile cache and the grammar's
    // identity are the same whether it ships compressed or not.
    let bytes = if compressed {
        Cow::Owned(decompress(&raw, &origin)?)
    } else {
        raw
    };
    let symbol = check_module(&bytes, lang, symbol)?;
    let digest = Sha256::digest(&bytes).into();
    Ok(Prepared {
        key: GrammarKey { digest, symbol },
        bytes,
        origin,
    })
}

/// Checked before opening, because opening a FIFO waits for a writer that
/// may never come.
fn read_file(path: &Path, origin: &str) -> Result<Vec<u8>, String> {
    let io_err = |e: io::Error| format!("{origin}: {e}");
    let metadata = fs::metadata(path).map_err(io_err)?;
    if !metadata.is_file() {
        return Err(format!("{NOT_A_FILE_ERR}: {origin}"));
    }
    check_size(metadata.len(), origin)?;
    let file = File::open(path).map_err(io_err)?;
    let mut bytes = Vec::new();
    file.take(GRAMMAR_MEMORY_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(io_err)?;
    check_size(bytes.len() as u64, origin)?;
    Ok(bytes)
}

/// Stops one byte past the limit, so a zstd bomb costs no more than a grammar.
fn decompress(raw: &[u8], origin: &str) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    Decoder::with_buffer(raw)
        .and_then(|decoder| {
            decoder
                .take(GRAMMAR_MEMORY_LIMIT + 1)
                .read_to_end(&mut bytes)
        })
        .map_err(|e| format!("{NOT_ZSTD_ERR}: {origin}: {e}"))?;
    check_size(bytes.len() as u64, origin)?;
    Ok(bytes)
}

fn check_size(len: u64, origin: &str) -> Result<(), String> {
    if len > GRAMMAR_MEMORY_LIMIT {
        return Err(format!(
            "{TOO_LARGE_ERR} of {} MiB: {origin}",
            GRAMMAR_MEMORY_LIMIT / MIB
        ));
    }
    Ok(())
}

async fn start_load(prepared: Prepared, deadline: Instant) -> Result<Arc<WasmGrammar>, String> {
    let Prepared { key, bytes, origin } = prepared;
    let symbol = key.symbol.clone();
    let settled_key = key.clone();
    let worker_origin = origin.clone();
    let loading = match spawn_grammar_thread(
        move || compile(&bytes, symbol, worker_origin),
        move |compiled| {
            settle_load(
                settled_key,
                compiled.map_err(LoadError::Verdict).and_then(identity),
            )
        },
    ) {
        Ok(loading) => loading,
        Err(err) => return settle_load(key, Err(LoadError::Environment(err))),
    };
    match timeout_at(deadline, loading).await {
        Ok(Ok(loaded)) => loaded,
        Ok(Err(_)) => Err(WORKER_LOST_ERR.to_owned()),
        Err(_) => {
            warn!(
                origin = origin.as_str(),
                symbol = key.symbol.as_str(),
                limit_ms = LOAD_DEADLINE.as_millis() as u64,
                "wasm grammar load passed its deadline"
            );
            Err(LOAD_DEADLINE_ERR.to_owned())
        }
    }
}

/// Blocking. Compiling and instantiating are one tree-sitter call.
fn compile(bytes: &[u8], symbol: String, origin: String) -> Result<WasmGrammar, LoadError> {
    let started = StdInstant::now();
    let mut store = new_store().map_err(LoadError::Environment)?;
    let ts = store
        .load_language(&symbol, bytes)
        .map_err(classify_load_error)?;
    info!(
        symbol = symbol.as_str(),
        origin = origin.as_str(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "wasm grammar loaded"
    );
    Ok(WasmGrammar {
        ts,
        symbol,
        origin,
        // It already holds an instance of the grammar, which saves the first
        // parse from making one.
        turn: Mutex::new(Turn::Idle(Some(store))),
        turn_over: Notify::new(),
    })
}

/// tree-sitter's `Allocate` kind reaches Rust as `Other`. Running out of
/// memory says nothing about the grammar, so the next add tries again.
fn classify_load_error(error: WasmError) -> LoadError {
    let message = error.to_string();
    match error.kind {
        WasmErrorKind::Parse | WasmErrorKind::Compile | WasmErrorKind::Instantiate => {
            LoadError::Verdict(message)
        }
        WasmErrorKind::Other => LoadError::Environment(message),
    }
}

/// Runs on the grammar thread, so the outcome lands even when every caller
/// has stopped waiting.
fn settle_load(
    key: GrammarKey,
    compiled: Result<WasmGrammar, LoadError>,
) -> Result<Arc<WasmGrammar>, String> {
    let compiled = compiled.map(Arc::new);
    let mut grammars = lock_grammars();
    let loading = grammars.remove(&key);
    match &compiled {
        Ok(grammar) => {
            grammars.insert(key, Compiled::Ready(Arc::clone(grammar)));
        }
        Err(LoadError::Verdict(err)) => {
            grammars.insert(key, Compiled::Failed(err.clone()));
        }
        Err(LoadError::Environment(_)) => {}
    }
    drop(grammars);
    if let Some(Compiled::Loading { done, .. }) = loading {
        done.notify_waiters();
    }
    compiled.map_err(|err| err.to_string())
}

fn lock_grammars() -> MutexGuard<'static, HashMap<GrammarKey, Compiled>> {
    GRAMMARS.lock().unwrap_or_else(PoisonError::into_inner)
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
    let mut mem_info = None;
    for payload in WasmParser::new(0).parse_all(bytes) {
        match payload.map_err(not_a_module)? {
            Payload::CustomSection(reader) => {
                if let KnownCustom::Dylink0(subsections) = reader.as_known() {
                    for subsection in subsections {
                        // tree-sitter reads only the first one, so a second
                        // would make the checked sizes differ from the used ones.
                        if let Dylink0Subsection::MemInfo(info) =
                            subsection.map_err(not_a_module)?
                            && mem_info.replace(info).is_some()
                        {
                            return Err(format!(
                                "{BAD_DYLINK_ERR}: it has more than one memory info"
                            ));
                        }
                    }
                }
            }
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
    check_mem_info(mem_info)?;
    let symbol = symbol.unwrap_or_else(|| detect_symbol(lang, &language_fns));
    match language_fns.iter().find(|&&(name, _)| name == symbol) {
        Some((_, false)) => Err(format!("{BAD_EXPORT_ERR}: {LANGUAGE_FN_PREFIX}{symbol}")),
        _ => Ok(symbol.to_owned()),
    }
}

/// tree-sitter adds these sizes up in u32 and grows the shared table by the
/// whole request, so oversized ones wrap or eat memory before any limit applies.
fn check_mem_info(mem_info: Option<MemInfo>) -> Result<(), String> {
    let Some(info) = mem_info else {
        return Err(format!("{BAD_DYLINK_ERR}: it is missing"));
    };
    if u64::from(info.memory_size) > GRAMMAR_MEMORY_LIMIT || info.table_size > MAX_TABLE_SIZE {
        return Err(format!(
            "{BAD_DYLINK_ERR}: it asks for {} bytes of memory and {} table entries",
            info.memory_size, info.table_size
        ));
    }
    Ok(())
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

impl WasmGrammar {
    pub(crate) fn ts(&self) -> &TsLanguage {
        &self.ts
    }

    pub(crate) async fn parse(self: &Arc<Self>, source: Arc<str>) -> Result<Tree, String> {
        self.parse_within(source, PARSE_DEADLINE).await
    }

    /// `limit` starts on this parse's turn. A slow parse is cancelled at the
    /// deadline and leaves the grammar ready for the next one. One that is
    /// still running `STUCK_GRACE` later is stuck and keeps its turn, and
    /// later parses fail fast until its thread returns.
    async fn parse_within(
        self: &Arc<Self>,
        source: Arc<str>,
        limit: Duration,
    ) -> Result<Tree, String> {
        let (store, deadline) = self.take_turn(limit).await?;
        let worker = Arc::clone(self);
        let owner = Arc::clone(self);
        let parsing = match spawn_grammar_thread(
            move || parse_once(worker.ts(), store, &source, deadline.into_std()),
            move |parsed| owner.end_turn(parsed.and_then(identity)),
        ) {
            Ok(parsing) => parsing,
            Err(err) => return self.end_turn(Err(err)),
        };
        match timeout_at(deadline, parsing).await {
            Ok(Ok(Ok(tree))) => Ok(tree),
            Ok(Ok(Err(failed))) if Instant::now() < deadline => Err(failed),
            Ok(Err(_)) => Err(WORKER_LOST_ERR.to_owned()),
            Ok(Ok(Err(_))) | Err(_) => {
                warn!(
                    origin = self.origin.as_str(),
                    symbol = self.symbol.as_str(),
                    limit_ms = limit.as_millis() as u64,
                    "wasm grammar parse passed its deadline"
                );
                Err(PARSE_DEADLINE_ERR.to_owned())
            }
        }
    }

    async fn take_turn(&self, limit: Duration) -> Result<(Option<WasmStore>, Instant), String> {
        loop {
            let (stuck_at, turn_over) = {
                let mut turn = self.lock_turn();
                match &mut *turn {
                    Turn::Idle(store) => {
                        let store = store.take();
                        let deadline = Instant::now() + limit;
                        let stuck_at = deadline + STUCK_GRACE;
                        *turn = Turn::Busy { stuck_at };
                        return Ok((store, deadline));
                    }
                    Turn::Busy { stuck_at } if Instant::now() >= *stuck_at => {
                        return Err(STUCK_ERR.to_owned());
                    }
                    // Made under the lock, so the end of this turn cannot slip by.
                    Turn::Busy { stuck_at } => (*stuck_at, self.turn_over.notified()),
                }
            };
            let _ = timeout_at(stuck_at, turn_over).await;
        }
    }

    /// The store goes back only after a parse that produced a tree, because a
    /// trap or a cancel can leave it in a bad state.
    fn end_turn(&self, parsed: Result<(Tree, Option<WasmStore>), String>) -> Result<Tree, String> {
        let (tree, store) = match parsed {
            Ok((tree, store)) => (Ok(tree), store),
            Err(err) => (Err(err), None),
        };
        *self.lock_turn() = Turn::Idle(store);
        self.turn_over.notify_waiters();
        tree
    }

    fn lock_turn(&self) -> MutexGuard<'_, Turn> {
        self.turn.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Without a store, a fresh one is made, and `set_language` instantiates the
/// grammar into it.
fn parse_once(
    ts: &TsLanguage,
    store: Option<WasmStore>,
    source: &str,
    deadline: StdInstant,
) -> Result<(Tree, Option<WasmStore>), String> {
    let mut parser = Parser::new();
    let store = match store {
        Some(store) => store,
        None => new_store()?,
    };
    parser.set_wasm_store(store).map_err(|e| e.to_string())?;
    parser.set_language(ts).map_err(|e| e.to_string())?;
    let source = source.as_bytes();
    let mut progress = |_: &ParseState| {
        if StdInstant::now() < deadline {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        }
    };
    let tree = parser
        .parse_with_options(
            &mut |offset, _| source.get(offset..).unwrap_or_default(),
            None,
            Some(ParseOptions::new().progress_callback(&mut progress)),
        )
        .ok_or_else(|| PARSE_FAILED_ERR.to_owned())?;
    Ok((tree, parser.take_wasm_store()))
}

/// A plain thread, not `spawn_blocking`. Dropping the tokio runtime waits for
/// its blocking tasks, so one stuck grammar would hang maki on exit. `settle`
/// runs even after a panic, so shared state never stays half updated.
pub(crate) fn spawn_grammar_thread<T, R: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    settle: impl FnOnce(Result<T, String>) -> R + Send + 'static,
) -> Result<oneshot::Receiver<R>, String> {
    let (tx, rx) = oneshot::channel();
    thread::Builder::new()
        .name(GRAMMAR_THREAD_NAME.to_owned())
        .spawn(move || {
            let outcome = panic::catch_unwind(AssertUnwindSafe(work))
                .map_err(|payload| format!("{PANICKED_ERR}: {}", panic_message(&*payload)));
            let _ = tx.send(settle(outcome));
        })
        .map_err(|e| format!("{THREAD_SPAWN_ERR}: {e}"))?;
    Ok(rx)
}

fn panic_message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or(UNKNOWN_PANIC)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs::{self, File};
    use std::io::{self, Read};
    use std::iter;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use futures::{FutureExt, join, poll};
    use maki_providers::test_support::isolated_home;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::time::{self, Instant};
    use wasmtime::Module;
    use zstd::stream::Encoder;

    use super::{
        BAD_DYLINK_ERR, BAD_EXPORT_ERR, DEBUG_HOOK_ERR, ENGINE, GRAMMAR_MEMORY_LIMIT,
        GrammarSource, MAX_TABLE_SIZE, NOT_A_FILE_ERR, NOT_A_MODULE_ERR, NOT_WASM_ERR,
        NOT_ZSTD_ERR, PARSE_DEADLINE_ERR, PARSE_FAILED_ERR, STUCK_ERR, STUCK_GRACE, TOO_LARGE_ERR,
        Turn, WASM_SUFFIX, WasmGrammar, check_module, compile, is_compressed, load, prepare,
    };

    pub(crate) const FIXTURE_SYMBOL: &str = "fixture";
    pub(crate) const OK_FIXTURE: &str = "ok";
    pub(crate) const TRAP_FIXTURE: &str = "trap";
    const LOOP_FIXTURE: &str = "loop";
    const FIXTURES_DIR: &str = "tests/fixtures/wasm";
    const SOURCE: &str = "ab ! cd ";
    /// Enough tokens that the parse reaches tree-sitter's progress check.
    const LONG_SOURCE_REPEATS: usize = 10_000;
    const ROOT_KIND: &str = "source_file";
    const GRAMMAR_FILE: &str = "grammar.wasm";
    const OTHER_GRAMMAR_FILE: &str = "other.wasm";
    const ZSTD_GRAMMAR_FILE: &str = "grammar.wasm.zst";
    const NOT_WASM_FILE: &str = "grammar.so";
    const BARE_ZSTD_FILE: &str = "grammar.zst";
    const NAMELESS_FILE: &str = ".wasm";
    const WRONG_SYMBOL: &str = "wrong";
    const ZSTD_LEVEL: i32 = 0;
    const GARBAGE: &[u8] = b"not a wasm module";
    const DEBUG_WASM: &[u8] = include_bytes!("../tests/fixtures/wasm/fixture_debug.wasm");
    /// The loop never ends, so any limit runs out.
    const LOOP_LIMIT: Duration = Duration::from_millis(100);
    const QUEUED_LIMIT: Duration = Duration::from_secs(10);
    const LANGUAGE_FN: &str = "tree_sitter_fixture";
    const INITIALIZER: &str = "_initialize";
    const OTHER_EXPORT: &str = "other";
    const FORK_LANGUAGE_FN: &str = "tree_sitter_fixture_fork";
    const FORK_SYMBOL: &str = "fixture_fork";
    const GIVEN_SYMBOL: &str = "given";
    const SCANNER_FN: &str = "tree_sitter_fixture_fork_external_scanner_scan";
    const MEMORY_LIMIT: u32 = GRAMMAR_MEMORY_LIMIT as u32;
    const FITTING_MEM_INFO: (u32, u32) = (MEMORY_LIMIT, MAX_TABLE_SIZE);
    const FITTING_DYLINK: &[(u32, u32)] = &[FITTING_MEM_INFO];
    const NO_DYLINK: &[(u32, u32)] = &[];
    const OVERSIZED_MEM_INFO: (u32, u32) = (MEMORY_LIMIT + 1, MAX_TABLE_SIZE);
    const WASM_HEADER: &[u8] = b"\0asm\x01\0\0\0";
    const CUSTOM_SECTION: u8 = 0;
    const TYPE_SECTION: u8 = 1;
    const FUNCTION_SECTION: u8 = 3;
    const MEMORY_SECTION: u8 = 5;
    const EXPORT_SECTION: u8 = 7;
    const CODE_SECTION: u8 = 10;
    const DYLINK_SECTION: &str = "dylink.0";
    const DYLINK_MEM_INFO: u8 = 1;
    const NO_ALIGNMENT: u8 = 0;
    const FUNC_TYPE: u8 = 0x60;
    const I32: u8 = 0x7f;
    const END: u8 = 0x0b;
    const EXPORT_FUNC: u8 = 0;
    const EXPORT_GLOBAL: u8 = 3;
    const MIN_ONLY: u8 = 0;
    const MIN_ONLY_64: u8 = 4;
    const ONE_PAGE: u8 = 1;
    const LEB_BITS: u32 = 7;
    const LEB_LOW_BITS: u32 = 0x7f;
    const LEB_MORE: u8 = 0x80;

    pub(crate) fn fixture_path(variant: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(FIXTURES_DIR)
            .join(format!("fixture_{variant}{WASM_SUFFIX}"))
    }

    /// Kept out of the process-wide cache, so a test that cancels, traps or
    /// strands a parse never trips up another test sharing the process.
    fn private_fixture(variant: &str) -> Arc<WasmGrammar> {
        let bytes = fs::read(fixture_path(variant)).unwrap();
        Arc::new(compile(&bytes, FIXTURE_SYMBOL.to_owned(), variant.to_owned()).unwrap())
    }

    async fn load_file(path: PathBuf) -> Result<Arc<WasmGrammar>, String> {
        load(
            GrammarSource::File(path),
            FIXTURE_SYMBOL.to_owned(),
            Some(FIXTURE_SYMBOL.to_owned()),
        )
        .await
    }

    fn leb128(mut value: u32) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let byte = (value & LEB_LOW_BITS) as u8;
            value >>= LEB_BITS;
            if value == 0 {
                out.push(byte);
                return out;
            }
            out.push(byte | LEB_MORE);
        }
    }

    fn module(sections: Vec<(u8, Vec<u8>)>) -> Vec<u8> {
        let mut module = WASM_HEADER.to_vec();
        for (id, section) in sections {
            module.push(id);
            module.extend(leb128(section.len() as u32));
            module.extend(section);
        }
        module
    }

    /// One dylink.0 section with a memory info subsection per entry.
    fn dylink_section(mem_infos: &[(u32, u32)]) -> Vec<u8> {
        let mut section = leb128(DYLINK_SECTION.len() as u32);
        section.extend(DYLINK_SECTION.as_bytes());
        for &(memory_size, table_size) in mem_infos {
            let mut mem_info = leb128(memory_size);
            mem_info.push(NO_ALIGNMENT);
            mem_info.extend(leb128(table_size));
            mem_info.push(NO_ALIGNMENT);
            section.push(DYLINK_MEM_INFO);
            section.extend(leb128(mem_info.len() as u32));
            section.extend(mem_info);
        }
        section
    }

    /// One empty function of `params -> results` i32s, exported as `name`
    /// with `kind`. Only its shape is checked, so nothing else is needed.
    /// An empty `mem_infos` leaves the dylink.0 section out.
    fn module_exporting(
        name: &str,
        kind: u8,
        params: usize,
        results: usize,
        mem_infos: &[(u32, u32)],
    ) -> Vec<u8> {
        let mut types = vec![1, FUNC_TYPE, params as u8];
        types.extend(iter::repeat_n(I32, params));
        types.push(results as u8);
        types.extend(iter::repeat_n(I32, results));
        let mut exports = vec![1, name.len() as u8];
        exports.extend(name.as_bytes());
        exports.extend([kind, 0]);
        let dylink = (!mem_infos.is_empty()).then(|| (CUSTOM_SECTION, dylink_section(mem_infos)));
        module(
            dylink
                .into_iter()
                .chain([
                    (TYPE_SECTION, types),
                    (FUNCTION_SECTION, vec![1, 0]),
                    (EXPORT_SECTION, exports),
                    (CODE_SECTION, vec![1, 2, 0, END]),
                ])
                .collect(),
        )
    }

    fn write_grammar(dir: &Path, file: &str, bytes: &[u8]) -> GrammarSource {
        let path = dir.join(file);
        fs::write(&path, bytes).unwrap();
        GrammarSource::File(path)
    }

    fn wrong_extension(dir: &Path) -> GrammarSource {
        write_grammar(dir, NOT_WASM_FILE, GARBAGE)
    }

    fn not_zstd(dir: &Path) -> GrammarSource {
        write_grammar(dir, ZSTD_GRAMMAR_FILE, GARBAGE)
    }

    fn not_a_module(dir: &Path) -> GrammarSource {
        write_grammar(dir, GRAMMAR_FILE, GARBAGE)
    }

    fn debug_hook(dir: &Path) -> GrammarSource {
        write_grammar(dir, GRAMMAR_FILE, DEBUG_WASM)
    }

    /// Its origin is never written, so its bytes can only come from memory:
    /// a read from disk would fail with a different error.
    fn embedded_not_zstd(_: &Path) -> GrammarSource {
        GrammarSource::Embedded {
            origin: ZSTD_GRAMMAR_FILE.to_owned(),
            bytes: GARBAGE,
        }
    }

    fn directory(dir: &Path) -> GrammarSource {
        let path = dir.join(GRAMMAR_FILE);
        fs::create_dir(&path).unwrap();
        GrammarSource::File(path)
    }

    /// Opening it would block until a writer came, so the test would hang.
    #[cfg(target_os = "linux")]
    fn fifo(dir: &Path) -> GrammarSource {
        use rustix::fs::{CWD, Mode, mkfifoat};
        let path = dir.join(GRAMMAR_FILE);
        mkfifoat(CWD, &path, Mode::RUSR | Mode::WUSR).unwrap();
        GrammarSource::File(path)
    }

    /// Sparse, so the test allocates nothing for it.
    fn file_over_limit(dir: &Path) -> GrammarSource {
        let path = dir.join(GRAMMAR_FILE);
        File::create(&path)
            .unwrap()
            .set_len(GRAMMAR_MEMORY_LIMIT + 1)
            .unwrap();
        GrammarSource::File(path)
    }

    /// Zeros compress to almost nothing, so the file stays tiny.
    fn zstd_bomb(dir: &Path) -> GrammarSource {
        let path = dir.join(ZSTD_GRAMMAR_FILE);
        let mut encoder = Encoder::new(File::create(&path).unwrap(), ZSTD_LEVEL).unwrap();
        io::copy(
            &mut io::repeat(0).take(GRAMMAR_MEMORY_LIMIT + 1),
            &mut encoder,
        )
        .unwrap();
        encoder.finish().unwrap();
        GrammarSource::File(path)
    }

    #[test_case(wrong_extension, NOT_WASM_ERR ; "wrong_extension")]
    #[test_case(not_zstd, NOT_ZSTD_ERR ; "not_zstd")]
    #[test_case(not_a_module, NOT_A_MODULE_ERR ; "not_a_module")]
    #[test_case(debug_hook, DEBUG_HOOK_ERR ; "debug_hook_import")]
    #[test_case(embedded_not_zstd, NOT_ZSTD_ERR ; "embedded_not_zstd")]
    #[test_case(file_over_limit, TOO_LARGE_ERR ; "file_over_the_limit")]
    #[test_case(zstd_bomb, TOO_LARGE_ERR ; "zstd_bomb")]
    #[test_case(directory, NOT_A_FILE_ERR ; "directory")]
    #[cfg_attr(target_os = "linux", test_case(fifo, NOT_A_FILE_ERR ; "fifo"))]
    fn prepare_rejects(source: fn(&Path) -> GrammarSource, expected: &str) {
        let dir = TempDir::new().unwrap();

        let prepared = prepare(&source(dir.path()), FIXTURE_SYMBOL, None);

        let err = prepared.err().expect("the grammar was accepted");
        assert!(err.starts_with(expected), "{err}");
    }

    #[test_case(GRAMMAR_FILE, Some(false) ; "plain")]
    #[test_case(ZSTD_GRAMMAR_FILE, Some(true) ; "compressed")]
    #[test_case(BARE_ZSTD_FILE, None ; "zstd_without_wasm")]
    #[test_case(NOT_WASM_FILE, None ; "other_extension")]
    #[test_case(NAMELESS_FILE, None ; "no_name")]
    fn is_compressed_reads_the_suffix(file: &str, expected: Option<bool>) {
        assert_eq!(is_compressed(Path::new(file)), expected);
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
            &module_exporting(export, kind, params, results, FITTING_DYLINK),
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
        let module = module_exporting(export, EXPORT_FUNC, 0, 1, FITTING_DYLINK);

        let picked = check_module(&module, FIXTURE_SYMBOL, symbol).unwrap();

        assert_eq!(picked, expected);
    }

    #[test_case(FITTING_DYLINK, true ; "at_the_limits")]
    #[test_case(NO_DYLINK, false ; "no_dylink")]
    #[test_case(&[OVERSIZED_MEM_INFO], false ; "memory_over_limit")]
    #[test_case(&[(MEMORY_LIMIT, MAX_TABLE_SIZE + 1)], false ; "table_over_limit")]
    #[test_case(&[FITTING_MEM_INFO, FITTING_MEM_INFO], false ; "two_mem_infos")]
    #[test_case(&[OVERSIZED_MEM_INFO, FITTING_MEM_INFO], false ; "oversized_first_mem_info")]
    fn check_module_bounds_dylink(mem_infos: &[(u32, u32)], accepted: bool) {
        let module = module_exporting(LANGUAGE_FN, EXPORT_FUNC, 0, 1, mem_infos);

        let checked = check_module(&module, FIXTURE_SYMBOL, None);

        assert_eq!(checked.is_ok(), accepted, "{checked:?}");
        if let Err(err) = checked {
            assert!(err.starts_with(BAD_DYLINK_ERR), "{err}");
        }
    }

    #[test_case(&[1, MIN_ONLY, ONE_PAGE], true ; "one_memory")]
    #[test_case(&[2, MIN_ONLY, ONE_PAGE, MIN_ONLY, ONE_PAGE], false ; "two_memories")]
    #[test_case(&[1, MIN_ONLY_64, ONE_PAGE], false ; "memory64")]
    fn engine_refuses_unused_features(memories: &[u8], accepted: bool) {
        let _home = isolated_home();
        let engine = ENGINE.as_ref().unwrap();

        let validated =
            Module::validate(engine, &module(vec![(MEMORY_SECTION, memories.to_vec())]));

        assert_eq!(validated.is_ok(), accepted, "{validated:?}");
    }

    #[tokio::test]
    async fn same_bytes_share_one_grammar() {
        let _home = isolated_home();
        let dir = TempDir::new().unwrap();
        let paths = [GRAMMAR_FILE, OTHER_GRAMMAR_FILE].map(|file| dir.path().join(file));
        for path in &paths {
            fs::copy(fixture_path(OK_FIXTURE), path).unwrap();
        }
        let [first, second] = paths;

        let first = load_file(first).await.unwrap();
        let second = load_file(second).await.unwrap();

        assert!(Arc::ptr_eq(&first, &second));
    }

    #[tokio::test]
    async fn wrong_symbol_poisons_nobody() {
        let _home = isolated_home();
        let wrong = load(
            GrammarSource::File(fixture_path(OK_FIXTURE)),
            FIXTURE_SYMBOL.to_owned(),
            Some(WRONG_SYMBOL.to_owned()),
        )
        .await;
        assert!(wrong.is_err(), "a missing symbol loaded");

        let grammar = load_file(fixture_path(OK_FIXTURE)).await.unwrap();

        assert_eq!(grammar.symbol, FIXTURE_SYMBOL);
    }

    /// Compressed here, so the fixtures stay plain `.wasm` like a grammar build
    /// writes them.
    #[test_case(false ; "file")]
    #[test_case(true ; "embedded")]
    #[tokio::test]
    async fn compressed_grammar_parses_cleanly(embedded: bool) {
        let _home = isolated_home();
        let dir = TempDir::new().unwrap();
        let plain = fs::read(fixture_path(OK_FIXTURE)).unwrap();
        let compressed = zstd::encode_all(plain.as_slice(), ZSTD_LEVEL).unwrap();
        let source = if embedded {
            GrammarSource::Embedded {
                origin: ZSTD_GRAMMAR_FILE.to_owned(),
                bytes: compressed.leak(),
            }
        } else {
            write_grammar(dir.path(), ZSTD_GRAMMAR_FILE, &compressed)
        };
        let grammar = load(source, FIXTURE_SYMBOL.to_owned(), None).await.unwrap();

        let tree = grammar.parse(SOURCE.into()).await.unwrap();

        assert!(!tree.root_node().has_error());
        assert_eq!(tree.root_node().kind(), ROOT_KIND);
    }

    #[test_case(OK_FIXTURE, None, true ; "tree_keeps_it")]
    #[test_case(TRAP_FIXTURE, Some(PARSE_FAILED_ERR), false ; "trap_discards_it")]
    #[tokio::test]
    async fn store_kept_only_after_a_tree(variant: &str, expected_err: Option<&str>, kept: bool) {
        let _home = isolated_home();
        let grammar = private_fixture(variant);

        let parsed = grammar.parse(SOURCE.into()).await;

        assert_eq!(parsed.err().as_deref(), expected_err);
        assert!(matches!(&*grammar.lock_turn(), Turn::Idle(store) if store.is_some() == kept));
    }

    /// A zero limit gives up before the grammar thread is done. The test
    /// waits for that thread to end the turn, or on a slow machine the next
    /// parse could find it still busy past the grace.
    #[tokio::test]
    async fn deadline_cancel_leaves_grammar_usable() {
        let _home = isolated_home();
        let grammar = private_fixture(OK_FIXTURE);
        let turn_over = grammar.turn_over.notified();

        let cancelled = grammar
            .parse_within(SOURCE.repeat(LONG_SOURCE_REPEATS).into(), Duration::ZERO)
            .await;
        assert_eq!(cancelled.err().as_deref(), Some(PARSE_DEADLINE_ERR));
        turn_over.await;

        let tree = grammar.parse(SOURCE.into()).await.unwrap();
        assert!(!tree.root_node().has_error());
    }

    /// Paused time jumps ahead whenever the runtime idles, so the deadline
    /// passes without a real wait. Dropping the first parse is what a user
    /// pressing Esc does, and the grammar must stay stuck either way. The
    /// queued parse has a longer limit, so answering before it proves it
    /// never got a turn of its own.
    #[test_case(false ; "awaited")]
    #[test_case(true ; "dropped")]
    #[tokio::test]
    async fn stuck_grammar_fails_fast(drop_first: bool) {
        let _home = isolated_home();
        let grammar = private_fixture(LOOP_FIXTURE);
        time::pause();
        let started = Instant::now();

        let mut first = Box::pin(grammar.parse_within(SOURCE.into(), LOOP_LIMIT));
        assert!(
            poll!(&mut first).is_pending(),
            "the parse must still be running"
        );
        let queued = grammar.parse_within(SOURCE.into(), QUEUED_LIMIT);
        let queued = if drop_first {
            drop(first);
            queued.await
        } else {
            let (first, queued) = join!(first, queued);
            assert_eq!(first.err().as_deref(), Some(PARSE_DEADLINE_ERR));
            queued
        };
        assert_eq!(queued.err().as_deref(), Some(STUCK_ERR));
        assert!(
            started.elapsed() < QUEUED_LIMIT,
            "the queued parse must not wait out its own limit"
        );

        let retried = grammar
            .parse_within(SOURCE.into(), LOOP_LIMIT)
            .now_or_never();
        assert_eq!(
            retried
                .expect("a stuck grammar answers at once")
                .err()
                .as_deref(),
            Some(STUCK_ERR)
        );
    }

    /// The holder is past its deadline, where its progress check cancels it,
    /// but its thread has not returned yet. Holding the turn by hand keeps
    /// the timing in the test's control. Time resumes before the queued parse
    /// runs, so its real parse thread is not raced by paused time.
    #[test_case(true ; "holder_returns_within_the_grace")]
    #[test_case(false ; "holder_never_returns")]
    #[tokio::test]
    async fn queued_parse_waits_out_the_grace(holder_returns: bool) {
        let _home = isolated_home();
        let grammar = private_fixture(OK_FIXTURE);
        time::pause();
        let _turn = grammar.take_turn(LOOP_LIMIT).await.unwrap();
        time::advance(LOOP_LIMIT).await;

        let mut queued = Box::pin(grammar.parse_within(SOURCE.into(), QUEUED_LIMIT));
        assert!(
            poll!(&mut queued).is_pending(),
            "a holder at its deadline is not stuck yet"
        );

        if holder_returns {
            grammar
                .end_turn(Err(PARSE_FAILED_ERR.to_owned()))
                .unwrap_err();
            time::resume();
            let tree = queued.await.unwrap();
            assert!(!tree.root_node().has_error());
        } else {
            time::advance(STUCK_GRACE).await;
            assert_eq!(queued.await.err().as_deref(), Some(STUCK_ERR));
        }
    }
}
