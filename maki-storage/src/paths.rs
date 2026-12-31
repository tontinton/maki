use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use etcetera::base_strategy::BaseStrategy;

use crate::StateDir;
use crate::id::MakiId;

const FALLBACK_DIR: &str = ".maki";
const APP_NAME: &str = "maki";
const PROJECTS_DIR: &str = "projects";
const TASK_LOGS_DIR: &str = "tasks";
pub(crate) const GIT_MARKER: &str = ".git";
const UNNAMED_PROJECT: &str = "root";
const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;
/// Same as Linux's MAXSYMLINKS. We only count links the kernel follows too,
/// so a path past this limit fails there with ELOOP as well.
const MAX_SYMLINK_HOPS: u32 = 40;

static STRATEGY: LazyLock<Option<Paths>> = LazyLock::new(resolve);

struct Paths {
    config: PathBuf,
    data: PathBuf,
    state: PathBuf,
    logs: PathBuf,
    cache: PathBuf,
}

/// Lexical path normalization that never hits the filesystem.
///
/// Returns an absolute path with `..` and `.` components resolved, but without
/// calling `canonicalize`. This means no `\\?\` prefix on Windows and no symlink
/// resolution. Use this for display, logging, and scope matching.
pub fn normalize_path(path: &Path) -> PathBuf {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    normalize_abs_path(&abs)
}

fn normalize_abs_path(abs: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in abs.components() {
        match component {
            Component::ParentDir => {
                // Only pop if the trailing component is a normal directory,
                // never a root or prefix.
                if let Some(Component::Normal(_)) = result.components().next_back() {
                    result.pop();
                }
            }
            Component::CurDir => {}
            other => result.push(other.as_os_str()),
        }
    }
    result
}

/// Canonicalize a path (resolving symlinks) but strip the `\\?\` prefix
/// that Windows adds. Falls back to `normalize_path` if the path does not
/// exist yet.
///
/// Contract: the input is a "normal" path (no `\\?\` prefix). The output is
/// always display-friendly: no `\\?\`, no `..` components. On Windows UNC
/// paths (`\\?\UNC\server\share`), the result is `\\server\share`.
///
/// The result is for display, logging, and scope matching only. Do not pass
/// it to Win32 filesystem APIs if the path exceeds 260 characters (the
/// `\\?\` prefix is what bypasses that limit).
pub fn canonicalize_clean(path: &Path) -> PathBuf {
    canonicalize_strict(path).unwrap_or_else(|_| normalize_path(path))
}

/// Like [`canonicalize_clean`], for a path that must exist: a path that
/// doesn't resolve is an error instead of a lexical guess. Both strip `\\?\`
/// the same way, so their outputs compare equal.
pub fn canonicalize_strict(path: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(path).map(|canon| strip_windows_extended_prefix(&canon))
}

/// Canonicalize a path by resolving each component left-to-right through
/// the filesystem.
///
/// At each step, the accumulated path is canonicalized so that symlinks
/// are resolved *before* a subsequent `..` component can traverse through
/// them. A dangling symlink is followed by hand, because writes follow it
/// and create its target. Non-existent tail components are appended lexically.
///
/// This is the correct canonicalization for security-sensitive path checks
/// (boundary verification, scope matching) where symlink escapes matter.
/// Unlike `canonicalize_clean`, this never resolves `..` lexically when
/// a symlink is in play.
///
/// Returns `None` if the root/prefix portion of the path cannot be resolved,
/// or a symlink loops or cannot be read. The kernel cannot open such a path
/// either, so it is safe for the caller to fall back to the spelled path.
pub fn incremental_canonicalize(path: &Path) -> Option<PathBuf> {
    resolve_from(PathBuf::new(), path, 0)
}

fn resolve_from(mut current: PathBuf, path: &Path, hops: u32) -> Option<PathBuf> {
    let mut components = path.components();
    while let Some(component) = components.next() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                current.push(component);
            }
            Component::CurDir => {}
            Component::ParentDir => {
                let next = current.join("..");
                if let Ok(canon) = next.canonicalize() {
                    current = strip_windows_extended_prefix(&canon);
                } else if let Some(Component::Normal(_)) = current.components().next_back() {
                    current.pop();
                }
            }
            Component::Normal(name) => {
                let next = current.join(name);
                match next.canonicalize() {
                    Ok(canon) => current = strip_windows_extended_prefix(&canon),
                    Err(_) if next.is_symlink() => {
                        if hops == MAX_SYMLINK_HOPS {
                            return None;
                        }
                        let target = strip_windows_extended_prefix(&fs::read_link(&next).ok()?);
                        // An absolute target replaces `current` when pushed. A relative
                        // one resolves against the link's own dir, like the kernel does.
                        return resolve_from(current, &target.join(components.as_path()), hops + 1);
                    }
                    Err(_) => current = next,
                }
            }
        }
    }

    if current.as_os_str().is_empty() {
        None
    } else {
        Some(current)
    }
}

/// Resolve a leading `~`. The one answer to what a tilde means, because a
/// spelling one layer expands and another does not is two names for one file.
pub fn expand_tilde(path: &Path) -> PathBuf {
    match (path.strip_prefix("~"), home()) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => path.to_path_buf(),
    }
}

/// The identity of a file, independent of how a path was spelled: relative or
/// absolute, with `..` or not, through a symlink or not, under `~` or spelled
/// out, existing or not yet.
///
/// Over-resolving is safe here; under-resolving is the bug, because two keys
/// for one file mean two locks for one file, or a staleness check that looks
/// up an entry nobody wrote.
pub fn canonical_key(path: &Path) -> PathBuf {
    let expanded = expand_tilde(path);
    let abs = std::path::absolute(&expanded).unwrap_or(expanded);
    incremental_canonicalize(&abs).unwrap_or_else(|| normalize_path(&abs))
}

/// The project of `cwd` on this machine: the nearest ancestor holding a `.git`,
/// else `cwd` itself, taken as spelled.
pub fn project_root(cwd: &Path) -> &Path {
    cwd.ancestors()
        .find(|dir| dir.join(GIT_MARKER).exists())
        .unwrap_or(cwd)
}

/// Per-project state, laid out exactly like the memory plugin's
/// `projects/<id>/` so both land in one folder. `project` is a name that is
/// never looked up, so it may be one of another machine.
pub fn project_dir(state: &StateDir, project: &Path) -> PathBuf {
    state.path().join(PROJECTS_DIR).join(project_id(project))
}

fn project_id(root: &Path) -> String {
    let name = root
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(UNNAMED_PROJECT);
    let hash = fnv1a_64(root.as_os_str().as_encoded_bytes());
    format!("{name}-{hash:016x}")
}

/// Short enough for a file name, and the same in every build.
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(FNV_OFFSET_BASIS, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(FNV_PRIME)
    })
}

/// Strip the `\\?\` prefix that Windows `canonicalize` adds, using the
/// Rust `Prefix` enum for correct WTF-8 handling (no `.to_str()` lossy
/// conversion).
///
/// `\\?\C:\foo` becomes `C:\foo`.
/// `\\?\UNC\server\share\dir` becomes `\\server\share\dir`.
///
/// **Contract**: the result is for display, logging, and scope matching only.
/// Do not pass it to Win32 filesystem APIs if the path exceeds 260 characters
/// (the `\\?\` prefix is what bypasses that limit).
#[cfg(windows)]
fn strip_windows_extended_prefix(canon: &Path) -> PathBuf {
    use std::path::Prefix;

    let mut components = canon.components();
    let Some(Component::Prefix(pfx)) = components.next() else {
        return canon.to_path_buf();
    };
    let rest = components.as_path();
    match pfx.kind() {
        Prefix::VerbatimDisk(drive) => PathBuf::from(format!("{}:", drive as char)).join(rest),
        Prefix::VerbatimUNC(server, share) => {
            let mut base = PathBuf::from(r"\\");
            base.push(server);
            base.push(share);
            base.join(rest)
        }
        _ => canon.to_path_buf(),
    }
}

#[cfg(not(windows))]
fn strip_windows_extended_prefix(canon: &Path) -> PathBuf {
    canon.to_path_buf()
}

fn state_logs(s: &impl BaseStrategy, fallback: &Path) -> (PathBuf, PathBuf) {
    let state_base = s.state_dir();
    let state = state_base
        .as_ref()
        .map(|d| d.join(APP_NAME))
        .unwrap_or_else(|| fallback.to_path_buf());
    let logs = state_base
        .as_ref()
        .and_then(|d| d.parent().map(|p| p.join("logs").join(APP_NAME)))
        .unwrap_or_else(|| fallback.to_path_buf());
    (state, logs)
}

fn resolve() -> Option<Paths> {
    let s = etcetera::choose_base_strategy().ok()?;
    let data = s.data_dir().join(APP_NAME);
    let (state, logs) = state_logs(&s, &data);
    Some(Paths {
        config: s.config_dir().join(APP_NAME),
        data,
        state,
        logs,
        cache: s.cache_dir().join(APP_NAME),
    })
}

fn err() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "cannot determine base directories",
    )
}

fn ensure(path: &Path) -> Result<PathBuf, std::io::Error> {
    fs::create_dir_all(path)?;
    Ok(path.to_path_buf())
}

pub fn config_dir() -> Result<PathBuf, std::io::Error> {
    let p = STRATEGY.as_ref().ok_or_else(err)?;
    ensure(&p.config)
}

pub fn data_dir() -> Result<PathBuf, std::io::Error> {
    let p = STRATEGY.as_ref().ok_or_else(err)?;
    ensure(&p.data)
}

pub fn state_dir() -> Result<PathBuf, std::io::Error> {
    let p = STRATEGY.as_ref().ok_or_else(err)?;
    ensure(&p.state)
}

/// The root of the per-session plugin data dirs. Not created: callers only
/// compare paths against it.
pub fn sessions_data_dir() -> Result<PathBuf, std::io::Error> {
    let p = STRATEGY.as_ref().ok_or_else(err)?;
    Ok(p.state
        .join(crate::sessions::SESSIONS_DIR)
        .join(crate::sessions::DATA_DIR))
}

/// The pre-move location of the bash logs, swept on session delete.
pub fn session_task_logs_dir(state: &Path, session: MakiId) -> PathBuf {
    state.join(TASK_LOGS_DIR).join(session.to_string())
}

/// The directory under `state` holding one session's plugin data.
/// Not created: plugins make their own `<plugin>/` in it.
pub fn session_data_dir(state: &Path, session: MakiId) -> PathBuf {
    state
        .join(crate::sessions::SESSIONS_DIR)
        .join(crate::sessions::DATA_DIR)
        .join(session.to_string())
}

pub fn logs_dir() -> Result<PathBuf, std::io::Error> {
    let p = STRATEGY.as_ref().ok_or_else(err)?;
    ensure(&p.logs)
}

pub fn cache_dir() -> Result<PathBuf, std::io::Error> {
    let p = STRATEGY.as_ref().ok_or_else(err)?;
    ensure(&p.cache)
}

pub fn home() -> Option<PathBuf> {
    etcetera::home_dir().ok()
}

/// `path` as a user would type it, with the home directory as `~`.
pub fn tilde(path: &Path) -> String {
    match home().and_then(|home| path.strip_prefix(home).ok().map(Path::to_path_buf)) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Some(rest) => Path::new("~").join(rest).display().to_string(),
        None => path.display().to_string(),
    }
}

/// The `~/.maki` directory of the pre-XDG layout, if it exists. Every start
/// moves it to the XDG dirs; nothing else resolves paths under it.
pub fn legacy_home_dir() -> Option<PathBuf> {
    etcetera::home_dir()
        .ok()
        .map(|h| h.join(FALLBACK_DIR))
        .filter(|d| d.is_dir())
}

/// The global config file `name`, if it exists. Writes still go through
/// `config_dir()`, so a miss here means the file was never created.
pub fn find_config_path(name: &str) -> Option<PathBuf> {
    let path = config_dir().ok()?.join(name);
    path.exists().then_some(path)
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;

    const KEYED_FILE: &str = "f.rs";
    const SUBDIR: &str = "sub";
    #[cfg(unix)]
    const LINK: &str = "link";
    #[cfg(unix)]
    const OUTSIDE: &str = "outside";

    #[test_case(b"", 0xcbf29ce484222325 ; "empty")]
    #[test_case(b"a", 0xaf63dc4c8601ec8c ; "single_byte")]
    fn fnv1a_64_matches_reference_vectors(input: &[u8], expected: u64) {
        assert_eq!(fnv1a_64(input), expected);
    }

    #[test_case("/home/user/maki", "maki-87a295246017c748" ; "named_dir")]
    #[test_case("/", "root-af63a24c860189fe" ; "filesystem_root")]
    fn project_id_matches_memory_plugin(root: &str, expected: &str) {
        assert_eq!(project_id(Path::new(root)), expected);
    }

    #[test]
    fn a_dir_outside_any_repo_is_its_own_project() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join(SUBDIR);
        fs::create_dir(&dir).unwrap();

        assert_eq!(project_root(&dir), dir);
    }

    #[test_case(|_rel, abs| abs.join(KEYED_FILE); "absolute")]
    #[test_case(|rel, _abs| rel.join(KEYED_FILE); "relative")]
    #[test_case(|rel, _abs| rel.join(SUBDIR).join("..").join(KEYED_FILE); "parent_component")]
    fn every_spelling_of_one_file_is_one_key(spell: fn(&Path, &Path) -> PathBuf) {
        let cwd = std::env::current_dir().unwrap();
        let dir = tempfile::TempDir::new_in(&cwd).unwrap();
        let abs = dir.path();
        let rel = PathBuf::from(abs.file_name().unwrap());
        fs::create_dir(abs.join(SUBDIR)).unwrap();

        let expected = canonical_key(&abs.join(KEYED_FILE));
        assert_eq!(
            canonical_key(&spell(&rel, abs)),
            expected,
            "before the file exists"
        );

        fs::write(abs.join(KEYED_FILE), "content").unwrap();
        assert_eq!(
            canonical_key(&spell(&rel, abs)),
            expected,
            "once the file exists"
        );
    }

    #[test]
    fn tilde_spelling_is_one_key() {
        let home = home().expect("no home dir");
        assert_eq!(
            canonical_key(Path::new("~").join(KEYED_FILE).as_path()),
            canonical_key(&home.join(KEYED_FILE))
        );
    }

    #[test_case("", "~" ; "the_home_itself")]
    #[test_case("/projects/app", "~/projects/app" ; "inside")]
    #[cfg(unix)]
    fn a_path_shows_with_a_tilde(inside: &str, expected: &str) {
        let home = home().expect("no home dir");
        let path = format!("{}{inside}", home.display());
        assert_eq!(tilde(Path::new(&path)), expected);
    }

    #[test]
    fn a_neighbor_of_the_home_has_no_tilde() {
        let home = home().expect("no home dir");
        let neighbor = format!("{}2", home.display());
        assert_eq!(tilde(Path::new(&neighbor)), neighbor);
    }

    #[test]
    #[cfg(unix)]
    fn symlinked_spelling_is_one_key() {
        let dir = tempfile::TempDir::new().unwrap();
        let real = dir.path().join(SUBDIR);
        let link = dir.path().join(LINK);
        fs::create_dir(&real).unwrap();
        fs::write(real.join(KEYED_FILE), "content").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        assert_eq!(
            canonical_key(&link.join(KEYED_FILE)),
            canonical_key(&real.join(KEYED_FILE))
        );
    }

    #[cfg(unix)]
    #[test_case(|root| root.join(OUTSIDE).join(KEYED_FILE), "" ; "absolute_target")]
    #[test_case(|_| Path::new("..").join(OUTSIDE).join(KEYED_FILE), "" ; "relative_target_via_parent")]
    #[test_case(|root| root.join(OUTSIDE), KEYED_FILE ; "missing_dir_in_middle")]
    fn dangling_symlink_resolves_to_its_target(target: fn(&Path) -> PathBuf, tail: &str) {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = canonicalize_strict(tmp.path()).unwrap();
        let repo = root.join(SUBDIR);
        fs::create_dir(&repo).unwrap();
        std::os::unix::fs::symlink(target(&root), repo.join(LINK)).unwrap();

        assert_eq!(
            incremental_canonicalize(&repo.join(LINK).join(tail)),
            Some(root.join(OUTSIDE).join(KEYED_FILE))
        );
    }

    #[test]
    #[cfg(unix)]
    fn symlink_loop_resolves_to_none() {
        let dir = tempfile::TempDir::new().unwrap();
        let link = dir.path().join(LINK);
        let peer = dir.path().join(SUBDIR);
        std::os::unix::fs::symlink(&peer, &link).unwrap();
        std::os::unix::fs::symlink(&link, &peer).unwrap();

        assert_eq!(incremental_canonicalize(&link.join(KEYED_FILE)), None);
    }

    #[test]
    fn normalize_path_resolves_parent() {
        let cwd = std::env::current_dir().unwrap();
        let input = cwd.join("a").join("b").join("..").join("c");
        let expected = cwd.join("a").join("c");
        assert_eq!(normalize_path(&input), expected);
    }

    #[test]
    fn normalize_path_resolves_dot() {
        let cwd = std::env::current_dir().unwrap();
        let input = cwd.join("a").join(".").join("b");
        let expected = cwd.join("a").join("b");
        assert_eq!(normalize_path(&input), expected);
    }

    #[test]
    fn normalize_path_does_not_pop_past_root() {
        // /../etc should produce /etc, not the relative "etc"
        let result = normalize_path(Path::new("/../etc"));
        assert!(result.is_absolute(), "must stay absolute: {result:?}");
        #[cfg(unix)]
        assert_eq!(result, PathBuf::from("/etc"));
    }

    #[test]
    #[cfg(windows)]
    fn strip_extended_prefix_local_drive() {
        let input = Path::new(r"\\?\C:\Users\test\file.txt");
        let result = strip_windows_extended_prefix(input);
        assert_eq!(result, PathBuf::from(r"C:\Users\test\file.txt"));
    }

    #[test]
    #[cfg(windows)]
    fn strip_extended_prefix_unc_share() {
        let input = Path::new(r"\\?\UNC\server\share\dir\file.txt");
        let result = strip_windows_extended_prefix(input);
        assert_eq!(result, PathBuf::from(r"\\server\share\dir\file.txt"));
    }

    #[test]
    #[cfg(windows)]
    fn strip_extended_prefix_no_prefix() {
        let input = Path::new(r"C:\already\normal\path.txt");
        let result = strip_windows_extended_prefix(input);
        assert_eq!(result, PathBuf::from(r"C:\already\normal\path.txt"));
    }

    #[test]
    #[cfg(windows)]
    fn canonicalize_clean_strips_extended_prefix() {
        let tmp = std::env::temp_dir();
        let result = canonicalize_clean(&tmp);
        let s = result.to_str().unwrap();
        assert!(
            !s.starts_with(r"\\?\"),
            "should not have \\\\?\\ prefix: {s}"
        );
    }
}
