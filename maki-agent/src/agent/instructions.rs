use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::InstructionBlock;
use crate::command::{git_remote_urls, project_ancestor_dirs};
use crate::prompt::{PromptId, ResolvedPrompts};
use crate::template::Vars;
use maki_config::{InstructionsConfig, project};
use maki_providers::model::Model;

const INSTRUCTION_FILES: &[&str] = &[
    "AGENTS.md",
    "CLAUDE.md",
    ".github/copilot-instructions.md",
    "COPILOT.md",
    ".cursorrules",
    ".windsurfrules",
    ".clinerules",
    "CONVENTIONS.md",
    "GEMINI.md",
    "CODING_AGENT.md",
];

const LOCAL_INSTRUCTION_FILE: &str = "AGENTS.local.md";
const GLOBAL_INSTRUCTION_FILE: &str = "AGENTS.md";

/// Instruction files the model has seen this session. Startup inserts the
/// root files; a subdirectory file is inserted by the dispatcher only once its
/// block lands on an output the model reads, so a cancelled child or an
/// output with no slot for it leaves the file unseen for the next call.
#[derive(Clone, Default)]
pub struct LoadedInstructions(Arc<Mutex<HashSet<PathBuf>>>);

impl LoadedInstructions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(path)
    }

    pub fn contains_or_insert(&self, path: PathBuf) -> bool {
        let mut set = self.0.lock().unwrap_or_else(|e| e.into_inner());
        !set.insert(path)
    }
}

/// Instruction files found during one model call, at any nesting depth.
/// Blocks used to ride on each child's text, and a `code_execution` script
/// that filtered that text lost them. Nested calls share the parent's handle
/// instead, and the dispatcher drains it onto the model call's output.
#[derive(Clone, Default)]
pub struct CallInstructions(Arc<Mutex<Vec<InstructionBlock>>>);

impl CallInstructions {
    /// Siblings under one `batch` can find the same file before either is
    /// marked seen, so a path is kept once.
    pub fn record(&self, blocks: Vec<InstructionBlock>) {
        let mut found = self.0.lock().unwrap_or_else(|e| e.into_inner());
        for block in blocks {
            if !found.iter().any(|seen| seen.path == block.path) {
                found.push(block);
            }
        }
    }

    pub fn take(&self) -> Vec<InstructionBlock> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

#[derive(Default)]
pub struct Instructions {
    pub text: String,
    pub loaded: LoadedInstructions,
    /// The resolved file list, fixed for the session's lifetime: resolving
    /// again per subdirectory walk would probe git remotes again.
    pub files: Arc<Vec<String>>,
}

/// Whether `name` is an instruction file under the session's resolved list.
/// Entries match by file name too, so a nested entry like
/// `.github/copilot-instructions.md` also covers a bare
/// `copilot-instructions.md`. The local file always counts: it loads
/// regardless of the list.
pub fn is_instruction_file(files: &[String], name: &str) -> bool {
    name == LOCAL_INSTRUCTION_FILE
        || files
            .iter()
            .any(|f| f == name || Path::new(f).file_name().is_some_and(|n| n == name))
}

/// Plan mode is left out on purpose. It reaches the model as a context update,
/// so toggling it never rewrites the prompt.
pub fn build_system_prompt(
    vars: &Vars,
    instructions: &str,
    slots: &ResolvedPrompts,
    model: &Model,
) -> String {
    let vars = vars.clone().set("{model}", model.spec());
    if slots.has_template(PromptId::System) {
        return slots.render(PromptId::System, &vars, instructions);
    }
    let env = vars.apply("\n\n{environment}");
    let env = format!("{env}\n- Model: {}", model.spec());
    let instructions = format!("{env}{instructions}");
    slots.render(PromptId::System, &vars, &instructions)
}

fn read_unseen(path: &Path, loaded: &LoadedInstructions) -> Option<(PathBuf, String)> {
    let canonical = path.canonicalize().ok()?;
    if loaded.contains(&canonical) {
        return None;
    }
    let content = fs::read_to_string(&canonical).ok()?;
    Some((canonical, content))
}

/// Root files go straight into the system prompt, so reading one is seeing it.
fn read_instruction(path: &Path, loaded: &LoadedInstructions) -> Option<(PathBuf, String)> {
    let (canonical, content) = read_unseen(path, loaded)?;
    loaded.contains_or_insert(canonical.clone());
    Some((canonical, content))
}

pub fn default_instruction_files() -> Vec<String> {
    INSTRUCTION_FILES
        .iter()
        .map(|file| file.to_string())
        .collect()
}

/// The file list that applies in `cwd`: the configured `instructions.files`,
/// narrowed by the first `instructions.overrides` entry matching this
/// checkout, falling back to the built-in list. No `overrides` means the
/// checkout is never probed: the list cannot depend on it.
fn resolve_instruction_files(config: &InstructionsConfig, cwd: &Path) -> Vec<String> {
    if config.overrides.is_empty() {
        return config
            .files
            .clone()
            .unwrap_or_else(default_instruction_files);
    }
    let root = project::project_root(cwd);
    let remotes = if config.needs_remotes() {
        git_remote_urls(&root)
    } else {
        Vec::new()
    };
    config.resolve_files(&root, &remotes, INSTRUCTION_FILES)
}

fn display_instruction_path(
    path: &Path,
    host_cwd: Option<&Path>,
    display_cwd: Option<&str>,
) -> String {
    let Some((host_cwd, display_cwd)) = host_cwd.zip(display_cwd) else {
        return path.display().to_string();
    };
    let Ok(path) = path.canonicalize() else {
        return path.display().to_string();
    };
    let Ok(host_cwd) = host_cwd.canonicalize() else {
        return path.display().to_string();
    };
    match path.strip_prefix(&host_cwd) {
        Ok(rest) if rest.as_os_str().is_empty() => display_cwd.to_string(),
        Ok(rest) => format!("{display_cwd}/{}", rest.to_string_lossy()),
        Err(_) => path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string()),
    }
}

fn collect_instruction_files(
    cwd: &str,
    global_dir: Option<&Path>,
    loaded: &LoadedInstructions,
    files: &[String],
) -> Vec<(String, String)> {
    collect_instruction_files_display(cwd, global_dir, loaded, files, None)
}

fn collect_instruction_files_display(
    cwd: &str,
    global_dir: Option<&Path>,
    loaded: &LoadedInstructions,
    files: &[String],
    display_cwd: Option<&str>,
) -> Vec<(String, String)> {
    let mut out = Vec::new();

    let ancestor_dirs: Vec<_> = project_ancestor_dirs(Path::new(cwd)).collect();
    let has_git_root = ancestor_dirs.iter().any(|dir| dir.join(".git").exists());
    let project_dirs = if has_git_root {
        ancestor_dirs
    } else {
        ancestor_dirs.into_iter().take(1).collect()
    };

    let host_cwd = Path::new(cwd);
    // Load root instructions first so cwd instructions come last and override on conflicts.
    for dir in project_dirs.into_iter().rev() {
        for filename in files {
            if let Some((canonical, content)) = read_instruction(&dir.join(filename), loaded) {
                let shown = display_instruction_path(&canonical, Some(host_cwd), display_cwd);
                out.push((format!("Project instructions ({shown})"), content));
                break;
            }
        }

        if let Some((canonical, content)) =
            read_instruction(&dir.join(LOCAL_INSTRUCTION_FILE), loaded)
        {
            let shown = display_instruction_path(&canonical, Some(host_cwd), display_cwd);
            out.push((format!("Local instructions ({shown})"), content));
        }
    }

    if let Some(dir) = global_dir
        && let Some((canonical, content)) =
            read_instruction(&dir.join(GLOBAL_INSTRUCTION_FILE), loaded)
    {
        out.push((
            format!("Global instructions ({})", canonical.display()),
            content,
        ));
    }

    out
}

pub fn load_instruction_text(cwd: &str, config: &InstructionsConfig) -> String {
    load_instructions(cwd, config).text
}

pub fn load_instruction_text_display(
    cwd: &str,
    config: &InstructionsConfig,
    display_cwd: Option<&str>,
) -> String {
    load_instructions_display(cwd, config, display_cwd).text
}

pub fn load_instructions_display(
    cwd: &str,
    config: &InstructionsConfig,
    display_cwd: Option<&str>,
) -> Instructions {
    let mut instr = load_instructions(cwd, config);
    if display_cwd.is_some() {
        instr.text = load_instruction_text_with_global_dir_display(
            cwd,
            maki_storage::paths::config_dir().ok().as_deref(),
            config,
            display_cwd,
        );
    }
    instr
}

pub(crate) fn load_instruction_text_with_global_dir_display(
    cwd: &str,
    global_dir: Option<&Path>,
    config: &InstructionsConfig,
    display_cwd: Option<&str>,
) -> String {
    let loaded = LoadedInstructions::new();
    let names = resolve_instruction_files(config, Path::new(cwd));
    let files = collect_instruction_files_display(cwd, global_dir, &loaded, &names, display_cwd);

    let mut text = String::new();
    for (label, content) in files {
        text.push_str(&format!("\n\n{label}:\n{content}"));
    }
    text
}

pub fn load_instructions(cwd: &str, config: &InstructionsConfig) -> Instructions {
    load_instructions_with_global_dir(
        cwd,
        maki_storage::paths::config_dir().ok().as_deref(),
        config,
    )
}

pub(crate) fn load_instructions_with_global_dir(
    cwd: &str,
    global_dir: Option<&Path>,
    config: &InstructionsConfig,
) -> Instructions {
    let mut instr = Instructions::default();
    let names = resolve_instruction_files(config, Path::new(cwd));
    let files = collect_instruction_files(cwd, global_dir, &instr.loaded, &names);
    instr.files = Arc::new(names);

    for (label, content) in files {
        instr.text.push_str(&format!("\n\n{label}:\n{content}"));
    }

    instr
}

/// Read-only against `loaded`: the dispatcher marks a file seen when it
/// attaches the block, not when it is found.
pub fn find_subdirectory_instructions(
    dir: &Path,
    cwd: &Path,
    loaded: &LoadedInstructions,
    files: &[String],
) -> Vec<InstructionBlock> {
    let Ok(cwd) = cwd.canonicalize() else {
        return Vec::new();
    };
    let Ok(dir) = dir.canonicalize() else {
        return Vec::new();
    };

    if !dir.starts_with(&cwd) || dir == cwd {
        return Vec::new();
    }

    let mut results = Vec::new();
    let mut current = dir.as_path();
    while current != cwd {
        for filename in files {
            if let Some((canonical, content)) = read_unseen(&current.join(filename), loaded) {
                results.push(InstructionBlock {
                    path: canonical.display().to_string(),
                    content,
                });
                break;
            }
        }
        current = match current.parent() {
            Some(p) => p,
            None => break,
        };
    }
    results
}

#[cfg(test)]
mod tests {
    use crate::prompt::{Slot, SlotEntry};
    use std::fs;

    use maki_config::{InstructionsFileConfig, ProjectOverrideFileConfig};
    use test_case::test_case;

    use super::*;
    use crate::agent::testing::default_model;

    #[test]
    fn after_instructions_slot_lands_after_instructions() {
        const INSTR: &str = "Project instructions here";
        const EXTRA: &str = "MEMORY_EXTRA";
        let vars = Vars::new().set("{cwd}", "/tmp").set("{platform}", "linux");
        let mut slots = ResolvedPrompts::default();
        slots.insert(
            PromptId::System,
            Slot::AfterInstructions,
            SlotEntry {
                plugin: Arc::from("memory"),
                content: EXTRA.into(),
            },
        );
        let prompt = build_system_prompt(&vars, &format!("\n{INSTR}"), &slots, &default_model());
        assert!(prompt.find(INSTR).unwrap() < prompt.find(EXTRA).unwrap());
    }

    #[test_case("AGENTS.md",                true  ; "direct_match")]
    #[test_case("CLAUDE.md",                true  ; "claude_md")]
    #[test_case("copilot-instructions.md",  true  ; "nested_path_filename")]
    #[test_case(".cursorrules",             true  ; "dotfile")]
    #[test_case("AGENTS.local.md",          true  ; "local_instruction_file")]
    #[test_case("random.md",                false ; "unrelated_file")]
    #[test_case("not-AGENTS.md",            false ; "partial_match")]
    fn is_instruction_file_cases(name: &str, expected: bool) {
        assert_eq!(
            is_instruction_file(&default_instruction_files(), name),
            expected
        );
    }

    #[test]
    fn is_instruction_file_follows_the_session_list() {
        let files = file_list(&["RULES.md", ".github/copilot-instructions.md"]);
        assert!(is_instruction_file(&files, "RULES.md"));
        assert!(is_instruction_file(&files, "copilot-instructions.md"));
        assert!(is_instruction_file(&files, "AGENTS.local.md"));
        assert!(!is_instruction_file(&files, "AGENTS.md"));

        assert!(!is_instruction_file(&[], "AGENTS.md"));
        assert!(is_instruction_file(&[], "AGENTS.local.md"));
    }

    #[test]
    fn load_instructions_merges_project_and_local() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("AGENTS.md"), "team rules").unwrap();
        fs::write(dir.path().join("AGENTS.local.md"), "my preferences").unwrap();

        let text = &load_instructions_with_global_dir(
            dir.path().to_str().unwrap(),
            None,
            &InstructionsConfig::default(),
        )
        .text;
        assert!(text.contains("team rules"));
        assert!(text.contains("my preferences"));
        assert!(
            text.find("team rules").unwrap() < text.find("my preferences").unwrap(),
            "project instructions should come before local instructions"
        );
    }

    #[test]
    fn load_instructions_local_without_project() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("AGENTS.local.md"), "solo preferences").unwrap();
        assert!(
            load_instructions_with_global_dir(
                dir.path().to_str().unwrap(),
                None,
                &InstructionsConfig::default(),
            )
            .text
            .contains("solo preferences")
        );
    }

    fn files_config(files: &[&str]) -> InstructionsConfig {
        InstructionsConfig::from_file(InstructionsFileConfig {
            files: Some(files.iter().map(|file| file.to_string()).collect()),
            overrides: Vec::new(),
        })
        .unwrap()
    }

    fn file_list(files: &[&str]) -> Vec<String> {
        files.iter().map(|file| file.to_string()).collect()
    }

    fn project_override(
        path: Option<String>,
        remote: Option<String>,
        files: &[&str],
    ) -> InstructionsConfig {
        InstructionsConfig::from_file(InstructionsFileConfig {
            overrides: vec![ProjectOverrideFileConfig {
                path,
                remote,
                files: Some(files.iter().map(|file| file.to_string()).collect()),
            }],
            ..Default::default()
        })
        .unwrap()
    }

    #[test]
    fn load_instructions_configured_files_replace_the_default_list() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("AGENTS.md"), "team rules").unwrap();
        fs::write(dir.path().join("CLAUDE.md"), "claude rules").unwrap();

        let text = &load_instructions_with_global_dir(
            dir.path().to_str().unwrap(),
            None,
            &files_config(&["CLAUDE.md"]),
        )
        .text;
        assert!(text.contains("claude rules"));
        assert!(
            !text.contains("team rules"),
            "the configured list replaces the default, got {text}"
        );
    }

    #[test]
    fn load_instructions_empty_files_skip_project_but_local_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("AGENTS.md"), "team rules").unwrap();
        fs::write(dir.path().join("AGENTS.local.md"), "my preferences").unwrap();

        let text = &load_instructions_with_global_dir(
            dir.path().to_str().unwrap(),
            None,
            &files_config(&[]),
        )
        .text;
        assert!(text.contains("my preferences"));
        assert!(
            !text.contains("team rules"),
            "an empty files list loads no project instructions, got {text}"
        );
    }

    #[test]
    fn find_subdirectory_instructions_uses_the_configured_files() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("src");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("AGENTS.md"), "agents rules").unwrap();
        fs::write(sub.join("CLAUDE.md"), "claude rules").unwrap();

        let loaded = LoadedInstructions::new();
        let results =
            find_subdirectory_instructions(&sub, dir.path(), &loaded, &file_list(&["CLAUDE.md"]));

        assert_eq!(results.len(), 1);
        assert!(results[0].path.ends_with("CLAUDE.md"));
        assert_eq!(results[0].content, "claude rules");
    }

    #[test]
    fn load_instructions_project_path_override_wins() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::write(root.join("AGENTS.md"), "team rules").unwrap();
        fs::write(root.join("AGENTS.local.md"), "my preferences").unwrap();

        let config = project_override(Some(root.to_string_lossy().into_owned()), None, &[]);
        let text = &load_instructions_with_global_dir(root.to_str().unwrap(), None, &config).text;
        assert!(text.contains("my preferences"));
        assert!(
            !text.contains("team rules"),
            "a matching overrides entry replaces the file list, got {text}"
        );
    }

    #[test]
    fn load_instructions_project_path_matches_the_git_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        let sub = root.join("crates").join("a");
        fs::create_dir_all(&sub).unwrap();
        fs::write(root.join("AGENTS.md"), "root rules").unwrap();

        let config = project_override(
            Some(root.to_string_lossy().into_owned()),
            None,
            &["CLAUDE.md"],
        );
        let text = &load_instructions_with_global_dir(sub.to_str().unwrap(), None, &config).text;
        assert!(
            !text.contains("root rules"),
            "the override matches the git root from a subdirectory, got {text}"
        );
    }

    #[test]
    fn load_instructions_project_remote_override_wins() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for args in [
            vec!["init", "--quiet"],
            vec![
                "remote",
                "add",
                "origin",
                "https://github.com/example/repo.git",
            ],
        ] {
            let status = std::process::Command::new("git")
                .args(&args)
                .current_dir(&root)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        }
        fs::write(root.join("AGENTS.md"), "team rules").unwrap();

        let remote = "github.com/example/*".to_owned();
        let config = project_override(None, Some(remote), &[]);
        let text = &load_instructions_with_global_dir(root.to_str().unwrap(), None, &config).text;
        assert!(
            !text.contains("team rules"),
            "a matching remote entry replaces the file list, got {text}"
        );

        let other = project_override(
            None,
            Some("github.com/tontinton/*".to_owned()),
            &["CLAUDE.md"],
        );
        let text = &load_instructions_with_global_dir(root.to_str().unwrap(), None, &other).text;
        assert!(
            text.contains("team rules"),
            "a non-matching remote entry keeps the default list, got {text}"
        );
    }

    #[test]
    fn load_instructions_empty_when_no_files() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            load_instructions_with_global_dir(
                dir.path().to_str().unwrap(),
                None,
                &InstructionsConfig::default(),
            )
            .text
            .is_empty()
        );
    }

    #[test]
    fn load_instructions_empty_when_global_dir_has_no_file() {
        let cwd = tempfile::tempdir().unwrap();
        let global = tempfile::tempdir().unwrap();
        assert!(
            load_instructions_with_global_dir(
                cwd.path().to_str().unwrap(),
                Some(global.path()),
                &InstructionsConfig::default(),
            )
            .text
            .is_empty()
        );
    }

    #[test]
    fn load_instructions_includes_global_from_config_dir() {
        let cwd = tempfile::tempdir().unwrap();
        let global = tempfile::tempdir().unwrap();
        fs::write(global.path().join("AGENTS.md"), "global rules").unwrap();

        let text = load_instructions_with_global_dir(
            cwd.path().to_str().unwrap(),
            Some(global.path()),
            &InstructionsConfig::default(),
        )
        .text;
        assert!(text.contains("global rules"));
    }

    #[test]
    fn load_instructions_includes_parent_directory_instructions() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".git")).unwrap();

        let sub = dir.path().join("crates").join("a");
        fs::create_dir_all(&sub).unwrap();

        fs::write(dir.path().join("AGENTS.md"), "root rules").unwrap();
        fs::write(sub.join("AGENTS.md"), "crate rules").unwrap();

        let text = load_instructions_with_global_dir(
            sub.to_str().unwrap(),
            None,
            &InstructionsConfig::default(),
        )
        .text;
        assert!(
            text.contains("crate rules"),
            "should load instructions from cwd"
        );
        assert!(
            text.contains("root rules"),
            "should load instructions from project root"
        );
        assert!(
            text.find("root rules").unwrap() < text.find("crate rules").unwrap(),
            "root instructions should come before closer instructions"
        );
    }

    #[test]
    fn find_subdirectory_instructions_discovers_agents_md() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("src").join("api");
        fs::create_dir_all(&sub).unwrap();
        fs::write(dir.path().join("src").join("AGENTS.md"), "api rules").unwrap();

        let loaded = LoadedInstructions::new();
        let results =
            find_subdirectory_instructions(&sub, dir.path(), &loaded, &file_list(&["AGENTS.md"]));

        assert_eq!(results.len(), 1);
        assert!(results[0].path.ends_with("AGENTS.md"));
        assert_eq!(results[0].content, "api rules");
    }

    #[test]
    fn find_subdirectory_instructions_skips_root() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("AGENTS.md"), "root rules").unwrap();

        let loaded = LoadedInstructions::new();
        let from_root = find_subdirectory_instructions(
            dir.path(),
            dir.path(),
            &loaded,
            &file_list(&["AGENTS.md"]),
        );
        assert!(from_root.is_empty(), "should skip root-level directory");
    }

    #[test]
    fn find_subdirectory_instructions_skips_loaded_without_marking() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("src");
        fs::create_dir_all(&sub).unwrap();
        let agents_path = sub.join("AGENTS.md");
        fs::write(&agents_path, "rules").unwrap();

        let canonical = agents_path.canonicalize().unwrap();
        let loaded = LoadedInstructions::new();
        loaded.contains_or_insert(canonical.clone());
        let pre_loaded =
            find_subdirectory_instructions(&sub, dir.path(), &loaded, &file_list(&["AGENTS.md"]));
        assert!(pre_loaded.is_empty(), "should skip already-loaded files");

        let loaded = LoadedInstructions::new();
        let first =
            find_subdirectory_instructions(&sub, dir.path(), &loaded, &file_list(&["AGENTS.md"]));
        let second =
            find_subdirectory_instructions(&sub, dir.path(), &loaded, &file_list(&["AGENTS.md"]));
        assert_eq!(first.len(), 1);
        assert_eq!(
            second.len(),
            1,
            "finding is not seeing; the dispatcher marks the file when it attaches the block"
        );
        assert!(!loaded.contains(&canonical));
    }

    #[test]
    fn call_instructions_record_keeps_a_path_once() {
        let block = |content: &str| InstructionBlock {
            path: "/repo/sub/AGENTS.md".into(),
            content: content.into(),
        };
        let call = CallInstructions::default();
        call.record(vec![block("first"), block("again")]);
        call.record(vec![block("later")]);

        let blocks = call.take();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].content, "first");
        assert!(call.take().is_empty());
    }

    #[test]
    fn load_instructions_populates_loaded_set() {
        let dir = tempfile::tempdir().unwrap();
        let agents_path = dir.path().join("AGENTS.md");
        fs::write(&agents_path, "content").unwrap();

        let instr = load_instructions_with_global_dir(
            dir.path().to_str().unwrap(),
            None,
            &InstructionsConfig::default(),
        );
        assert!(
            instr
                .loaded
                .contains_or_insert(agents_path.canonicalize().unwrap())
        );
    }
}
