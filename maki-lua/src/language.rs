use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use include_dir::File;
use maki_storage::paths::canonicalize_strict;
use mlua::{AppDataRef, Lua};
use tree_sitter::{Language as TsLanguage, Parser, Tree};
use tree_sitter_language::LanguageFn;

use crate::grammar::{
    self, GRAMMAR_SUFFIXES, GrammarSource, PARSE_FAILED_ERR, PARSER_DIR, WasmGrammar, is_valid_name,
};
use crate::loader::BundledPlugin;
use crate::plugin_permissions::{Permission, PluginPermissions, grant_hint};

pub const BUILT_IN_ERR: &str = "compiled-in languages can't be replaced";
pub const NAME_BOUND_ERR: &str = "language name is already bound to another grammar";
pub(crate) const BAD_NAME_ERR: &str = "language names may only use ASCII letters, digits and '_'";
pub const LANG_NOT_FOUND_ERR: &str = "language not found";
pub const GRAMMAR_NEEDS_RUN_ERR: &str = "a grammar from a package needs the 'run' permission";
pub const BUILTIN_SHIPS_ERR: &str = "language ships with a built-in plugin";
pub const GRAMMAR_NOT_FOUND_ERR: &str = "grammar not found";
const NO_HOST_ERR: &str = "this Lua state keeps no languages";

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

/// Built once, so handing out a compiled-in language only bumps refcounts.
static BUILT_INS: LazyLock<HashMap<&'static str, Language>> = LazyLock::new(|| {
    BUILT_IN
        .iter()
        .map(|&(name, ts)| {
            let lang = Language {
                name: Arc::from(name),
                ts: ts.into(),
                wasm: None,
            };
            (name, lang)
        })
        .collect()
});

/// A tree-sitter grammar under the name plugins look it up by.
#[derive(Clone)]
pub struct Language {
    name: Arc<str>,
    ts: TsLanguage,
    /// Set for a Wasm grammar, whose parses run on its own thread.
    wasm: Option<Arc<WasmGrammar>>,
}

impl PartialEq for Language {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.ts == other.ts
    }
}

impl Eq for Language {}

impl Hash for Language {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.name.hash(state);
        self.ts.hash(state);
    }
}

impl Language {
    /// Compiled-in names come first, so no plugin can shadow them. Then the
    /// names this Lua state bound with `add`.
    pub fn get(lua: &Lua, name: &str) -> Option<Self> {
        Self::built_in(name).or_else(|| {
            let host = lua.app_data_ref::<HostLanguages>()?;
            let lang = host.lock().bound.get(name)?.lang.clone();
            Some(lang)
        })
    }

    /// Only the grammars compiled into maki, for callers that parse
    /// synchronously and so could never stop a looping Wasm scanner.
    pub fn built_in(name: &str) -> Option<Self> {
        BUILT_INS.get(name).cloned()
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn ts(&self) -> &TsLanguage {
        &self.ts
    }

    /// A native parse runs inline and never awaits. Nothing could stop it
    /// anyway, and staying synchronous keeps it usable where Lua can't yield.
    pub(crate) async fn parse(&self, source: Arc<str>) -> Result<Tree, String> {
        if let Some(grammar) = &self.wasm {
            return grammar.parse(source).await;
        }
        let mut parser = Parser::new();
        parser.set_language(&self.ts).map_err(|e| e.to_string())?;
        parser
            .parse(source.as_bytes(), None)
            .ok_or_else(|| PARSE_FAILED_ERR.to_owned())
    }
}

/// The languages one Lua state knows by name, and who may provide them.
/// `/reload` starts a new state, so a fixed grammar, a disabled built-in
/// plugin or a removed package all take effect without a restart. The lock
/// is never held across an `.await` or a Lua call.
#[derive(Default)]
pub(crate) struct HostLanguages(Mutex<Hosted>);

impl HostLanguages {
    fn lock(&self) -> MutexGuard<'_, Hosted> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Built-in plugins and packages sit in separate lists, so built-ins are
/// always searched first, whatever order they loaded in.
#[derive(Default)]
struct Hosted {
    bound: HashMap<Arc<str>, Bound>,
    builtins: Vec<&'static BundledPlugin>,
    packs: Vec<PackProvider>,
}

struct Bound {
    /// Where the grammar came from, so a second add of the same file can
    /// answer at once and one of another file is told what holds the name.
    origin: String,
    lang: Language,
}

/// A plugin whose `parser/` directory `add` searches by name.
pub(crate) enum Provider {
    Bundled(&'static BundledPlugin),
    Pack(PackProvider),
}

pub(crate) struct PackProvider {
    pub(crate) name: Arc<str>,
    pub(crate) dir: PathBuf,
    /// The package's own grants. Shipping a grammar is shipping native code,
    /// so it needs `run`, whoever asks for the language.
    pub(crate) permissions: PluginPermissions,
}

/// Called once while the Lua state is built, before any plugin runs, so no
/// one can be holding the app data it replaces.
pub(crate) fn install(lua: &Lua) {
    lua.set_app_data(HostLanguages::default());
}

/// A plugin loading again keeps its place in the search order.
pub(crate) fn add_provider(lua: &Lua, provider: Provider) {
    let Some(host) = lua.app_data_ref::<HostLanguages>() else {
        return;
    };
    let mut hosted = host.lock();
    match provider {
        Provider::Bundled(plugin) => {
            let builtins = &mut hosted.builtins;
            if !builtins.iter().any(|known| known.name == plugin.name) {
                builtins.push(plugin);
            }
        }
        Provider::Pack(pack) => {
            let packs = &mut hosted.packs;
            match packs.iter_mut().find(|known| known.name == pack.name) {
                Some(known) => *known = pack,
                None => packs.push(pack),
            }
        }
    }
}

/// A grammar is findable only while the plugin that ships it is loaded.
pub(crate) fn remove_provider(lua: &Lua, plugin: &str) {
    let Some(host) = lua.app_data_ref::<HostLanguages>() else {
        return;
    };
    let mut hosted = host.lock();
    hosted.builtins.retain(|known| known.name != plugin);
    hosted.packs.retain(|known| &*known.name != plugin);
}

/// Makes {name} available from the first plugin that ships a grammar for it.
/// A name that can't name a file is simply not found.
pub(crate) async fn add_by_name(
    lua: &Lua,
    name: &str,
    symbol: Option<String>,
) -> Result<(), String> {
    if Language::built_in(name).is_some() {
        return Ok(());
    }
    let not_found = || format!("{LANG_NOT_FOUND_ERR}: {name}");
    if !is_valid_name(name) {
        return Err(not_found());
    }
    check_symbol(symbol.as_deref())?;
    let source = {
        let host = host(lua)?;
        let hosted = host.lock();
        if hosted.bound.contains_key(name) {
            return Ok(());
        }
        find_provided(&hosted, name)?.ok_or_else(not_found)?
    };
    load_and_bind(lua, name, source, symbol).await
}

/// Loads the grammar at {path} under {name}. The caller has already checked
/// that its plugin holds `run`. The name is checked before the path, so a
/// name that can never be added says so whatever the path.
pub(crate) async fn add_from_path(
    lua: &Lua,
    name: &str,
    path: &Path,
    symbol: Option<String>,
) -> Result<(), String> {
    if !is_valid_name(name) {
        return Err(BAD_NAME_ERR.to_owned());
    }
    check_symbol(symbol.as_deref())?;
    if Language::built_in(name).is_some() {
        return Err(format!("{BUILT_IN_ERR}: '{name}'"));
    }
    let shipped_by = host(lua)?
        .lock()
        .builtins
        .iter()
        .copied()
        .find(|&plugin| builtin_grammar(plugin, name).is_some());
    if let Some(plugin) = shipped_by {
        return Err(format!(
            "{BUILTIN_SHIPS_ERR}: '{name}' ships with '{}', disable that plugin to use another grammar",
            plugin.name
        ));
    }
    let canonical = canonicalize_strict(path)
        .map_err(|e| format!("{GRAMMAR_NOT_FOUND_ERR}: {}: {e}", path.display()))?;
    load_and_bind(lua, name, GrammarSource::File(canonical), symbol).await
}

/// The symbol goes to `WasmStore::load_language`, which panics on a NUL.
fn check_symbol(symbol: Option<&str>) -> Result<(), String> {
    match symbol {
        Some(symbol) if !is_valid_name(symbol) => Err(BAD_NAME_ERR.to_owned()),
        _ => Ok(()),
    }
}

fn grammar_files(name: &str) -> impl Iterator<Item = String> + '_ {
    GRAMMAR_SUFFIXES
        .iter()
        .map(move |suffix| format!("{PARSER_DIR}/{name}{suffix}"))
}

fn builtin_grammar(
    plugin: &'static BundledPlugin,
    name: &str,
) -> Option<(String, &'static File<'static>)> {
    grammar_files(name).find_map(|rel| plugin.dir.get_file(&rel).map(|file| (rel, file)))
}

/// Built-ins first, then packages, each in load order, like Neovim's
/// runtimepath. `None` when nobody ships {name}. A package without `run` is
/// named only when no later one can supply the grammar, so it never hides a
/// package that may run it.
fn find_provided(hosted: &Hosted, name: &str) -> Result<Option<GrammarSource>, String> {
    for &plugin in &hosted.builtins {
        if let Some((rel, file)) = builtin_grammar(plugin, name) {
            return Ok(Some(GrammarSource::Embedded {
                origin: format!("{}/{rel}", plugin.name),
                bytes: file.contents(),
            }));
        }
    }
    let mut needs_run = None;
    for pack in &hosted.packs {
        for rel in grammar_files(name) {
            let Ok(path) = canonicalize_strict(&pack.dir.join(&rel)) else {
                continue;
            };
            if pack.permissions.is_allowed(Permission::Run) {
                return Ok(Some(GrammarSource::File(path)));
            }
            needs_run.get_or_insert_with(|| {
                format!(
                    "{GRAMMAR_NEEDS_RUN_ERR}: package '{}' ships {rel}. {}",
                    pack.name,
                    grant_hint(&[Permission::Run])
                )
            });
        }
    }
    needs_run.map_or(Ok(None), Err)
}

/// A name is bound only once its grammar loaded, so a failed add leaves it
/// free for a fixed file. A repeat add of the same grammar answers without
/// yielding, which keeps it usable where Lua can't yield.
async fn load_and_bind(
    lua: &Lua,
    name: &str,
    source: GrammarSource,
    symbol: Option<String>,
) -> Result<(), String> {
    let origin = source.origin();
    if is_bound_to(&host(lua)?.lock(), name, &origin)? {
        return Ok(());
    }
    let grammar = grammar::load(source, name.to_owned(), symbol).await?;
    let host = host(lua)?;
    let mut hosted = host.lock();
    // Checked again, because another add may have bound the name meanwhile.
    if !is_bound_to(&hosted, name, &origin)? {
        let name: Arc<str> = Arc::from(name);
        let lang = Language {
            name: Arc::clone(&name),
            ts: grammar.ts().clone(),
            wasm: Some(grammar),
        };
        hosted.bound.insert(name, Bound { origin, lang });
    }
    Ok(())
}

fn host(lua: &Lua) -> Result<AppDataRef<'_, HostLanguages>, String> {
    lua.app_data_ref::<HostLanguages>()
        .ok_or_else(|| NO_HOST_ERR.to_owned())
}

fn is_bound_to(hosted: &Hosted, name: &str, origin: &str) -> Result<bool, String> {
    match hosted.bound.get(name) {
        None => Ok(false),
        Some(bound) if bound.origin == origin => Ok(true),
        Some(bound) => Err(format!(
            "{NAME_BOUND_ERR}: '{name}' is bound to {}, not {origin}",
            bound.origin
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use futures::FutureExt;
    use maki_providers::test_support::isolated_home;
    use mlua::Lua;
    use tempfile::TempDir;
    use test_case::test_case;
    use tree_sitter::Parser;

    use super::{
        BAD_NAME_ERR, BUILT_IN, BUILT_IN_ERR, GRAMMAR_NEEDS_RUN_ERR, LANG_NOT_FOUND_ERR, Language,
        NAME_BOUND_ERR, PackProvider, Provider, add_by_name, add_from_path, add_provider, install,
        remove_provider,
    };
    use crate::grammar::tests::{FIXTURE_SYMBOL, OK_FIXTURE, TRAP_FIXTURE, fixture_path};
    use crate::grammar::{PARSE_FAILED_ERR, PARSER_DIR};
    use crate::loader::bundled_plugin;
    use crate::plugin_permissions::{Permission, PluginPermissions};

    const JSX_SOURCE: &str = "export const x = <T a={<B c={d} />} />;";
    // The TSX grammar reads `<T>` as an unclosed tag, so this catches the
    // typescript row pointing at the TSX grammar.
    const TYPE_ASSERTION_SOURCE: &str = "const x = <T>y;";
    const FIXTURE_SOURCE: &str = "ab ! cd";
    const BUILT_IN_NAME: &str = "rust";
    const NUL_NAME: &str = "a\0b";
    const RUNTIME_NAME: &str = "fixture_runtime";
    const WRONG_SYMBOL: &str = "not_the_fixture";
    const LANGUAGES_PLUGIN: &str = "languages";
    const SHIPPED_NAME: &str = "html";
    const PACK_NAME: &str = "fixture_pack";
    const PACK_LANG: &str = "fx";
    const PACK_GRAMMAR_FILE: &str = "fx.wasm";
    const FIRST_PACK: &str = "fixture_pack_0";

    fn host() -> Lua {
        let lua = Lua::new();
        install(&lua);
        lua
    }

    async fn add_fixture(lua: &Lua, name: &str, variant: &str, symbol: &str) -> Result<(), String> {
        add_from_path(lua, name, &fixture_path(variant), Some(symbol.to_owned())).await
    }

    fn assert_err(result: Result<(), String>, expected: Option<&str>) {
        match expected {
            None => result.unwrap(),
            Some(expected) => {
                let err = result.unwrap_err();
                assert!(err.starts_with(expected), "{err}");
            }
        }
    }

    #[test_case("tsx", JSX_SOURCE)]
    #[test_case("typescript", TYPE_ASSERTION_SOURCE)]
    fn named_grammar_parses_cleanly(name: &str, source: &str) {
        let lang = Language::built_in(name).unwrap();
        let tree = lang
            .parse(source.into())
            .now_or_never()
            .expect("a native parse never yields")
            .unwrap();
        assert!(!tree.root_node().has_error());
    }

    #[test]
    fn every_built_in_row_loads() {
        let lua = host();
        for &(name, _) in BUILT_IN {
            let lang = Language::get(&lua, name).unwrap();
            assert_eq!(lang.name(), name);
            Parser::new()
                .set_language(lang.ts())
                .unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }

    #[test_case(BUILT_IN_NAME, None, Some(BUILT_IN_ERR) ; "built_in_name")]
    #[test_case(NUL_NAME, None, Some(BAD_NAME_ERR) ; "nul_in_name")]
    #[test_case(RUNTIME_NAME, Some(OK_FIXTURE), None ; "same_path_twice")]
    #[test_case(RUNTIME_NAME, Some(TRAP_FIXTURE), Some(NAME_BOUND_ERR) ; "another_path")]
    #[tokio::test]
    async fn add_from_path_binds_once_per_host(
        name: &str,
        bound_to: Option<&str>,
        expected_err: Option<&str>,
    ) {
        let _home = isolated_home();
        let lua = host();
        if let Some(variant) = bound_to {
            add_fixture(&lua, name, variant, FIXTURE_SYMBOL)
                .await
                .unwrap();
        }
        let added = add_fixture(&lua, name, OK_FIXTURE, FIXTURE_SYMBOL)
            .now_or_never()
            .expect("a refused or repeated add answers without yielding");
        assert_err(added, expected_err);
    }

    #[tokio::test]
    async fn hosts_bind_names_independently() {
        let _home = isolated_home();
        let (healthy, trapping) = (host(), host());
        add_fixture(&healthy, RUNTIME_NAME, OK_FIXTURE, FIXTURE_SYMBOL)
            .await
            .unwrap();
        add_fixture(&trapping, RUNTIME_NAME, TRAP_FIXTURE, FIXTURE_SYMBOL)
            .await
            .unwrap();

        let parse = |lua: &Lua| {
            let lang = Language::get(lua, RUNTIME_NAME).unwrap();
            async move { lang.parse(FIXTURE_SOURCE.into()).await }
        };
        assert!(!parse(&healthy).await.unwrap().root_node().has_error());
        assert_eq!(parse(&trapping).await.unwrap_err(), PARSE_FAILED_ERR);
    }

    #[tokio::test]
    async fn failed_add_pins_nothing() {
        let _home = isolated_home();
        let lua = host();
        add_fixture(&lua, RUNTIME_NAME, OK_FIXTURE, WRONG_SYMBOL)
            .await
            .unwrap_err();
        assert!(Language::get(&lua, RUNTIME_NAME).is_none());

        add_fixture(&lua, RUNTIME_NAME, OK_FIXTURE, FIXTURE_SYMBOL)
            .await
            .unwrap();
        assert!(Language::get(&lua, RUNTIME_NAME).is_some());
    }

    enum Provided {
        Nothing,
        Builtin,
        /// One pack shipping `PACK_LANG` per entry, in load order, each
        /// holding `run` or not.
        Packs(&'static [bool]),
    }

    /// Registers the providers and returns the pack dirs, which must outlive
    /// the search.
    fn provide(lua: &Lua, provided: Provided) -> Vec<TempDir> {
        let runs = match provided {
            Provided::Nothing => return Vec::new(),
            Provided::Builtin => {
                let plugin = bundled_plugin(LANGUAGES_PLUGIN).unwrap();
                add_provider(lua, Provider::Bundled(plugin));
                return Vec::new();
            }
            Provided::Packs(runs) => runs,
        };
        runs.iter()
            .enumerate()
            .map(|(index, &run)| {
                let dir = TempDir::new().unwrap();
                let parser_dir = dir.path().join(PARSER_DIR);
                fs::create_dir(&parser_dir).unwrap();
                fs::copy(fixture_path(OK_FIXTURE), parser_dir.join(PACK_GRAMMAR_FILE)).unwrap();
                let mut permissions = PluginPermissions::trusted();
                permissions.set(Permission::Run, run);
                add_provider(
                    lua,
                    Provider::Pack(PackProvider {
                        name: format!("{PACK_NAME}_{index}").into(),
                        dir: dir.path().to_path_buf(),
                        permissions,
                    }),
                );
                dir
            })
            .collect()
    }

    #[test_case(Provided::Builtin, SHIPPED_NAME, None ; "builtin_plugin")]
    #[test_case(Provided::Nothing, SHIPPED_NAME, Some(LANG_NOT_FOUND_ERR) ; "no_provider")]
    #[test_case(Provided::Packs(&[false]), PACK_LANG, Some(GRAMMAR_NEEDS_RUN_ERR) ; "pack_without_run")]
    #[test_case(Provided::Packs(&[true]), PACK_LANG, None ; "pack_with_run")]
    #[test_case(Provided::Packs(&[false, true]), PACK_LANG, None ; "later_pack_with_run")]
    #[test_case(Provided::Packs(&[false, false]), PACK_LANG, Some(GRAMMAR_NEEDS_RUN_ERR) ; "no_pack_with_run")]
    #[tokio::test]
    async fn add_by_name_search(provided: Provided, name: &str, expected_err: Option<&str>) {
        let _home = isolated_home();
        let lua = host();
        let _pack_dirs = provide(&lua, provided);

        let added = add_by_name(&lua, name, None).await;

        assert_eq!(Language::get(&lua, name).is_some(), added.is_ok());
        assert_err(added, expected_err);
    }

    #[test_case(Provided::Builtin, SHIPPED_NAME, LANGUAGES_PLUGIN ; "builtin_plugin")]
    #[test_case(Provided::Packs(&[true]), PACK_LANG, FIRST_PACK ; "pack")]
    #[tokio::test]
    async fn removed_provider_ships_nothing(provided: Provided, name: &str, plugin: &str) {
        let _home = isolated_home();
        let lua = host();
        let _pack_dirs = provide(&lua, provided);

        remove_provider(&lua, plugin);

        assert_err(
            add_by_name(&lua, name, None).await,
            Some(LANG_NOT_FOUND_ERR),
        );
    }
}
