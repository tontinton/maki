//! What a stored session goes on with where its opener asked for nothing else (decision 24).
//! Its thinking level is settled with the config, which goes on giving one until somebody
//! picks it. `yolo` never comes back: whoever opens a session says anew that nobody is asked.

use std::path::PathBuf;

use maki_agent::session::StoredSession;
use maki_config::ModelPolicy;
use maki_protocol::Mode;
use maki_providers::model::Model;
use maki_storage::sessions::{SessionMeta, StoredMode};
use tracing::warn;

const UNUSABLE: &str = "cannot be used here";
const GOES_ON: &str = "the session goes on with";

/// Puts the model `stored` ran on in place of `model`, the one the host gives a new session.
/// If that is not to be had, it stays, and this returns what the user has to hear.
pub(super) async fn keep_model(
    model: &mut Model,
    stored: &StoredSession,
    policy: &ModelPolicy,
) -> Option<String> {
    let (spec, given) = (&stored.model, model.spec());
    if *spec == given {
        return None;
    }
    match Model::from_spec_with_policy(spec, policy).await {
        Ok(ran_on) => {
            *model = ran_on;
            None
        }
        Err(error) => {
            warn!(session = %stored.id, %spec, %given, %error, "a stored model cannot be used");
            Some(format!("{spec} {UNUSABLE} ({error}), {GOES_ON} {given}"))
        }
    }
}

/// With the plan file it kept, which only a session of this host can have named.
pub(super) fn mode(meta: &SessionMeta) -> Mode {
    match meta.mode {
        Some(StoredMode::Plan) => Mode::Plan {
            path: meta.plan_path.clone().map(PathBuf::from),
        },
        Some(StoredMode::Build) | None => Mode::Build,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    use maki_protocol::{
        AskKinds, BackgroundMode, ClientInfo, ClientKind, Command, CommandKey, ExcludedTools,
        OpenSession, Policy, PromptInput, QuestionMode, SessionApi, SessionConfig, SessionEvent,
        SessionId, StartConfig, Subscriber,
    };
    use maki_providers::Message;
    use maki_storage::StateDir;
    use maki_storage::sessions::{Effort, FORK_TITLE_PREFIX, SessionClaim, StoredThinking};
    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;
    use crate::host::{HostSettings, LocalHost, mint};
    use crate::testing::{EXCLUDED_MODEL, ScriptedProvider, Turn, Watch, scripted_host};

    const RAN_ON: &str = "anthropic/claude-sonnet-4-20250514";
    const ASKED_FOR: &str = "anthropic/claude-opus-4-20250514";
    /// No host can look it up.
    const NO_SPEC: &str = "a-model-without-its-provider";
    const HIGH: StoredThinking = StoredThinking::Effort {
        level: Effort::High,
    };
    const PLAN: &str = "/state/plans/calm-red-fox.md";
    const PLAN_NAME: &str = "plan.md";
    const PLANNED: &str = "1. split the parser";
    const CLIENT: &str = "stored-tests";
    const REPLY: &str = "done";
    const TOLD_TWICE: &str = "each client hears of it";

    struct Rig {
        host: Arc<LocalHost>,
        cwd: TempDir,
        state: TempDir,
    }

    impl Rig {
        fn new() -> Self {
            let (host, state) = scripted_host(vec![Turn::Text(REPLY)], HostSettings::default());
            let cwd = TempDir::new().unwrap();
            Self { host, cwd, state }
        }

        fn storage(&self) -> StateDir {
            StateDir::from_path(self.state.path().to_path_buf())
        }

        /// A session that ran on `model` in plan mode, with a level and `yolo` of the user's.
        fn planned(&self, model: &str) -> SessionId {
            self.planned_in(PLAN.as_ref(), model)
        }

        fn planned_in(&self, plan: &Path, model: &str) -> SessionId {
            let mut stored = StoredSession::new(model, &self.cwd.path().to_string_lossy());
            stored.push_message(Message::user(REPLY.into()));
            stored.meta.mode = Some(StoredMode::Plan);
            stored.meta.plan_path = Some(plan.to_string_lossy().into_owned());
            stored.meta.plan_written = true;
            stored.meta.thinking = Some(HIGH);
            stored.meta.thinking_explicit = true;
            stored.meta.fast = true;
            stored.meta.yolo = Some(true);
            let claim = SessionClaim::acquire(stored.id, &self.storage()).unwrap();
            stored.save(&claim, &self.storage()).unwrap();
            SessionId(stored.id.to_string())
        }

        async fn open(&self, request: OpenSession) -> SessionId {
            self.host.open(request).await.unwrap().id
        }

        async fn resume(&self, id: SessionId, config: StartConfig) -> SessionId {
            self.open(OpenSession::Resume {
                id,
                cwd: None,
                policy: policy(),
                config,
                mcp_servers: Vec::new(),
            })
            .await
        }

        async fn watch(&self, session: &SessionId, asks: AskKinds) -> Watch {
            let subscriber = Subscriber {
                asks,
                client: ClientInfo {
                    name: CLIENT.into(),
                    version: String::new(),
                    kind: ClientKind::Tui,
                },
            };
            let mut watch = Watch::attach(&*self.host, session, subscriber).await;
            watch.ready();
            watch
        }
    }

    fn fork(source: SessionId, mode: Option<Mode>) -> OpenSession {
        OpenSession::Fork {
            source,
            id: None,
            cwd: None,
            at: None,
            policy: policy(),
            config: StartConfig {
                mode,
                ..StartConfig::default()
            },
            mcp_servers: Vec::new(),
        }
    }

    fn policy() -> Policy {
        Policy {
            background: BackgroundMode::Blocking,
            questions: QuestionMode::Excluded,
            tools: ExcludedTools::default(),
        }
    }

    fn a_user() -> AskKinds {
        AskKinds {
            permission: true,
            ..AskKinds::default()
        }
    }

    fn as_stored() -> SessionConfig {
        SessionConfig {
            model: RAN_ON.into(),
            mode: planning(),
            thinking: Some(high()),
            fast: true,
            yolo: false,
            workflow: false,
            context_window: None,
        }
    }

    fn planning() -> Mode {
        Mode::Plan {
            path: Some(PLAN.into()),
        }
    }

    fn high() -> String {
        HIGH.to_string()
    }

    fn off() -> String {
        StoredThinking::Off.to_string()
    }

    fn notices(watch: &Watch) -> Vec<&str> {
        let seen = watch.seen.iter();
        seen.filter_map(|told| match &told.event {
            SessionEvent::Notice { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
    }

    /// Only what its opener names is other than the session had it.
    #[test_case(StartConfig::default(), as_stored() ; "nothing_else_asked_for")]
    #[test_case(StartConfig { model: Some(ASKED_FOR.into()), ..StartConfig::default() }, SessionConfig { model: ASKED_FOR.into(), ..as_stored() } ; "on_another_model")]
    #[test_case(StartConfig { mode: Some(Mode::Build), ..StartConfig::default() }, SessionConfig { mode: Mode::Build, ..as_stored() } ; "in_build_mode")]
    #[test_case(StartConfig { thinking: Some(off()), fast: Some(false), ..StartConfig::default() }, SessionConfig { thinking: Some(off()), fast: false, ..as_stored() } ; "slow_and_without_thinking")]
    #[tokio::test]
    async fn a_resumed_session_goes_on_as_it_was(asked: StartConfig, expected: SessionConfig) {
        let rig = Rig::new();
        let session = rig.resume(rig.planned(RAN_ON), asked).await;
        let watch = rig.watch(&session, a_user()).await;

        assert_eq!(watch.view.config, Some(expected));
        let plan = watch.view.plan_file.as_ref().unwrap();
        assert_eq!((&*plan.path, plan.shown), (Path::new(PLAN), true));
        assert!(notices(&watch).is_empty());
    }

    /// A copy is no other than what it was copied from.
    #[tokio::test]
    async fn a_fork_goes_on_on_the_model_of_its_source() {
        let rig = Rig::new();
        let fork = rig.open(fork(rig.planned(RAN_ON), None)).await;
        let view = rig.watch(&fork, a_user()).await.view;
        let config = view.config.unwrap();
        assert_eq!((&*config.model, config.fast), (RAN_ON, true));
        assert_eq!(view.title, Some(format!("{FORK_TITLE_PREFIX}{REPLY}")));
    }

    /// The copy is a file of its own, which no client can know. So one that asks for
    /// plan mode names no file, and means that copy.
    #[test_case(None ; "left_out")]
    #[test_case(Some(Mode::Plan { path: None }) ; "asked_for")]
    #[tokio::test]
    async fn a_fork_in_plan_mode_goes_on_with_a_copy_of_the_plan(mode: Option<Mode>) {
        let rig = Rig::new();
        let plan = rig.cwd.path().join(PLAN_NAME);
        fs::write(&plan, PLANNED).unwrap();
        let fork = rig.open(fork(rig.planned_in(&plan, RAN_ON), mode)).await;
        let config = rig.watch(&fork, a_user()).await.view.config.unwrap();
        let copy = match config.mode {
            Mode::Plan { path: Some(copy) } => copy,
            other => panic!("{other:?}"),
        };
        assert_ne!(copy, plan);
        assert_eq!(fs::read_to_string(copy).unwrap(), PLANNED);
    }

    /// The daemon looks at a session first, which must not swallow it.
    #[test_case(EXCLUDED_MODEL ; "the_policy_refuses")]
    #[test_case(NO_SPEC ; "nobody_knows")]
    #[tokio::test]
    async fn a_model_that_is_gone_is_told_to_the_first_user(model: &str) {
        let rig = Rig::new();
        let session = rig.resume(rig.planned(model), StartConfig::default()).await;

        let daemon = rig.watch(&session, AskKinds::default()).await;
        assert!(notices(&daemon).is_empty());
        let user = rig.watch(&session, a_user()).await;
        let given = ScriptedProvider::model().spec();
        assert_eq!(user.view.config.as_ref().unwrap().model, given);
        let [notice] = notices(&user)[..] else {
            panic!("{:?}", notices(&user));
        };
        assert!(notice.starts_with(model) && notice.ends_with(&given));
        let next = rig.watch(&session, a_user()).await;
        assert!(notices(&next).is_empty(), "{TOLD_TWICE}");
    }

    /// The host itself picked the file, so nobody but the session's own file knows it.
    #[tokio::test]
    async fn a_plan_file_the_host_picked_comes_back() {
        let rig = Rig::new();
        let open = OpenSession::New {
            id: None,
            cwd: rig.cwd.path().to_path_buf(),
            policy: policy(),
            config: StartConfig {
                mode: Some(Mode::Plan { path: None }),
                ..StartConfig::default()
            },
            mcp_servers: Vec::new(),
        };
        let session = rig.open(open).await;
        let mut watch = rig.watch(&session, a_user()).await;
        let before = watch.view.config.clone();
        let input = PromptInput {
            text: REPLY.into(),
            images: Vec::new(),
        };
        let prompt = Command::Prompt { input };
        let sent = rig.host.send(&watch.id, CommandKey(mint()), prompt).await;
        sent.unwrap();
        watch.run_ended().await;
        rig.host.close(session.clone()).await.unwrap();

        let session = rig.resume(session, StartConfig::default()).await;
        let watch = rig.watch(&session, a_user()).await;
        assert_eq!(watch.view.config, before);
    }
}
