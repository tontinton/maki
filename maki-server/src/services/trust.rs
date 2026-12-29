use std::path::Path;

use maki_config::project::{self, TrustAnswer, TrustMode, TrustState, policy_grant};
use maki_config::{ProjectConfig, TrustConfig};
use maki_protocol::ProjectAnswers;
use maki_storage::StateDir;
use tracing::{info, warn};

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

/// Why a session in `cwd` runs on `project`, which only knows whether it is trusted.
pub fn state(project: &ProjectConfig, cwd: &Path, storage: &StateDir) -> TrustState {
    if project.is_trusted() {
        return TrustState::Trusted;
    }
    match project::resolve(storage, cwd, TrustMode::Consult).state {
        // A yes since. It counts from the next start on.
        TrustState::Trusted => TrustState::Inert,
        state => state,
    }
}

/// Where the project-wide answers of a session's permissions land, as the
/// TUI's prompt says it. Only a folder whose trust would load nothing
/// offers trusting it to save them.
pub fn project_answers(state: &TrustState) -> ProjectAnswers {
    match state {
        TrustState::Trusted => ProjectAnswers::Saved,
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
    use maki_protocol::{
        AskKinds, Attendance, BackgroundMode, ClientInfo, ClientKind, ExcludedTools, OpenSession,
        Policy, QuestionMode, SessionApi, SessionEvent, StartConfig, Subscriber,
    };
    use maki_storage::trusted_folders::{CanonicalFolder, TrustStatus, TrustedFolders};
    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;
    use crate::host::HostSettings;
    use crate::testing::{ScriptedProvider, Watch, consulting_host};

    /// Generous on purpose: the work under test is a few file reads, so any
    /// wait near this long is the deadlock and not a slow machine.
    const STDIN_DEADLOCK_TIMEOUT: Duration = Duration::from_secs(10);
    const DENY_SCOPE: &str = "acp-session-trust-boundary-test-deny";
    const ALLOW_SCOPE: &str = "acp-session-trust-boundary-test-allow";
    const POLICY_MATCH_GLOB: &str = "**";
    const POLICY_MISS_GLOB: &str = "/nowhere/*";
    const CLIENT: &str = "trust-tests";
    const GATED_FILE: &str = ".maki/init.lua";
    const GATED_INIT_SOURCE: &str = "return {}";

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

        let state = super::state(&config, project.path(), &storage);
        assert_eq!(project_answers(&state), expected);
    }

    /// The daemon looks at a session before a client does, and must not swallow it.
    #[tokio::test]
    async fn an_open_question_is_told_to_the_first_user_alone() {
        let (state, project) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        gated_project(project.path());
        let storage = StateDir::from_path(state.path().to_path_buf());
        let provider = ScriptedProvider::new(Vec::new());
        let host = consulting_host(provider, storage, HostSettings::default(), project.path());
        let open = OpenSession::New {
            id: None,
            cwd: project.path().to_path_buf(),
            policy: Policy {
                background: BackgroundMode::Blocking,
                questions: QuestionMode::Excluded,
                tools: ExcludedTools::default(),
            },
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        let session = host.open(open).await.unwrap().id;

        let mut told = Vec::new();
        for permission in [false, true, true] {
            let subscriber = Subscriber {
                attendance: Attendance::Interactive,
                asks: AskKinds {
                    permission,
                    ..AskKinds::default()
                },
                client: ClientInfo {
                    name: CLIENT.into(),
                    version: CLIENT.into(),
                    kind: ClientKind::Tui,
                },
            };
            let mut watch = Watch::attach(&host, &session, subscriber).await;
            watch.ready();
            let notices = watch.seen.iter().filter(|told| {
                matches!(&told.event, SessionEvent::Notice { text } if text.contains(GATED_FILE))
            });
            told.push(notices.count());
        }

        assert_eq!(told, [0, 1, 0]);
    }

    /// Its project answers are not saved by a process that began without them.
    #[test]
    fn a_yes_since_the_start_changes_nothing_for_the_session() {
        let (state, project) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        gated_project(project.path());
        let storage = StateDir::from_path(state.path().to_path_buf());
        let config = project::resolve(&storage, project.path(), TrustMode::Consult).project_config;
        let folder = CanonicalFolder::resolve(project.path()).unwrap();
        project::grant(&storage, &TrustQuestion::for_folder(&folder)).unwrap();

        let state = super::state(&config, project.path(), &storage);

        assert_eq!(project_answers(&state), ProjectAnswers::SessionOnly);
    }

    fn bash_rule(rule: &PermissionRule, scope: &str, effect: Effect) -> bool {
        rule.tool == ToolKey::native("bash")
            && rule.scope.as_deref() == Some(scope)
            && rule.effect == effect
    }
}
