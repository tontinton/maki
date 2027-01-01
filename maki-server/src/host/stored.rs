//! What a stored session goes on with where its opener asked for nothing else (decision 24).
//! Its thinking level is settled with the config, which goes on giving one until somebody
//! picks it. Its rules and `yolo` come back only on the own host of a TUI: whoever opens a
//! session elsewhere says anew that nobody is asked.

use std::path::{Path, PathBuf};

use maki_agent::session::StoredSession;
use maki_config::ModelPolicy;
use maki_protocol::Mode;
use maki_providers::model::{Model, ModelError};
use maki_storage::sessions::{SessionClaim, SessionMeta, StoredMode};
use tracing::warn;

const UNUSABLE: &str = "cannot be used here";
const GOES_ON: &str = "the session goes on with";
const PLAN_GONE: &str = "The plan file is gone, the next plan starts a new one:";

/// Puts the model `stored` ran on in place of `model`, the one the host gives a new session.
/// If that is not to be had, it stays, and this returns what the user has to hear. Only one who
/// `can_wait` has the catalog of all models fetched for one that nobody here knows.
pub(super) async fn keep_model(
    model: &mut Model,
    stored: &StoredSession,
    policy: &ModelPolicy,
    can_wait: bool,
) -> Option<String> {
    let (spec, given) = (&stored.model, model.spec());
    if *spec == given {
        return None;
    }
    let found = match can_wait {
        true => Model::from_spec_with_policy(spec, policy).await,
        false if policy.allows(spec) => Model::from_spec(spec),
        false => Err(ModelError::NotAllowed(spec.clone())),
    };
    match found {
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

/// Takes the plan out of `meta` if the user was shown one and its file is gone, and returns
/// what he has to hear. One that nobody wrote yet has no file either, and is no loss.
pub(super) fn drop_lost_plan(meta: &mut SessionMeta) -> Option<String> {
    let was_shown = meta.plan_written;
    let is_lost = |plan: &mut String| was_shown && !Path::new(plan).exists();
    let plan = meta.plan_path.take_if(is_lost)?;
    meta.plan_written = false;
    Some(format!("{PLAN_GONE} {plan}"))
}

/// `maki -c` goes on with the session a person had last, also if he only looked at it.
pub(super) fn note_opened(claim: &SessionClaim, cwd: &Path) {
    if let Err(error) = claim.note_opened(&cwd.to_string_lossy()) {
        warn!(session = %claim.id(), %error, "`-c` opens another session");
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    use maki_protocol::{
        AskKinds, BackgroundMode, ClientInfo, ClientKind, Command, CommandKey, ConfigChange,
        ExcludedTools, ListFilter, OpenSession, Policy, PromptInput, QuestionMode, RuleLayer,
        SessionApi, SessionConfig, SessionEvent, SessionId, StartConfig, Subscriber,
    };
    use maki_providers::Message;
    use maki_storage::StateDir;
    use maki_storage::sessions::{
        Effort, FORK_TITLE_PREFIX, StoredEffect, StoredRule, StoredThinking,
    };
    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;
    use crate::host::{HostParams, HostSettings, LocalHost, mint, session_ref};
    use crate::testing::{
        EXCLUDED_MODEL, ScriptedProvider, ScriptedStack, Turn, Watch, scripted_host,
    };

    const RAN_ON: &str = "anthropic/claude-sonnet-4-20250514";
    const ASKED_FOR: &str = "anthropic/claude-opus-4-20250514";
    /// No host can look it up.
    const NO_SPEC: &str = "a-model-without-its-provider";
    const HIGH: StoredThinking = StoredThinking::Effort {
        level: Effort::High,
    };
    const CAP: u32 = 50_000;
    const PLAN_NAME: &str = "plan.md";
    const PLANNED: &str = "1. split the parser";
    const CLIENT: &str = "stored-tests";
    const REPLY: &str = "done";
    const TOLD_TWICE: &str = "each client hears of it";
    const ELSEWHERE: &str = "elsewhere";
    const RULE: &str = "bash";
    const RIGHTS_BY_WIRE: &str = "a host that serves a wire gave a session its rights back";
    const RIGHTS_WIPED: &str = "a host wiped the rights it does not give back";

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

        /// `is_served` as one that clients reach over a wire.
        fn of_a_tui(is_tui: bool, is_served: bool) -> Self {
            Self::with_flag(false, is_tui, is_served)
        }

        /// The same of a maki that started with `--yolo`, if `flag`.
        fn with_flag(flag: bool, is_tui: bool, is_served: bool) -> Self {
            let (cwd, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
            let provider = ScriptedProvider::new(vec![Turn::Text(REPLY)]);
            let stack = ScriptedStack::new(provider).with_yolo(flag);
            let storage = StateDir::from_path(state.path().to_path_buf());
            let folder = cwd.path().canonicalize().unwrap();
            let host = LocalHost::new(HostParams {
                is_tui,
                settings: HostSettings {
                    folder: is_served.then_some(folder),
                    ..HostSettings::default()
                },
                ..HostParams::new(Arc::new(stack), storage)
            });
            let host = Arc::new(host);
            Self { host, cwd, state }
        }

        /// Shown, and still there.
        fn plan(&self) -> PathBuf {
            let plan = self.state.path().join(PLAN_NAME);
            fs::write(&plan, PLANNED).unwrap();
            plan
        }

        fn load(&self, id: &SessionId) -> StoredSession {
            let id = session_ref(id).unwrap().id();
            StoredSession::read_only(id, &self.storage()).unwrap()
        }

        async fn send(&self, watch: &Watch, command: Command) {
            let sent = self.host.send(&watch.id, CommandKey(mint()), command);
            sent.await.unwrap();
        }

        fn storage(&self) -> StateDir {
            StateDir::from_path(self.state.path().to_path_buf())
        }

        /// A session that ran on `model` in plan mode, with a level and `yolo` of the user's.
        fn planned(&self, model: &str) -> SessionId {
            self.planned_in(&self.plan(), model)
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
            stored.meta.workflow = true;
            stored.meta.yolo = Some(true);
            stored.meta.session_rules = vec![rule()];
            self.save(stored)
        }

        /// One that says `yolo` and nothing else.
        fn with_yolo(&self, yolo: Option<bool>) -> SessionId {
            let mut stored = StoredSession::new(RAN_ON, &self.cwd.path().to_string_lossy());
            stored.push_message(Message::user(REPLY.into()));
            stored.meta.yolo = yolo;
            self.save(stored)
        }

        fn save(&self, mut stored: StoredSession) -> SessionId {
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

        /// What its clients are told as it opens with `config`, and what its file has after
        /// a run.
        async fn resumed_yolo(&self, id: SessionId, config: StartConfig) -> (bool, Option<bool>) {
            self.resume(id.clone(), config).await;
            let mut watch = self.watch(&id, a_user()).await;
            let told = watch.view.config.clone().unwrap().yolo;
            self.prompt(&mut watch).await;
            self.host.close(id.clone()).await.unwrap();
            (told, self.load(&id).meta.yolo)
        }

        async fn prompt(&self, watch: &mut Watch) {
            let input = PromptInput {
                text: REPLY.into(),
                images: Vec::new(),
            };
            self.send(watch, Command::Prompt { input }).await;
            watch.run_ended().await;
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

    fn rule() -> StoredRule {
        StoredRule {
            tool: RULE.into(),
            scope: None,
            effect: StoredEffect::Allow,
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

    fn as_stored(plan: &Path) -> SessionConfig {
        SessionConfig {
            model: RAN_ON.into(),
            mode: Mode::Plan {
                path: Some(plan.into()),
            },
            thinking: Some(high()),
            thinking_picked: true,
            fast: true,
            yolo: false,
            workflow: true,
            context_window: None,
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
    #[test_case(StartConfig::default(), |_| {} ; "nothing_else_asked_for")]
    #[test_case(StartConfig { model: Some(ASKED_FOR.into()), ..StartConfig::default() }, |config| config.model = ASKED_FOR.into() ; "on_another_model")]
    #[test_case(StartConfig { mode: Some(Mode::Build), ..StartConfig::default() }, |config| config.mode = Mode::Build ; "in_build_mode")]
    #[test_case(StartConfig { thinking: Some(off()), fast: Some(false), ..StartConfig::default() }, |config| { config.thinking = Some(off()); config.fast = false } ; "slow_and_without_thinking")]
    #[test_case(StartConfig { workflow: Some(false), ..StartConfig::default() }, |config| config.workflow = false ; "without_the_workflow")]
    #[test_case(StartConfig { context_window: Some(CAP), ..StartConfig::default() }, |config| config.context_window = Some(CAP) ; "under_a_cap")]
    #[tokio::test]
    async fn a_resumed_session_goes_on_as_it_was(
        asked: StartConfig,
        differs: fn(&mut SessionConfig),
    ) {
        let rig = Rig::new();
        let session = rig.resume(rig.planned(RAN_ON), asked).await;
        let watch = rig.watch(&session, a_user()).await;

        let mut expected = as_stored(&rig.plan());
        differs(&mut expected);
        assert_eq!(watch.view.config, Some(expected));
        let plan = watch.view.plan_file.as_ref().unwrap();
        assert_eq!((&plan.path, plan.shown), (&rig.plan(), true));
        assert!(notices(&watch).is_empty());
    }

    #[tokio::test]
    async fn a_host_brings_back_the_workflow_mode() {
        let rig = Rig::new();
        let open = OpenSession::New {
            id: None,
            cwd: rig.cwd.path().to_path_buf(),
            policy: policy(),
            config: StartConfig {
                workflow: Some(true),
                context_window: Some(CAP),
                ..StartConfig::default()
            },
            mcp_servers: Vec::new(),
        };
        let session = rig.open(open).await;
        let mut watch = rig.watch(&session, a_user()).await;
        assert!(watch.view.config.as_ref().unwrap().workflow);
        rig.prompt(&mut watch).await;
        // The agent measures against it, and does not only say so.
        assert_eq!(watch.view.context.as_ref().unwrap().window, CAP);
        rig.host.close(session.clone()).await.unwrap();

        let session = rig.resume(session, StartConfig::default()).await;
        let watch = rig.watch(&session, a_user()).await;
        let config = watch.view.config.unwrap();
        assert_eq!((config.workflow, config.context_window), (true, Some(CAP)));
    }

    /// The next prompt may never come.
    #[tokio::test]
    async fn a_setting_is_stored_as_a_client_sets_it() {
        let rig = Rig::new();
        let session = rig.planned(RAN_ON);
        let asked = StartConfig {
            fast: Some(false),
            ..StartConfig::default()
        };
        rig.resume(session.clone(), asked).await;
        let watch = rig.watch(&session, a_user()).await;
        let before = rig.load(&session);
        assert!(before.meta.fast && before.meta.workflow);

        let change = ConfigChange::Workflow { on: false };
        rig.send(&watch, Command::Config { change }).await;
        rig.host.close(session.clone()).await.unwrap();
        let meta = rig.load(&session).meta;
        assert!(!meta.fast && !meta.workflow);
    }

    /// The user would look for it, and the model would be told to write there.
    #[tokio::test]
    async fn a_plan_file_that_is_gone_is_told_and_replaced() {
        let rig = Rig::new();
        let session = rig.planned(RAN_ON);
        let gone = rig.plan();
        fs::remove_file(&gone).unwrap();
        rig.resume(session.clone(), StartConfig::default()).await;

        let watch = rig.watch(&session, a_user()).await;
        let [notice] = notices(&watch)[..] else {
            panic!("{:?}", notices(&watch));
        };
        assert!(notice.contains(&*gone.to_string_lossy()), "{notice}");
        let plan = watch.view.plan_file.as_ref().unwrap();
        assert!(plan.path != gone && !plan.shown);
    }

    /// Yolo by itself would let whoever comes over the wire run anything.
    #[test_case(true, false, true ; "in_front_of_its_user")]
    #[test_case(true, true, false ; "on_a_wire_that_a_tui_serves")]
    #[test_case(false, true, false ; "on_a_wire")]
    #[test_case(false, false, false ; "in_a_script")]
    #[tokio::test]
    async fn only_the_host_of_a_tui_brings_rights_back(
        is_tui: bool,
        is_served: bool,
        comes_back: bool,
    ) {
        let rig = Rig::of_a_tui(is_tui, is_served);
        let session = rig.planned(RAN_ON);
        rig.resume(session.clone(), StartConfig::default()).await;
        let mut watch = rig.watch(&session, a_user()).await;

        let config = watch.view.config.clone().unwrap();
        assert_eq!(config.yolo, comes_back, "{RIGHTS_BY_WIRE}");
        rig.send(&watch, Command::ReadPermissionRules).await;
        watch.ready();
        let told = watch.view.permission_rules.clone().unwrap().rules;
        let has_own = told.iter().any(|rule| rule.layer == RuleLayer::Session);
        assert_eq!(has_own, comes_back, "{RIGHTS_BY_WIRE}");

        rig.prompt(&mut watch).await;
        rig.host.close(session.clone()).await.unwrap();
        let meta = rig.load(&session).meta;
        assert_eq!(meta.yolo, Some(true), "{RIGHTS_WIPED}");
        assert_eq!(meta.session_rules, [rule()], "{RIGHTS_WIPED}");
    }

    /// `maki -c`, with and without `--yolo`. That flag is for one run of maki, so it turns on
    /// what says nothing of it, leaves no mark there, and what the user set stays.
    #[test_case(false, None, false ; "no_flag_and_nothing_stored")]
    #[test_case(false, Some(true), true ; "no_flag_and_on")]
    #[test_case(false, Some(false), false ; "no_flag_and_off")]
    #[test_case(true, None, true ; "the_flag_and_nothing_stored")]
    #[test_case(true, Some(true), true ; "the_flag_and_on")]
    #[test_case(true, Some(false), false ; "the_flag_and_off")]
    #[tokio::test]
    async fn a_stored_yolo_counts_over_the_flag(flag: bool, stored: Option<bool>, is_on: bool) {
        let rig = Rig::with_flag(flag, true, false);
        let session = rig.with_yolo(stored);
        assert_eq!(
            rig.resumed_yolo(session, StartConfig::default()).await,
            (is_on, stored)
        );
    }

    /// `maki attach --yolo`, whose user says it for the session and not for the host.
    #[test_case(None ; "nothing_stored")]
    #[test_case(Some(true) ; "on")]
    #[test_case(Some(false) ; "off")]
    #[tokio::test]
    async fn a_yolo_asked_for_over_a_wire_leaves_the_stored_one(stored: Option<bool>) {
        let rig = Rig::with_flag(false, false, true);
        let session = rig.with_yolo(stored);
        let config = StartConfig {
            yolo: Some(true),
            ..StartConfig::default()
        };
        assert_eq!(rig.resumed_yolo(session, config).await, (true, stored));
    }

    /// As in a TUI, whose user may only look at it.
    #[test_case(QuestionMode::Ask, true ; "by_a_person")]
    #[test_case(QuestionMode::Excluded, false ; "by_a_script")]
    #[tokio::test]
    async fn continue_goes_on_with_the_session_opened_last(questions: QuestionMode, counts: bool) {
        let rig = Rig::new();
        let looked_at = rig.planned(RAN_ON);
        let written_last = rig.planned(RAN_ON);
        rig.open(OpenSession::Resume {
            id: looked_at.clone(),
            cwd: None,
            policy: Policy {
                questions,
                ..policy()
            },
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        })
        .await;
        rig.host.close(looked_at.clone()).await.unwrap();

        let cwd = rig.cwd.path().to_string_lossy();
        let latest = StoredSession::latest_id(&cwd, &rig.storage()).unwrap();
        let expected = if counts { looked_at } else { written_last };
        assert_eq!(latest.map(|id| id.to_string()), Some(expected.0));
    }

    /// A slow disk has yet to get it, while another maki on this host asks.
    #[tokio::test]
    async fn continue_goes_on_with_a_session_that_just_ran_for_the_first_time() {
        let rig = Rig::new();
        let session = rig
            .open(OpenSession::New {
                id: None,
                cwd: rig.cwd.path().to_path_buf(),
                policy: policy(),
                config: StartConfig::default(),
                mcp_servers: Vec::new(),
            })
            .await;
        let mut watch = rig.watch(&session, a_user()).await;
        rig.prompt(&mut watch).await;

        let last = rig.host.list(ListFilter {
            cwd: Some(rig.cwd.path().to_path_buf()),
            last_only: true,
            ..ListFilter::default()
        });
        let last: Vec<_> = last.await.unwrap().into_iter().map(|it| it.id).collect();
        assert_eq!(last, [session]);
    }

    /// `maki -r ID` in another folder. The next `-r` opens it there.
    #[tokio::test]
    async fn a_session_moves_to_the_folder_it_is_opened_in() {
        let rig = Rig::new();
        let session = rig.planned(RAN_ON);
        let elsewhere = rig.cwd.path().join(ELSEWHERE);
        fs::create_dir(&elsewhere).unwrap();
        rig.open(OpenSession::Resume {
            id: session.clone(),
            cwd: Some(elsewhere.clone()),
            policy: policy(),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        })
        .await;
        let mut watch = rig.watch(&session, a_user()).await;
        rig.prompt(&mut watch).await;
        rig.host.close(session.clone()).await.unwrap();
        assert_eq!(Path::new(&rig.load(&session).cwd), elsewhere);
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
        rig.prompt(&mut watch).await;
        rig.host.close(session.clone()).await.unwrap();

        let session = rig.resume(session, StartConfig::default()).await;
        let watch = rig.watch(&session, a_user()).await;
        assert_eq!(watch.view.config, before);
    }
}
