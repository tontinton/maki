use std::path::Path;

use maki_config::project::{
    self, GatedFile, TrustAnswer, TrustMode, TrustQuestion, TrustState, policy_grant,
};
use maki_config::{ProjectConfig, TrustConfig};
use maki_protocol::{Ask, AskAnswer, ProjectAnswers, TrustAnswer as AskedTrust};
use maki_storage::StateDir;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::host::{TrustAsk, TrustGate};

/// How a process's folder trust ask ended, shared by all its sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderAnswer {
    Awaited,
    /// The process still runs under the trust the store holds.
    Kept,
    /// The store no longer holds the trust the process started with, so
    /// its sessions run nothing until whoever runs it restarts it.
    Moved,
}

/// How a daemon's worker asks for its folder's trust (decision 10).
#[derive(Clone)]
pub struct AskTrust {
    /// What the process started with and keeps.
    pub trusted: bool,
    pub answered: watch::Sender<FolderAnswer>,
}

impl AskTrust {
    pub fn new(trusted: bool) -> Self {
        Self {
            trusted,
            answered: watch::Sender::new(FolderAnswer::Awaited),
        }
    }
}

/// Permissions, where a saved answer lands, and MCP config follow the
/// session's folder and its own trust decision. Nothing asks here, so the
/// stored decision and `trust.paths` are the whole answer.
pub fn session_project_config(
    cwd: &Path,
    storage: &StateDir,
    mode: TrustMode,
    policy: &TrustConfig,
) -> ProjectConfig {
    let mut decision = project::resolve(storage, cwd, mode);
    if let Some(pattern) = policy_grant(&decision.state, policy) {
        // Nobody is asked here, so policy is the only yes a cwd with no
        // stored decision can get. Recorded like any other yes so `maki trust
        // list` shows what this server trusted on the client's behalf.
        info!(%pattern, cwd = %cwd.display(), "folder trusted by trust.paths policy");
        decision = project::apply_answer(storage, decision, TrustAnswer::Trust);
    }
    // Nobody saw a card, so the log is the only place the restriction shows.
    for warning in decision.notices() {
        warn!(%warning, "project configuration trust warning");
    }
    decision.project_config
}

/// How a session in `cwd` waits on its folder's trust. `asking` is the
/// process's: once any session answered, the others' asks are withdrawn
/// and no new one is raised, so the user is asked once. An answer that
/// moved the folder's trust off the process's holds every session's
/// queue, one that raised no ask included, so nothing runs under the trust
/// about to be replaced.
pub fn trust_gate(cwd: &Path, storage: &StateDir, mode: TrustMode, asking: &AskTrust) -> TrustGate {
    TrustGate {
        ask: trust_ask(cwd, storage, mode, asking),
        settled: asking.answered.subscribe(),
    }
}

/// The trust ask of a session in `cwd`, while the folder ships gated files
/// nobody answered for. The answer is recorded against the question as it
/// was asked, so a file added meanwhile is never trusted unseen. It only
/// changes the store: the process that asked keeps the trust it started
/// with, and whoever runs it restarts it (decision 10).
fn trust_ask(
    cwd: &Path,
    storage: &StateDir,
    mode: TrustMode,
    asking: &AskTrust,
) -> Option<TrustAsk> {
    if *asking.answered.borrow() != FolderAnswer::Awaited {
        return None;
    }
    let question = project::resolve(storage, cwd, mode)
        .state
        .unanswered()?
        .clone();
    let ask = Ask::Trust {
        path: question.folder.path().to_path_buf(),
        present: file_names(&question.present),
        added: file_names(&question.added),
    };
    let (storage, cwd) = (storage.clone(), cwd.to_path_buf());
    let AskTrust { trusted, answered } = asking.clone();
    let apply = move |answer: AskAnswer| {
        let AskAnswer::Trust { answer } = answer else {
            return;
        };
        record(&storage, &question, &answer);
        // As the daemon reads it, so the process holds exactly when the
        // daemon is about to restart it.
        let now = project::resolve(&storage, &cwd, TrustMode::Consult)
            .project_config
            .is_trusted();
        answered.send_replace(match now == trusted {
            true => FolderAnswer::Kept,
            false => FolderAnswer::Moved,
        });
    };
    Some(TrustAsk {
        ask,
        apply: Box::new(apply),
    })
}

/// Only while the folder still waits for an answer, as the card's answer
/// does: a stale yes must not overturn a `Never` given since.
fn record(storage: &StateDir, question: &TrustQuestion, answer: &AskedTrust) {
    let folder = question.folder.path();
    let state = project::resolve(storage, folder, TrustMode::Consult).state;
    if state.unanswered().is_none() {
        info!(folder = %folder.display(), ?answer, "the folder was answered for since, keeping that answer");
        return;
    }
    let recorded = match answer {
        AskedTrust::Trust => project::grant(storage, question),
        AskedTrust::Never => project::deny(storage, question),
        _ => return,
    };
    match recorded {
        Ok(()) => info!(folder = %folder.display(), ?answer, "trust answer recorded"),
        Err(error) => warn!(folder = %folder.display(), %error, "trust answer not recorded"),
    }
}

fn file_names(files: &[GatedFile]) -> Vec<String> {
    files
        .iter()
        .map(|file| file.file_name().to_owned())
        .collect()
}

/// Where the project-wide answers of a session's permissions land, as the
/// TUI's prompt says it. Only a folder whose trust would load nothing
/// offers trusting it to save them. Reads the trust store.
pub fn project_answers(project: &ProjectConfig, cwd: &Path, storage: &StateDir) -> ProjectAnswers {
    if project.is_trusted() {
        return ProjectAnswers::Saved;
    }
    match project::resolve(storage, cwd, TrustMode::Consult).state {
        TrustState::Vacant(_) => ProjectAnswers::SessionUntilTrusted,
        _ => ProjectAnswers::SessionOnly,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::sync_channel;
    use std::time::Duration;

    use maki_config::project::TrustQuestion;
    use maki_config::{Effect, PermissionRule, ToolKey, TrustFileConfig};
    use maki_storage::trusted_folders::{CanonicalFolder, TrustStatus, TrustedFolders};
    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;

    /// Generous on purpose: the work under test is a few file reads, so any
    /// wait near this long is the deadlock and not a slow machine.
    const STDIN_DEADLOCK_TIMEOUT: Duration = Duration::from_secs(10);
    const DENY_SCOPE: &str = "acp-session-trust-boundary-test-deny";
    const ALLOW_SCOPE: &str = "acp-session-trust-boundary-test-allow";
    const POLICY_MATCH_GLOB: &str = "**";
    const POLICY_MISS_GLOB: &str = "/nowhere/*";
    const GATED_INIT_SOURCE: &str = "return {}";
    const NOT_ASKED: &str = "a gated folder nobody answered for is asked about";
    const NEVER_OVERTURNED: &str = "a later Never must survive a stale answer";
    const ASKED_UNGATED: &str = "a folder that ships nothing gated is asked about";

    /// The client picks the session cwd, so that folder's stored trust decides
    /// whether its `.maki` may widen permissions. Its deny rules need no trust:
    /// a repository can only narrow what the agent may do.
    #[test]
    fn session_project_config_follows_stored_folder_trust() {
        let state = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        let maki_dir = project.path().join(".maki");
        std::fs::create_dir(project.path().join(".git")).unwrap();
        std::fs::create_dir(&maki_dir).unwrap();
        std::fs::write(
            maki_dir.join("permissions.toml"),
            format!("[bash]\ndeny = [\"{DENY_SCOPE}\"]\nallow = [\"{ALLOW_SCOPE}\"]\n"),
        )
        .unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());

        let untrusted = session_project_config(
            project.path(),
            &storage,
            TrustMode::Consult,
            &TrustConfig::default(),
        );
        assert!(!untrusted.is_trusted());
        let rules = maki_config::load_permissions(&untrusted).rules;
        assert!(
            rules
                .iter()
                .any(|rule| bash_rule(rule, DENY_SCOPE, Effect::Deny))
        );
        assert!(
            !rules
                .iter()
                .any(|rule| rule.scope.as_deref() == Some(ALLOW_SCOPE))
        );

        let folder = CanonicalFolder::resolve(project.path()).unwrap();
        project::grant(&storage, &TrustQuestion::for_folder(&folder)).unwrap();

        let trusted = session_project_config(
            project.path(),
            &storage,
            TrustMode::Consult,
            &TrustConfig::default(),
        );
        assert!(trusted.is_trusted());
        assert_eq!(
            trusted.config_root(),
            ProjectConfig::discover(project.path()).config_root()
        );
        let rules = maki_config::load_permissions(&trusted).rules;
        assert!(
            rules
                .iter()
                .any(|rule| bash_rule(rule, DENY_SCOPE, Effect::Deny))
        );
        assert!(
            rules
                .iter()
                .any(|rule| bash_rule(rule, ALLOW_SCOPE, Effect::Allow))
        );
    }

    /// ACP resolves folder trust from its dispatch loop, on the same executor
    /// that another thread is blocking on a whole stdin read. Reaching for
    /// stdin on a path that can never ask a question parked the loop until the
    /// client sent bytes it was only going to send after our answer, so the
    /// first session hung forever.
    #[test]
    fn resolving_trust_without_a_prompt_does_not_wait_for_stdin() {
        let state = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        gated_project(project.path());
        let storage = StateDir::from_path(state.path().to_path_buf());
        let cwd = project.path().to_path_buf();

        let held = std::io::stdin().lock();
        let (done_tx, done_rx) = sync_channel(1);
        let worker = std::thread::spawn(move || {
            let config =
                session_project_config(&cwd, &storage, TrustMode::Consult, &TrustConfig::default());
            let _ = done_tx.send(config.is_trusted());
        });

        let finished = done_rx.recv_timeout(STDIN_DEADLOCK_TIMEOUT);
        drop(held);
        worker.join().unwrap();

        assert_eq!(
            finished,
            Ok(false),
            "a non-interactive trust resolution must not touch stdin"
        );
    }

    /// A session cwd shipping one gated file, so a start there has a real
    /// question for the policy to answer.
    fn gated_project(project: &Path) {
        std::fs::create_dir(project.join(".git")).unwrap();
        std::fs::create_dir(project.join(".maki")).unwrap();
        std::fs::write(project.join(".maki/init.lua"), GATED_INIT_SOURCE).unwrap();
    }

    fn trust(answer: AskedTrust) -> AskAnswer {
        AskAnswer::Trust { answer }
    }

    /// A `Never` given while the ask waited stands, as the card's guard
    /// keeps it against a policy grant.
    #[test]
    fn a_stale_yes_keeps_a_later_never() {
        let state = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        gated_project(project.path());
        let storage = StateDir::from_path(state.path().to_path_buf());
        let asking = AskTrust::new(false);
        let gate = trust_gate(project.path(), &storage, TrustMode::Consult, &asking);
        let asked = gate.ask.expect(NOT_ASKED);
        let folder = CanonicalFolder::resolve(project.path()).unwrap();
        project::deny(&storage, &TrustQuestion::for_folder(&folder)).unwrap();

        (asked.apply)(trust(AskedTrust::Trust));

        assert_eq!(
            TrustedFolders::new(&storage).status(&folder).unwrap(),
            TrustStatus::Rejected,
            "{NEVER_OVERTURNED}"
        );
        assert_eq!(*gate.settled.borrow(), FolderAnswer::Kept);
    }

    /// One answer settles the folder for every session of the process, a
    /// dismissal settles only its own. Only a yes moves an untrusted
    /// process's folder off its trust.
    #[test_case(trust(AskedTrust::NotNow), FolderAnswer::Kept ; "an_answer_that_keeps_the_trust")]
    #[test_case(trust(AskedTrust::Trust), FolderAnswer::Moved ; "an_answer_that_moves_it")]
    #[test_case(AskAnswer::Dismissed, FolderAnswer::Awaited ; "a_dismissal")]
    fn an_answer_settles_the_folder_for_every_session(answer: AskAnswer, expected: FolderAnswer) {
        let state = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        gated_project(project.path());
        let storage = StateDir::from_path(state.path().to_path_buf());
        let asking = AskTrust::new(false);
        let gate = || trust_gate(project.path(), &storage, TrustMode::Consult, &asking);
        let first = gate().ask.expect(NOT_ASKED);
        let second = gate();
        assert!(second.ask.is_some(), "{NOT_ASKED}");

        (first.apply)(answer);

        assert_eq!(*second.settled.borrow(), expected);
        assert_eq!(gate().ask.is_none(), expected != FolderAnswer::Awaited);
    }

    /// A session opened before the folder shipped anything gated raised no
    /// ask, and still holds once another session's yes moved the trust.
    #[test]
    fn a_session_that_raised_no_ask_hears_the_answer() {
        let state = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let asking = AskTrust::new(false);
        let gate = || trust_gate(project.path(), &storage, TrustMode::Consult, &asking);
        let vacant = gate();
        assert!(vacant.ask.is_none(), "{ASKED_UNGATED}");
        gated_project(project.path());

        (gate().ask.expect(NOT_ASKED).apply)(trust(AskedTrust::Trust));

        assert_eq!(*vacant.settled.borrow(), FolderAnswer::Moved);
    }

    fn trust_policy(pattern: &str) -> TrustConfig {
        TrustConfig::from_file(TrustFileConfig {
            paths: Some(vec![pattern.to_owned()]),
            prompt: Some(false),
        })
        .expect("valid trust pattern")
    }

    /// The container image's global `init.lua` is the only thing that can
    /// answer for an ACP run, and its answer has to reach the store: the next
    /// start consults that alone, and `maki trust list` has to show it.
    #[test_case(POLICY_MATCH_GLOB, true ; "a_matching_pattern_grants_without_asking")]
    #[test_case(POLICY_MISS_GLOB, false ; "a_non_matching_pattern_leaves_the_folder_untrusted")]
    fn policy_answers_a_session_cwd(pattern: &str, expected_trusted: bool) {
        let state = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        gated_project(project.path());
        let storage = StateDir::from_path(state.path().to_path_buf());

        let config = session_project_config(
            project.path(),
            &storage,
            TrustMode::Consult,
            &trust_policy(pattern),
        );

        assert_eq!(config.is_trusted(), expected_trusted);
        let recorded = project::resolve(&storage, project.path(), TrustMode::Consult);
        assert_eq!(recorded.project_config.is_trusted(), expected_trusted);
    }

    /// A recorded `Never` is an answer, and `grant` replaces a rejection in the
    /// store. A policy that overturned one would delete the decision the user
    /// went out of their way to give, on every session the client opens.
    #[test]
    fn policy_does_not_overturn_a_recorded_rejection() {
        let state = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        gated_project(project.path());
        let storage = StateDir::from_path(state.path().to_path_buf());
        let folder = CanonicalFolder::resolve(project.path()).unwrap();
        project::deny(&storage, &TrustQuestion::for_folder(&folder)).unwrap();

        let config = session_project_config(
            project.path(),
            &storage,
            TrustMode::Consult,
            &trust_policy(POLICY_MATCH_GLOB),
        );

        assert!(!config.is_trusted());
        assert_eq!(
            TrustedFolders::new(&storage).status(&folder).unwrap(),
            TrustStatus::Rejected,
            "the rejection must survive a matching policy"
        );
    }

    #[test_case(false, false, ProjectAnswers::SessionUntilTrusted ; "a_folder_that_ships_nothing_offers_trust")]
    #[test_case(true, false, ProjectAnswers::SessionOnly ; "a_gated_folder_keeps_them_for_the_session")]
    #[test_case(true, true, ProjectAnswers::Saved ; "a_trusted_folder_saves_them")]
    fn project_answers_follow_the_folder_trust(
        gated: bool,
        trusted: bool,
        expected: ProjectAnswers,
    ) {
        let state = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        if gated {
            gated_project(project.path());
        } else {
            std::fs::create_dir(project.path().join(".git")).unwrap();
        }
        let storage = StateDir::from_path(state.path().to_path_buf());
        if trusted {
            let folder = CanonicalFolder::resolve(project.path()).unwrap();
            project::grant(&storage, &TrustQuestion::for_folder(&folder)).unwrap();
        }
        let config = session_project_config(
            project.path(),
            &storage,
            TrustMode::Consult,
            &TrustConfig::default(),
        );

        assert_eq!(project_answers(&config, project.path(), &storage), expected);
    }

    fn bash_rule(rule: &PermissionRule, scope: &str, effect: Effect) -> bool {
        rule.tool == ToolKey::native("bash")
            && rule.scope.as_deref() == Some(scope)
            && rule.effect == effect
    }
}
