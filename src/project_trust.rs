use std::env;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};

use color_eyre::Result;
use color_eyre::eyre::bail;
use maki_config::ProjectConfig;
#[cfg(unix)]
use maki_config::TrustConfig;
use maki_config::project::{self, TrustMode, TrustQuestion, confirm_trust};
#[cfg(unix)]
use maki_config::project::{TrustAnswer, policy_grant};
use maki_storage::trusted_folders::{CanonicalFolder, Change, TrustStatus, TrustedFolders};
use maki_storage::{StateDir, println};
#[cfg(unix)]
use rustix::termios::{QueueSelector, tcflush};

const NEEDS_A_TERMINAL: &str = "trust add needs a terminal confirmation or --yes";
#[cfg(unix)]
const ASK_NEEDS_A_TERMINAL: &str = "trust ask needs a terminal";

/// Answers the project root if it is trusted from now on.
pub fn add(storage: &StateDir, path: Option<&Path>, yes: bool) -> Result<Option<PathBuf>> {
    let path = resolve_argument(path)?;
    let folder = CanonicalFolder::resolve(ProjectConfig::discover(&path).config_root())?;
    // The same resolve a start in that folder would do, so the command and the
    // question agree on what is already covered and what changed.
    let decision = project::resolve(storage, &path, TrustMode::Consult);
    if let Some(warning) = decision.warning {
        bail!("{warning}");
    }
    if decision.project_config.is_trusted() {
        println!("Already trusted: {}", folder.path().display());
        return Ok(None);
    }
    // A broken store or folder already bailed above, so only the home
    // directory gets here with nothing grantable.
    let question = decision
        .state
        .grantable()
        .cloned()
        .unwrap_or_else(|| TrustQuestion::for_folder(&folder));

    if !yes {
        if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
            bail!(NEEDS_A_TERMINAL);
        }
        let stdin = io::stdin();
        let mut input = stdin.lock();
        let stderr = io::stderr();
        let mut output = stderr.lock();
        if !confirm_trust(&mut input, &mut output, &question)? {
            println!("Project was not trusted.");
            return Ok(None);
        }
    }

    project::grant(storage, &question).map_err(|error| color_eyre::eyre::eyre!("{error}"))?;
    println!("Trusted: {}", folder.path().display());
    Ok(Some(folder.path().to_path_buf()))
}

/// Whether a start in `folder` would ask, by the global `init.lua` of this machine.
#[cfg(unix)]
pub fn has_open_question(storage: &StateDir, folder: &Path, policy: &TrustConfig) -> bool {
    let state = project::resolve(storage, folder, TrustMode::Consult).state;
    policy.prompt && state.unanswered().is_some() && policy_grant(&state, policy).is_none()
}

/// The card of a local start, for a session that starts elsewhere. "Not now" is an
/// answer too, and so is a question that is not open any more. Answers the project root if
/// it is trusted from now on.
#[cfg(unix)]
pub fn ask(storage: &StateDir, folder: &Path) -> Result<Option<PathBuf>> {
    ask_with(storage, folder, |question| {
        if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
            bail!(ASK_NEEDS_A_TERMINAL);
        }
        // What the user typed while ssh logged in is no answer, and one `y` runs code.
        tcflush(io::stdin(), QueueSelector::IFlush)?;
        Ok(maki_ui::ask_trust(question))
    })
}

#[cfg(unix)]
fn ask_with(
    storage: &StateDir,
    folder: &Path,
    ask: impl FnOnce(&TrustQuestion) -> Result<TrustAnswer>,
) -> Result<Option<PathBuf>> {
    let resolve = || project::resolve(storage, folder, TrustMode::Consult);
    let asked = resolve();
    let Some(question) = asked.state.unanswered() else {
        return Ok(None);
    };
    let answer = ask(question)?;
    // A card can stand for hours, and a late yes must not overturn a `Never` given since.
    if resolve().state.unanswered().is_none() {
        return Ok(None);
    }
    let answered = project::apply_answer(storage, asked, answer);
    if let Some(warning) = answered.warning {
        bail!("{warning}");
    }
    let config = answered.project_config;
    let root = config.is_trusted().then(|| config.config_root());
    Ok(root.map(|root| root.canonicalize()).transpose()?)
}

/// Answers the project root, whether it had a decision or not.
pub fn remove(storage: &StateDir, path: Option<&Path>) -> Result<PathBuf> {
    let path = resolve_argument(path)?;
    let target = if path.exists() {
        ProjectConfig::discover(&path).config_root().to_path_buf()
    } else {
        path
    };
    match TrustedFolders::new(storage).remove(&target)? {
        Change::Changed => println!("Removed project trust decision."),
        Change::Unchanged => println!("Project has no stored trust decision."),
    }
    Ok(target.canonicalize().unwrap_or(target))
}

pub fn list(storage: &StateDir) -> Result<Vec<String>> {
    Ok(TrustedFolders::new(storage)
        .list()?
        .into_iter()
        .map(|decision| {
            let status = match decision.status {
                TrustStatus::Trusted => "trusted",
                TrustStatus::Rejected => "rejected",
                TrustStatus::Unknown => "unknown",
            };
            format!("{status}\t{}", decision.path.display())
        })
        .collect())
}

fn resolve_argument(path: Option<&Path>) -> Result<PathBuf> {
    match path {
        Some(path) => Ok(path.to_path_buf()),
        None => Ok(env::current_dir()?),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use clap::Parser;
    use test_case::test_case;

    use super::*;
    use crate::cli::{Cli, Command, TrustAction};

    const GIT_DIR: &str = ".git";
    const FILE_IN_PROJECT: &str = "README.md";

    /// `--yes` is a flag next to a positional path, so both orders have to land
    /// in the same place.
    #[test_case(&["trust", "add", "--yes", "/tmp"] ; "yes_before_path")]
    #[test_case(&["trust", "add", "/tmp", "--yes"] ; "yes_after_path")]
    fn trust_add_accepts_the_flag_on_either_side_of_the_path(args: &[&str]) {
        let cli = Cli::try_parse_from(std::iter::once("maki").chain(args.iter().copied())).unwrap();

        assert!(matches!(
            cli.command,
            Some(Command::Trust {
                action: TrustAction::Add { yes: true, .. }
            })
        ));
    }

    /// A path anywhere in the checkout trusts the checkout, so `maki trust add
    /// src/main.rs` does not quietly trust a subdirectory instead.
    #[test_case(false ; "the_checkout_itself")]
    #[test_case(true ; "a_file_inside_the_checkout")]
    fn add_and_remove_target_the_checkout_root(inside: bool) {
        let state = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        fs::create_dir(project.path().join(GIT_DIR)).unwrap();
        let file = project.path().join(FILE_IN_PROJECT);
        fs::write(&file, "test\n").unwrap();
        let target = if inside {
            file
        } else {
            project.path().to_path_buf()
        };
        let storage = StateDir::from_path(state.path().to_path_buf());
        let folder = CanonicalFolder::resolve(project.path()).unwrap();

        add(&storage, Some(&target), true).unwrap();
        assert!(TrustedFolders::new(&storage).contains(&folder).unwrap());

        remove(&storage, Some(&target)).unwrap();
        assert!(!TrustedFolders::new(&storage).contains(&folder).unwrap());
    }

    #[test]
    fn trust_list_labels_trusted_and_rejected_decisions() {
        let state = tempfile::tempdir().unwrap();
        let projects = tempfile::tempdir().unwrap();
        let trusted_path = projects.path().join("a-trusted");
        let rejected_path = projects.path().join("b-rejected");
        fs::create_dir(&trusted_path).unwrap();
        fs::create_dir(&rejected_path).unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let trusted = CanonicalFolder::resolve(&trusted_path).unwrap();
        let rejected = CanonicalFolder::resolve(&rejected_path).unwrap();
        let store = TrustedFolders::new(&storage);
        store.add(&trusted, &[]).unwrap();
        store.reject(&rejected).unwrap();

        assert_eq!(
            list(&storage).unwrap(),
            vec![
                format!("trusted\t{}", trusted.path().display()),
                format!("rejected\t{}", rejected.path().display()),
            ]
        );
    }
}

#[cfg(all(test, unix))]
mod ask_tests {
    use std::fs;

    use maki_config::project::GatedFile;
    use maki_config::{PROJECT_DIR, TrustFileConfig};
    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;

    const GIT_DIR: &str = ".git";

    /// A project nobody answered for that ships one gated file.
    fn gated_project() -> TempDir {
        let project = TempDir::new().unwrap();
        fs::create_dir(project.path().join(GIT_DIR)).unwrap();
        fs::create_dir(project.path().join(PROJECT_DIR)).unwrap();
        fs::write(project.path().join(GatedFile::InitLua.to_string()), "").unwrap();
        project
    }

    fn status(storage: &StateDir, project: &Path) -> TrustStatus {
        let folder = CanonicalFolder::resolve(project).unwrap();
        TrustedFolders::new(storage).status(&folder).unwrap()
    }

    #[test_case(TrustAnswer::Trust, TrustStatus::Trusted ; "a_yes")]
    #[test_case(TrustAnswer::Never, TrustStatus::Rejected ; "a_never")]
    #[test_case(TrustAnswer::NotNow, TrustStatus::Unknown ; "not_now_records_nothing")]
    fn each_answer_of_the_card_lands_in_the_store(answer: TrustAnswer, expected: TrustStatus) {
        let (state, project) = (TempDir::new().unwrap(), gated_project());
        let storage = StateDir::from_path(state.path().to_path_buf());

        ask_with(&storage, project.path(), |_| Ok(answer)).unwrap();

        assert_eq!(status(&storage, project.path()), expected);
    }

    /// A card on another terminal was quicker.
    #[test]
    fn a_late_yes_keeps_a_never_given_since() {
        let (state, project) = (TempDir::new().unwrap(), gated_project());
        let storage = StateDir::from_path(state.path().to_path_buf());

        ask_with(&storage, project.path(), |question| {
            project::deny(&storage, question).unwrap();
            Ok(TrustAnswer::Trust)
        })
        .unwrap();

        assert_eq!(status(&storage, project.path()), TrustStatus::Rejected);
    }

    /// The user saw one file, so his yes covers that one alone.
    #[test]
    fn a_file_that_came_behind_the_card_is_asked_about_next() {
        let (state, project) = (TempDir::new().unwrap(), gated_project());
        let storage = StateDir::from_path(state.path().to_path_buf());

        ask_with(&storage, project.path(), |_| {
            fs::write(project.path().join(GatedFile::Env.to_string()), "").unwrap();
            Ok(TrustAnswer::Trust)
        })
        .unwrap();

        let policy = TrustConfig::default();
        assert!(has_open_question(&storage, project.path(), &policy));
    }

    #[test]
    fn a_question_without_a_terminal_is_no_answer() {
        let (state, project) = (TempDir::new().unwrap(), gated_project());
        let storage = StateDir::from_path(state.path().to_path_buf());

        assert!(ask(&storage, project.path()).is_err());

        assert_eq!(status(&storage, project.path()), TrustStatus::Unknown);
    }

    /// What a start in the folder would ask about, and nothing else.
    #[test_case(None, None, true, true ; "nobody_answered")]
    #[test_case(Some(TrustAnswer::Trust), None, true, false ; "trusted")]
    #[test_case(Some(TrustAnswer::Never), None, true, false ; "never")]
    #[test_case(None, Some("**"), true, false ; "a_policy_answers")]
    #[test_case(None, None, false, false ; "the_card_is_off")]
    fn a_folder_with_an_open_question(
        answer: Option<TrustAnswer>,
        paths: Option<&str>,
        prompt: bool,
        open: bool,
    ) {
        let (state, project) = (TempDir::new().unwrap(), gated_project());
        let storage = StateDir::from_path(state.path().to_path_buf());
        if let Some(answer) = answer {
            ask_with(&storage, project.path(), |_| Ok(answer)).unwrap();
        }
        let policy = TrustConfig::from_file(TrustFileConfig {
            paths: paths.map(|path| vec![path.to_owned()]),
            prompt: Some(prompt),
        });

        let found = has_open_question(&storage, project.path(), &policy.unwrap());

        assert_eq!(found, open);
    }
}
