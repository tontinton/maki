//! Luau string requires (`./sibling`, `../up`, `@self/inner`, `@maki/truncate`),
//! turned into the dot name the module loader caches under, so `maki.truncate`
//! and `@maki/truncate` are one module.

use std::sync::Arc;

/// The directory `require` searches in anything loaded from disk.
pub(crate) const DISK_MODULE_DIR: &str = "lua";
const PACKAGE_ENTRY_DIR: &str = "plugin";
const INIT_MODULE: &str = "init";
const ALIAS_SIGIL: char = '@';
const MAKI_ALIAS: &str = "maki";
const SELF_ALIAS: &str = "self";
const HERE: &str = ".";
const UP: &str = "..";
const HERE_PREFIX: &str = "./";
const UP_PREFIX: &str = "../";

pub(crate) const OUTSIDE_SANDBOX: &str = "outside sandbox";
const OUTSIDE_MODULE_DIR: &str = "resolves outside the directory this plugin's modules live in";
const UNKNOWN_ALIAS: &str = "unknown alias, only '@maki' and '@self' are defined";
const NAMES_A_DIRECTORY: &str = "names a directory, not a module";
const EMPTY_SEGMENT: &str = "empty path segment";
const DOT_IN_SEGMENT: &str = "a path segment cannot contain a dot, leave out the file extension";
const INIT_NEEDS_SELF: &str = "an init.lua resolves './' from the directory above its own, use '@self/' for the files next to it";
const SELF_NEEDS_INIT: &str = "'@self' is the directory of an init.lua, and this file is not one";

/// Where a plugin's files sit, as paths from the plugin's own directory, so a
/// string require means here what `lute` and luau-lsp make of it on disk.
pub(crate) enum ModuleLayout {
    /// A source with no directory behind it.
    Flat,
    /// An `init.lua` with its modules in `lua/` next to it.
    Config,
    /// Entry files in `plugin/`, modules in `lua/`.
    Package,
    /// A bundled plugin: `<name>/init.lua` with its modules next to it.
    Bundled(Arc<str>),
}

/// What the file that wrote a require is, which decides where `./` and
/// `@self` start. Luau reads `a/init.lua` as if it were `a.lua`, so `./` in it
/// starts beside `a/` and only `@self` starts inside.
enum Caller<'a> {
    Init(Vec<&'a str>),
    File(Vec<&'a str>),
}

impl ModuleLayout {
    /// The dot name `path` stands for. `caller` gives the module the require
    /// was written in, `None` for an entry file, and is only asked when the
    /// path depends on it.
    pub(crate) fn module_name(
        &self,
        path: &str,
        caller: impl FnOnce() -> Option<String>,
    ) -> Result<String, String> {
        self.resolve(path, caller)
            .map_err(|reason| format!("require '{path}': {reason}"))
    }

    fn resolve(
        &self,
        path: &str,
        caller: impl FnOnce() -> Option<String>,
    ) -> Result<String, &'static str> {
        let module_dir = self.module_dir();
        if let Some(aliased) = path.strip_prefix(ALIAS_SIGIL) {
            let (alias, rest) = aliased.split_once('/').unwrap_or((aliased, ""));
            return match alias {
                MAKI_ALIAS => {
                    let root: Vec<&str> = module_dir.iter().copied().chain([MAKI_ALIAS]).collect();
                    let module = walk(root.clone(), rest, &root)?;
                    Ok(format!("{MAKI_ALIAS}.{module}"))
                }
                SELF_ALIAS => {
                    let caller = caller();
                    let Caller::Init(own_dir) = self.caller(caller.as_deref()) else {
                        return Err(SELF_NEEDS_INIT);
                    };
                    walk(own_dir, rest, &module_dir)
                }
                _ => Err(UNKNOWN_ALIAS),
            };
        }
        if path.starts_with(HERE_PREFIX) || path.starts_with(UP_PREFIX) {
            let caller = caller();
            let start = match self.caller(caller.as_deref()) {
                Caller::File(dir) => dir,
                Caller::Init(mut own_dir) => {
                    own_dir.pop().ok_or(INIT_NEEDS_SELF)?;
                    own_dir
                }
            };
            return walk(start, path, &module_dir);
        }
        // Neovim style. `a/b` has always found the same file as `a.b`, so it
        // gets the same name.
        Ok(path.replace('/', "."))
    }

    fn module_dir(&self) -> Vec<&str> {
        match self {
            Self::Flat => Vec::new(),
            Self::Config | Self::Package => vec![DISK_MODULE_DIR],
            Self::Bundled(name) => vec![&**name],
        }
    }

    /// A module is `<mod>.lua` or `<mod>/init.lua`, and both resolve alike:
    /// `./` beside the module, `@self` inside the directory named after it.
    fn caller<'a>(&'a self, module: Option<&'a str>) -> Caller<'a> {
        match (module, self) {
            (Some(module), _) => Caller::Init(
                self.module_dir()
                    .into_iter()
                    .chain(module.split('.'))
                    .collect(),
            ),
            (None, Self::Flat) => Caller::File(Vec::new()),
            (None, Self::Config) => Caller::Init(Vec::new()),
            (None, Self::Package) => Caller::File(vec![PACKAGE_ENTRY_DIR]),
            (None, Self::Bundled(name)) => Caller::Init(vec![&**name]),
        }
    }
}

/// Follows `rest` from `at` and names what it lands on under `root`.
fn walk<'a>(mut at: Vec<&'a str>, rest: &'a str, root: &[&str]) -> Result<String, &'static str> {
    for segment in rest.split('/').filter(|_| !rest.is_empty()) {
        match segment {
            HERE => {}
            UP => {
                at.pop().ok_or(OUTSIDE_SANDBOX)?;
            }
            "" => return Err(EMPTY_SEGMENT),
            name if name.contains('.') => return Err(DOT_IN_SEGMENT),
            name => at.push(name),
        }
    }
    let module = at.strip_prefix(root).ok_or(OUTSIDE_MODULE_DIR)?;
    // `tools/init` is the file `tools` already names.
    let module = match module {
        [directory @ .., INIT_MODULE] if !directory.is_empty() => directory,
        module => module,
    };
    if module.is_empty() {
        return Err(NAMES_A_DIRECTORY);
    }
    Ok(module.join("."))
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::{
        DOT_IN_SEGMENT, EMPTY_SEGMENT, INIT_NEEDS_SELF, ModuleLayout, NAMES_A_DIRECTORY,
        OUTSIDE_MODULE_DIR, OUTSIDE_SANDBOX, SELF_NEEDS_INIT, UNKNOWN_ALIAS,
    };

    fn bundled() -> ModuleLayout {
        ModuleLayout::Bundled("edit".into())
    }

    fn flat() -> ModuleLayout {
        ModuleLayout::Flat
    }

    fn config() -> ModuleLayout {
        ModuleLayout::Config
    }

    fn package() -> ModuleLayout {
        ModuleLayout::Package
    }

    fn resolve(
        layout: fn() -> ModuleLayout,
        caller: Option<&str>,
        path: &str,
    ) -> Result<String, String> {
        layout().module_name(path, || caller.map(str::to_owned))
    }

    #[test_case(flat, None, "./helpers", "helpers" ; "flat_entry_sibling")]
    #[test_case(config, None, "@self/lua/helpers", "helpers" ; "config_init_into_lua")]
    #[test_case(config, None, "@self/lua/tools/greet", "tools.greet" ; "config_init_nested")]
    #[test_case(package, None, "../lua/helpers", "helpers" ; "package_entry_up_into_lua")]
    #[test_case(bundled, None, "@self/edit_helpers", "edit_helpers" ; "bundled_init_own_dir")]
    #[test_case(bundled, None, "./edit/edit_helpers", "edit_helpers" ; "bundled_init_from_above")]
    #[test_case(config, Some("tools.greet"), "./shout", "tools.shout" ; "module_sibling")]
    #[test_case(config, Some("tools.greet"), "../helpers", "helpers" ; "module_parent")]
    #[test_case(config, Some("tools"), "./helpers", "helpers" ; "top_level_module_sibling")]
    #[test_case(config, Some("tools"), "@self/greet", "tools.greet" ; "module_own_directory")]
    #[test_case(config, Some("tools.greet"), "./sub/./deep", "tools.sub.deep" ; "here_segment_is_skipped")]
    #[test_case(config, Some("tools.greet"), "./sub/../shout", "tools.shout" ; "up_segment_goes_back")]
    #[test_case(config, None, "@self/lua/tools/init", "tools" ; "explicit_init_is_its_directory")]
    #[test_case(config, None, "@self/lua/init", "init" ; "init_at_the_module_root_keeps_its_name")]
    #[test_case(bundled, Some("maki.truncate"), "./color", "maki.color" ; "bundled_lib_sibling")]
    #[test_case(package, None, "@maki/truncate", "maki.truncate" ; "maki_alias")]
    #[test_case(config, Some("a.b.c"), "@maki/sub/mod", "maki.sub.mod" ; "maki_alias_nested")]
    #[test_case(config, None, "maki.truncate", "maki.truncate" ; "dot_name")]
    #[test_case(config, None, "maki/truncate", "maki.truncate" ; "slashed_dot_name")]
    #[test_case(config, None, "helpers", "helpers" ; "bare_name")]
    fn resolves_to_the_dot_name(
        layout: fn() -> ModuleLayout,
        caller: Option<&str>,
        path: &str,
        expected: &str,
    ) {
        assert_eq!(resolve(layout, caller, path), Ok(expected.to_owned()));
    }

    #[test_case(package, None, "../../helpers", OUTSIDE_SANDBOX ; "above_the_plugin")]
    #[test_case(config, Some("tools"), "../../helpers", OUTSIDE_SANDBOX ; "module_above_the_plugin")]
    #[test_case(config, None, "./lua/helpers", INIT_NEEDS_SELF ; "dot_slash_in_the_config_init")]
    #[test_case(config, None, "@self/helpers", OUTSIDE_MODULE_DIR ; "beside_the_config_init")]
    #[test_case(package, None, "./other_entry", OUTSIDE_MODULE_DIR ; "another_entry_file")]
    #[test_case(package, None, "@self/helpers", SELF_NEEDS_INIT ; "self_in_a_package_entry")]
    #[test_case(config, None, "@self/lua", NAMES_A_DIRECTORY ; "the_module_dir_itself")]
    #[test_case(config, None, "@maki", NAMES_A_DIRECTORY ; "maki_alias_alone")]
    #[test_case(config, None, "@maki/../helpers", OUTSIDE_MODULE_DIR ; "out_of_the_maki_alias")]
    #[test_case(config, None, "@self/lua/helpers.lua", DOT_IN_SEGMENT ; "file_extension")]
    #[test_case(config, None, "@self/lua//helpers", EMPTY_SEGMENT ; "doubled_slash")]
    #[test_case(config, None, "@self/lua/helpers/", EMPTY_SEGMENT ; "trailing_slash")]
    #[test_case(config, None, "@std/helpers", UNKNOWN_ALIAS ; "undefined_alias")]
    fn rejects(layout: fn() -> ModuleLayout, caller: Option<&str>, path: &str, reason: &str) {
        assert_eq!(
            resolve(layout, caller, path),
            Err(format!("require '{path}': {reason}"))
        );
    }

    #[test_case("maki.truncate" ; "dot_name")]
    #[test_case("@maki/truncate" ; "maki_alias")]
    fn caller_is_not_asked_when_the_path_does_not_need_it(path: &str) {
        let resolved = config().module_name(path, || panic!("{path} asked for its caller"));
        assert_eq!(resolved, Ok("maki.truncate".to_owned()));
    }
}
