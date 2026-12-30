//! The permission rules one session tells its clients, once one of them asked,
//! and takes out for them. The list has the rules that count now, so to ask for it
//! changes none, whatever the files say by then.
//!
//! The files are read and written one job at a time apart from the driver, so a disk
//! that hangs holds up neither the session nor more than one thread for it. The ack
//! comes once the job is done, and later commands do not wait for it.

use std::collections::VecDeque;
use std::future::pending;
use std::sync::Arc;

use maki_agent::permissions::PermissionManager;
use maki_protocol::{
    ApiError, Command, CommandAck, CommandKey, PermissionRule, RuleEffect, RuleLayer, SessionEvent,
    SubscriptionId, feature,
};
use tokio::sync::{oneshot, watch};
use tokio::task::{JoinError, JoinHandle, spawn_blocking};

use super::acks::{Acks, key_reused};
use super::log::EventLog;
use super::{internal, unknown};
use crate::services::rules::{SavedRules, read_again, remove_own, told, unreadable};

type Reply = oneshot::Sender<Result<CommandAck, ApiError>>;

pub(super) struct Rules {
    session: Arc<PermissionManager>,
    saved: Arc<SavedRules>,
    /// Of the session's own rules.
    own: watch::Receiver<()>,
    /// Of the rules of any session of the process.
    all: watch::Receiver<()>,
    /// Whether a client wants to know. Nobody is told before.
    asked: bool,
    /// Why a file could not be read the last time.
    error: Option<String>,
    /// Oldest first. The first is the one that runs.
    jobs: VecDeque<Job>,
    running: Option<JoinHandle<Done>>,
}

struct Job {
    work: Work,
    /// `None` for a job the host gave itself.
    sent: Option<Sent>,
}

struct Sent {
    by: SubscriptionId,
    key: CommandKey,
    /// Of its command, see [`super::acks::digest`].
    digest: u64,
    /// More than one once the command was sent again.
    replies: Vec<Reply>,
}

/// What a disk has to be asked for.
#[derive(Clone)]
pub(super) enum Work {
    /// Nothing but what every job ends with, see [`unreadable`].
    List,
    Remove(Box<PermissionRule>),
    /// See [`SavedRules::enter`]. No command asks for it.
    ReadAgain,
}

/// How a job went, and why a file cannot be read after it.
pub(super) struct Done {
    outcome: Result<(), ApiError>,
    error: Option<String>,
}

pub(super) enum Heard {
    Own,
    All,
    Done(Result<Done, JoinError>),
}

impl Work {
    /// `None` for a command that needs no disk.
    pub(super) fn of(command: &Command) -> Result<Option<Self>, ApiError> {
        let rule = match command {
            Command::ReadPermissionRules => return Ok(Some(Self::List)),
            Command::RemovePermissionRule { rule } => rule,
            _ => return Ok(None),
        };
        match (&rule.layer, &rule.effect) {
            (RuleLayer::Unknown(raw), _) | (_, RuleEffect::Unknown(raw)) => {
                Err(unknown(Some(feature::REMOVE_PERMISSION_RULE), raw))
            }
            (RuleLayer::Session, _) => Ok(None),
            (RuleLayer::Project | RuleLayer::Global, _) => Ok(Some(Self::Remove(rule.clone()))),
        }
    }

    fn run(self, saved: &SavedRules, session: &PermissionManager) -> Result<(), ApiError> {
        match self {
            Self::List => Ok(()),
            Self::Remove(rule) => saved.remove(session, &rule),
            Self::ReadAgain => {
                read_again(session);
                Ok(())
            }
        }
    }
}

impl Rules {
    pub(super) fn new(session: Arc<PermissionManager>, saved: Arc<SavedRules>) -> Self {
        // A rule went as the session opened, which may still have it.
        let is_late = saved.enter(&session);
        let mut rules = Self {
            own: session.changes(),
            all: saved.changes(),
            session,
            saved,
            asked: false,
            error: None,
            jobs: VecDeque::new(),
            running: None,
        };
        if is_late {
            rules.push(Work::ReadAgain, None);
        }
        rules
    }

    /// `Some` for a key that waits here already. Its command does nothing again
    /// and gets the ack of the first, while any other is refused.
    pub(super) fn resend(&self, key: &CommandKey, digest: u64) -> Option<Result<(), ApiError>> {
        let mut waiting = self.jobs.iter().filter_map(|job| job.sent.as_ref());
        let first = waiting.find(|sent| sent.key == *key)?;
        Some(match first.digest == digest {
            true => Ok(()),
            false => Err(key_reused()),
        })
    }

    pub(super) fn start(
        &mut self,
        work: Work,
        (key, digest): (CommandKey, u64),
        by: SubscriptionId,
    ) {
        self.asked |= matches!(work, Work::List);
        let sent = Sent {
            by,
            key,
            digest,
            replies: Vec::new(),
        };
        self.push(work, Some(sent));
    }

    /// Answers `reply` with the ack of `key`, once there is one. Hands it back if
    /// no job has the key.
    pub(super) fn wait(&mut self, key: &CommandKey, reply: Reply) -> Option<Reply> {
        let mut waiting = self.jobs.iter_mut().filter_map(|job| job.sent.as_mut());
        match waiting.find(|sent| sent.key == *key) {
            Some(sent) => sent.replies.push(reply),
            None => return Some(reply),
        }
        None
    }

    /// Removes a rule of the session's own, which is on no disk.
    pub(super) fn remove_own(
        &self,
        rule: &PermissionRule,
        by: &SubscriptionId,
        log: &mut EventLog,
    ) -> Result<CommandAck, ApiError> {
        remove_own(&self.session, rule)?;
        self.tell(Some(by), log);
        Ok(CommandAck::Accepted)
    }

    pub(super) async fn heard(&mut self) -> Heard {
        let running = self.running.as_mut();
        let done = async {
            match running {
                Some(running) => running.await,
                None => pending().await,
            }
        };
        tokio::select! {
            done = done => Heard::Done(done),
            Ok(()) = self.own.changed() => Heard::Own,
            Ok(()) = self.all.changed() => Heard::All,
        }
    }

    pub(super) fn hear(&mut self, heard: Heard, log: &mut EventLog, acks: &mut Acks) {
        match heard {
            Heard::Own => {
                self.tell_change(log);
                // A rule that an answer saved is in the list of the other tabs too.
                self.saved.tell();
            }
            Heard::All => self.tell_change(log),
            Heard::Done(done) => self.finish(done, log, acks),
        }
    }

    /// What a removal changes is told as it is done, with who asked for it.
    fn tell_change(&self, log: &mut EventLog) {
        let first = self.jobs.front().map(|job| &job.work);
        if !matches!(first, Some(Work::Remove(_))) {
            self.tell(None, log);
        }
    }

    fn push(&mut self, work: Work, sent: Option<Sent>) {
        self.jobs.push_back(Job { work, sent });
        self.run_next();
    }

    fn run_next(&mut self) {
        if self.running.is_some() {
            return;
        }
        let Some(job) = self.jobs.front() else {
            return;
        };
        let work = job.work.clone();
        let (saved, session) = (Arc::clone(&self.saved), Arc::clone(&self.session));
        self.running = Some(spawn_blocking(move || Done {
            outcome: work.run(&saved, &session),
            error: unreadable(&session),
        }));
    }

    /// The ack follows the events (decision 15).
    fn finish(&mut self, done: Result<Done, JoinError>, log: &mut EventLog, acks: &mut Acks) {
        self.running = None;
        let sent = self.jobs.pop_front().and_then(|job| job.sent);
        let outcome = match done {
            Ok(Done { outcome, error }) => {
                self.error = error;
                outcome
            }
            Err(e) => Err(internal(&e)),
        };
        self.tell(sent.as_ref().map(|sent| &sent.by), log);
        if let Some(sent) = sent {
            let acked = outcome.map(|()| CommandAck::Accepted);
            if let Ok(ack) = &acked {
                acks.keep(sent.key, sent.digest, ack.clone());
            }
            for reply in sent.replies {
                let _ = reply.send(acked.clone());
            }
        }
        self.run_next();
    }

    /// Says nothing while the list is as it was told, or before somebody asked.
    fn tell(&self, by: Option<&SubscriptionId>, log: &mut EventLog) {
        if !self.asked {
            return;
        }
        let rules = told(&self.session, self.error.clone());
        if log.view.permission_rules.as_ref() != Some(&rules) {
            log.publish(None, by.cloned(), SessionEvent::PermissionRules(rules));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::slice::from_ref;

    use async_trait::async_trait;
    use futures::future::join;
    use futures::poll;
    use maki_agent::headless::{Connector, SessionSetup};
    use maki_agent::permissions::PermissionCheck;
    use maki_config::project::{TrustMode, resolve_noninteractive};
    use maki_config::{ModelPolicy, PROJECT_DIR, ProjectConfig, ToolKey, load_permissions};
    use maki_protocol::{
        Ask, AskAnswer, AskId, AskKinds, BackgroundMode, ClientInfo, ClientKind, ExcludedTools,
        OpenSession, PermissionAnswer, PermissionRules, Policy, PromptInput, QuestionMode,
        RejectCode, SessionApi, SessionId, StartConfig, Subscriber, ToolStatus,
    };
    use maki_providers::test_support::isolated_home;
    use maki_storage::{StateDir, paths};
    use serde_json::json;
    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;
    use crate::asks::tests::{hang_the_disk, with_one_disk_thread};
    use crate::host::{
        HostParams, LocalHost, SessionFactory, SetupRequest, mint, rejected, unsupported,
    };
    use crate::projection::is_open;
    use crate::services::rules::RULE_GONE;
    use crate::testing::{ScriptedProvider, ScriptedStack, Turn, Watch, guarded_call};

    const FILE: &str = "permissions.toml";
    const TOOL: &str = "guarded";
    /// What a guarded call asks for.
    const TARGET: &str = "notes.txt";
    const OTHER_TARGET: &str = "other.txt";
    /// One for each run a test starts at most.
    const CALLS: [&str; 4] = ["toolu_1", "toolu_2", "toolu_3", "toolu_4"];
    const REPLY: &str = "done";
    const CLIENT: &str = "rules-tests";
    const KEY: &str = "k-1";
    const NOT_TOML: &str = "[guarded\n";
    const LATER: &str = "later";
    const ALLOWED: &str = "the rule went, and its work still ran unasked";
    const TOO_EARLY: &str = "nobody asked for the rules";
    const CHANGED: &str = "to list the rules changed what counts";

    /// The scripted stack under the real permissions files, as every process loads
    /// them.
    struct Filed {
        stack: ScriptedStack,
        trusts: bool,
    }

    #[async_trait]
    impl SessionFactory for Filed {
        async fn setup(&self, request: SetupRequest) -> Result<SessionSetup, ApiError> {
            let project = project(&request.cwd, self.trusts);
            Ok(SessionSetup {
                permissions_config: load_permissions(&project),
                project_config: project,
                ..self.stack.setup(request).await?
            })
        }

        fn model_policy(&self) -> Arc<ModelPolicy> {
            self.stack.model_policy()
        }

        fn connector(&self) -> Option<Arc<dyn Connector>> {
            self.stack.connector()
        }
    }

    fn project(cwd: &Path, trusts: bool) -> ProjectConfig {
        match trusts {
            true => resolve_noninteractive(cwd, TrustMode::Session).project_config,
            false => ProjectConfig::discover(cwd),
        }
    }

    struct Rig {
        host: LocalHost,
        cwd: TempDir,
        _state: TempDir,
        _home: TempDir,
    }

    impl Rig {
        /// Each run makes one guarded call.
        fn new(trusts: bool) -> Self {
            let home = isolated_home();
            let (cwd, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
            let turns = CALLS.map(|call| [guarded_call(call), Turn::Text(REPLY)]);
            let factory = Filed {
                stack: ScriptedStack::new(ScriptedProvider::new(
                    turns.into_iter().flatten().collect(),
                )),
                trusts,
            };
            let storage = StateDir::from_path(state.path().to_path_buf());
            let mut params = HostParams::new(Arc::new(factory), storage);
            // As a process does that has no user of its own to tell.
            params.settings.tells_open_trust = true;
            Self {
                host: LocalHost::new(params),
                cwd,
                _state: state,
                _home: home,
            }
        }

        fn write(&self, layer: &RuleLayer, content: &str) -> PathBuf {
            let path = self.file(layer);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, content).unwrap();
            path
        }

        fn file(&self, layer: &RuleLayer) -> PathBuf {
            match layer {
                RuleLayer::Project => self.cwd.path().join(PROJECT_DIR).join(FILE),
                _ => paths::config_dir().unwrap().join(FILE),
            }
        }

        async fn open(&self) -> Watch {
            let open = OpenSession::New {
                id: None,
                cwd: self.cwd.path().to_path_buf(),
                policy: Policy {
                    background: BackgroundMode::Blocking,
                    questions: QuestionMode::Excluded,
                    tools: ExcludedTools::default(),
                },
                config: StartConfig::default(),
                mcp_servers: Vec::new(),
            };
            let session = self.host.open(open).await.unwrap().id;
            self.watch(&session).await
        }

        async fn watch(&self, session: &SessionId) -> Watch {
            let subscriber = Subscriber {
                asks: AskKinds {
                    permission: true,
                    ..AskKinds::default()
                },
                client: ClientInfo {
                    name: CLIENT.into(),
                    version: CLIENT.into(),
                    kind: ClientKind::Tui,
                },
            };
            Watch::attach(&self.host, session, subscriber).await
        }

        async fn send(&self, watch: &Watch, command: Command) -> Result<CommandAck, ApiError> {
            let sent = self.host.send(&watch.id, CommandKey(mint()), command);
            sent.await
        }

        /// The rules as the client has them once it holds the ack.
        async fn rules(&self, watch: &mut Watch) -> PermissionRules {
            let read = self.send(watch, Command::ReadPermissionRules).await;
            read.unwrap();
            told(watch).unwrap()
        }

        /// How the guarded call of a new run went: `None` when it asked, and then
        /// `answer` settles it.
        async fn calls(&self, watch: &mut Watch, answer: PermissionAnswer) -> Option<ToolStatus> {
            let input = PromptInput {
                text: REPLY.into(),
                images: Vec::new(),
            };
            self.send(watch, Command::Prompt { input }).await.unwrap();
            let settled = watch
                .find(|told| match &told.event {
                    SessionEvent::Ask {
                        id,
                        ask: Ask::Permission(_),
                    } => Some(Err(id.clone())),
                    SessionEvent::ToolCall { call } if !is_open(call) => {
                        Some(Ok(call.status.clone()))
                    }
                    _ => None,
                })
                .await;
            let asked: Result<ToolStatus, AskId> = settled;
            if let Err(ask) = &asked {
                let answer = Command::Answer {
                    ask: ask.clone(),
                    answer: AskAnswer::Permission { answer },
                };
                self.send(watch, answer).await.unwrap();
            }
            watch.run_ended().await;
            asked.ok()
        }
    }

    fn told(watch: &mut Watch) -> Option<PermissionRules> {
        watch.ready();
        watch.view.permission_rules.clone()
    }

    /// Waits until the client was told of just these.
    async fn lists(watch: &mut Watch, rules: &[PermissionRule]) {
        while told(watch).is_none_or(|told| told.rules != rules) {
            watch.find(|_| Some(())).await;
        }
    }

    fn rule(layer: RuleLayer, scope: &str, effect: RuleEffect) -> PermissionRule {
        PermissionRule {
            layer,
            tool: TOOL.into(),
            scope: Some(scope.into()),
            effect,
        }
    }

    fn remove(rule: &PermissionRule) -> Command {
        Command::RemovePermissionRule {
            rule: Box::new(rule.clone()),
        }
    }

    fn invalid() -> Result<CommandAck, ApiError> {
        Err(rejected(RejectCode::InvalidValue, RULE_GONE))
    }

    /// Two targets, so a removal has something to leave.
    fn saved(effect: &str) -> String {
        format!("# mine\n[{TOOL}]\n{effect} = [\"{TARGET}\", \"{OTHER_TARGET}\"]\n")
    }

    #[test_case(RuleLayer::Global ; "of_the_user")]
    #[test_case(RuleLayer::Project ; "of_the_project")]
    #[tokio::test]
    async fn a_rule_removed_in_one_session_asks_again_in_another(layer: RuleLayer) {
        let rig = Rig::new(true);
        let file = rig.write(&layer, &saved("allow"));
        let (mut first, mut second) = (rig.open().await, rig.open().await);
        let unasked = rig.calls(&mut second, PermissionAnswer::Deny).await;
        assert_eq!(unasked, Some(ToolStatus::Done));

        let allow = rule(layer.clone(), TARGET, RuleEffect::Allow);
        let kept = rule(layer, OTHER_TARGET, RuleEffect::Allow);
        assert_eq!(
            rig.rules(&mut first).await.rules,
            [allow.clone(), kept.clone()]
        );
        rig.send(&first, remove(&allow)).await.unwrap();

        assert_eq!(told(&mut first).unwrap().rules, [kept]);
        let asked = rig.calls(&mut second, PermissionAnswer::Deny).await;
        assert_eq!(asked, None, "{ALLOWED}");
        let left = fs::read_to_string(file).unwrap();
        assert!(!left.contains(TARGET), "{left}");
        assert!(
            left.contains(OTHER_TARGET) && left.contains("# mine"),
            "{left}"
        );
    }

    /// Nor is it left in there, or a session that opens later would bring it back.
    #[tokio::test]
    async fn an_always_answer_is_gone_from_its_session_too() {
        let rig = Rig::new(true);
        let mut first = rig.open().await;
        let always = PermissionAnswer::AllowAlwaysGlobal;
        assert_eq!(rig.calls(&mut first, always).await, None);
        let unasked = rig.calls(&mut first, PermissionAnswer::Deny).await;
        assert_eq!(unasked, Some(ToolStatus::Done));

        // It is the user's by now, for this session as for another one that opens.
        let allow = rule(RuleLayer::Global, TARGET, RuleEffect::Allow);
        assert_eq!(rig.rules(&mut first).await.rules, from_ref(&allow));
        let mut second = rig.open().await;
        assert_eq!(rig.rules(&mut second).await.rules, from_ref(&allow));
        rig.send(&second, remove(&allow)).await.unwrap();

        let asked = rig.calls(&mut first, PermissionAnswer::Deny).await;
        assert_eq!(asked, None, "{ALLOWED}");
        assert!(rig.rules(&mut first).await.rules.is_empty());
    }

    /// A rule that differs in one field is another rule.
    #[tokio::test]
    async fn a_deny_stops_denying_only_once_that_very_rule_went() {
        let rig = Rig::new(true);
        let deny = rule(RuleLayer::Global, TARGET, RuleEffect::Deny);
        let file = rig.write(&RuleLayer::Global, &saved("deny"));
        let mut watch = rig.open().await;
        let near = [
            PermissionRule {
                layer: RuleLayer::Project,
                ..deny.clone()
            },
            PermissionRule {
                layer: RuleLayer::Session,
                ..deny.clone()
            },
            PermissionRule {
                tool: TARGET.into(),
                ..deny.clone()
            },
            PermissionRule {
                scope: None,
                ..deny.clone()
            },
            PermissionRule {
                effect: RuleEffect::Allow,
                ..deny.clone()
            },
        ];
        for near in &near {
            assert_eq!(rig.send(&watch, remove(near)).await, invalid(), "{near:?}");
        }
        assert_eq!(fs::read_to_string(&file).unwrap(), saved("deny"));
        let denied = rig.calls(&mut watch, PermissionAnswer::AllowOnce).await;
        assert_eq!(denied, Some(ToolStatus::Error));

        rig.send(&watch, remove(&deny)).await.unwrap();

        let asked = rig.calls(&mut watch, PermissionAnswer::AllowOnce).await;
        assert_eq!(asked, None);
        assert!(fs::read_to_string(&file).unwrap().contains(OTHER_TARGET));
    }

    /// It was read once, as the session opened, for the denies that hold. What the
    /// project puts there later is neither read nor written.
    #[test_case("[guarded]\nallow = [\"notes.txt\"]\n" ; "that_allows")]
    #[test_case(NOT_TOML ; "that_is_broken")]
    #[tokio::test]
    async fn the_file_of_an_untrusted_project_is_left_alone(later: &str) {
        let rig = Rig::new(false);
        rig.write(&RuleLayer::Project, &saved("deny"));
        rig.write(&RuleLayer::Global, &saved("allow"));
        let mut watch = rig.open().await;
        let file = rig.write(&RuleLayer::Project, later);

        let listed = rig.rules(&mut watch).await;
        assert!(listed.project_read_only);
        assert_eq!(listed.error, None);
        let deny = rule(RuleLayer::Project, TARGET, RuleEffect::Deny);
        assert!(listed.rules.contains(&deny), "{listed:?}");
        let refused = rig.send(&watch, remove(&deny)).await;
        assert!(matches!(
            refused,
            Err(ApiError::Rejected {
                code: RejectCode::InvalidValue,
                ..
            })
        ));

        // Nor does the removal of another rule read it.
        let allow = rule(RuleLayer::Global, TARGET, RuleEffect::Allow);
        rig.send(&watch, remove(&allow)).await.unwrap();
        let denied = rig.calls(&mut watch, PermissionAnswer::AllowOnce).await;
        assert_eq!(denied, Some(ToolStatus::Error));
        assert_eq!(fs::read_to_string(file).unwrap(), later);
    }

    #[tokio::test]
    async fn a_broken_file_is_named_and_left_alone() {
        let rig = Rig::new(true);
        let mut watch = rig.open().await;
        let session = PermissionAnswer::AllowSession;
        assert_eq!(rig.calls(&mut watch, session).await, None);
        rig.write(&RuleLayer::Project, &saved("deny"));
        let file = rig.write(&RuleLayer::Global, NOT_TOML);

        let listed = rig.rules(&mut watch).await;
        let own = rule(RuleLayer::Session, TARGET, RuleEffect::Allow);
        assert_eq!(listed.rules, [own]);
        assert!(listed.error.unwrap().contains(FILE));

        for layer in [RuleLayer::Global, RuleLayer::Project] {
            let refused = rig
                .send(&watch, remove(&rule(layer, TARGET, RuleEffect::Deny)))
                .await;
            assert!(matches!(
                refused,
                Err(ApiError::Rejected {
                    code: RejectCode::InvalidValue,
                    ..
                })
            ));
        }
        assert_eq!(fs::read_to_string(file).unwrap(), NOT_TOML);
        let project = fs::read_to_string(rig.file(&RuleLayer::Project)).unwrap();
        assert_eq!(project, saved("deny"));
    }

    /// Whoever wrote a deny in there thinks that it holds.
    #[test_case(RuleLayer::Global, NOT_TOML ; "that_is_broken")]
    #[test_case(RuleLayer::Project, "[guarded]\ndenny = [\"notes.txt\"]\n" ; "with_a_typo")]
    #[tokio::test]
    async fn a_file_that_does_not_count_is_told_to_the_first_user(layer: RuleLayer, content: &str) {
        let rig = Rig::new(true);
        rig.write(&layer, content);
        let mut first = rig.open().await;
        let session = rig.host.subscription(&first.id).unwrap();
        let mut next = rig.watch(&session).await;

        let notices = [&mut first, &mut next].map(|watch| {
            watch.ready();
            let notices = watch.seen.iter().filter(
                |told| matches!(&told.event, SessionEvent::Notice { text } if text.contains(FILE)),
            );
            notices.count()
        });
        assert_eq!(notices, [1, 0]);
        let listed = rig.rules(&mut next).await;
        assert!(listed.error.unwrap().contains(FILE));
    }

    #[test_case(RuleLayer::Unknown(json!(LATER)), RuleEffect::Deny ; "layer")]
    #[test_case(RuleLayer::Session, RuleEffect::Unknown(json!(LATER)) ; "effect")]
    #[tokio::test]
    async fn what_the_host_cannot_name_is_unsupported(layer: RuleLayer, effect: RuleEffect) {
        let rig = Rig::new(true);
        let watch = rig.open().await;
        let refused = rig.send(&watch, remove(&rule(layer, TARGET, effect))).await;
        let feature = feature::unknown(Some(feature::REMOVE_PERMISSION_RULE), &json!(LATER));
        assert_eq!(refused, Err(unsupported(&feature)));
    }

    /// A resend is no second removal.
    #[test_case(RuleLayer::Global ; "of_a_saved_rule")]
    #[test_case(RuleLayer::Session ; "of_a_rule_of_the_session")]
    #[tokio::test]
    async fn the_second_removal_finds_nothing(layer: RuleLayer) {
        let rig = Rig::new(true);
        let is_saved = layer == RuleLayer::Global;
        if is_saved {
            rig.write(&layer, &saved("allow"));
        }
        let mut watch = rig.open().await;
        if !is_saved {
            let session = PermissionAnswer::AllowSession;
            assert_eq!(rig.calls(&mut watch, session).await, None);
        }
        let allow = remove(&rule(layer, TARGET, RuleEffect::Allow));

        let same = || {
            rig.host
                .send(&watch.id, CommandKey(KEY.into()), allow.clone())
        };
        let (first, together) = join(same(), same()).await;
        assert_eq!(first, Ok(CommandAck::Accepted));
        assert_eq!(together, Ok(CommandAck::Accepted));
        assert_eq!(same().await, Ok(CommandAck::Accepted));
        assert_eq!(rig.send(&watch, allow).await, invalid());

        let asked = rig.calls(&mut watch, PermissionAnswer::Deny).await;
        assert_eq!(asked, None, "{ALLOWED}");
    }

    #[tokio::test]
    async fn rules_are_told_once_somebody_asked_in_the_session() {
        let rig = Rig::new(true);
        rig.write(&RuleLayer::Global, &saved("allow"));
        let (mut first, mut second) = (rig.open().await, rig.open().await);
        rig.rules(&mut second).await;
        let allow = rule(RuleLayer::Global, TARGET, RuleEffect::Allow);
        let kept = rule(RuleLayer::Global, OTHER_TARGET, RuleEffect::Allow);

        rig.send(&first, remove(&allow)).await.unwrap();
        assert_eq!(told(&mut first), None, "{TOO_EARLY}");
        lists(&mut second, from_ref(&kept)).await;

        rig.rules(&mut first).await;
        let last = first.seen.len();
        rig.rules(&mut first).await;
        assert_eq!(first.seen.len(), last, "the list was as it had been told");
        let own = PermissionAnswer::AllowSession;
        assert_eq!(rig.calls(&mut first, own).await, None);
        let own = rule(RuleLayer::Session, TARGET, RuleEffect::Allow);
        lists(&mut first, &[own, kept]).await;
    }

    #[tokio::test]
    async fn a_late_client_has_the_list_and_who_removed_a_rule() {
        let rig = Rig::new(true);
        rig.write(&RuleLayer::Global, &saved("allow"));
        let open = rig.open().await;
        let session = rig.host.subscription(&open.id).unwrap();
        let mut watch = rig.watch(&session).await;
        rig.rules(&mut watch).await;
        let allow = rule(RuleLayer::Global, TARGET, RuleEffect::Allow);
        rig.send(&open, remove(&allow)).await.unwrap();

        watch.ready();
        let last = watch.seen.last().unwrap();
        assert!(matches!(last.event, SessionEvent::PermissionRules(_)));
        assert_eq!(last.by.as_ref(), Some(&open.id));
        let late = rig.watch(&session).await;
        assert_eq!(late.view.permission_rules, watch.view.permission_rules);
    }

    /// The disk holds up only the ack of the read.
    #[test]
    fn a_disk_that_hangs_holds_up_no_other_command() {
        with_one_disk_thread(async {
            let rig = Rig::new(true);
            let mut watch = rig.open().await;
            let release = hang_the_disk().await;
            let key = CommandKey(KEY.into());
            let read = rig.host.send(&watch.id, key, Command::ReadPermissionRules);
            let mut read = Box::pin(read);
            assert!(poll!(&mut read).is_pending());

            let title = Command::SetTitle {
                title: CLIENT.into(),
            };
            rig.send(&watch, title).await.unwrap();
            assert!(poll!(&mut read).is_pending());

            drop(release);
            assert_eq!(read.await, Ok(CommandAck::Accepted));
            assert!(told(&mut watch).is_some());
        });
    }

    /// Somebody else wrote to the file since the session opened. Until it opens again
    /// it goes by the rules it opened with, and lists just those.
    #[test_case(true ; "and_took_the_rule_out")]
    #[test_case(false ; "and_put_it_in")]
    #[tokio::test]
    async fn what_is_listed_is_what_holds(holds: bool) {
        let rig = Rig::new(true);
        let (with, without) = (saved("allow"), String::new());
        let (opened_with, later) = match holds {
            true => (with, without),
            false => (without, with),
        };
        rig.write(&RuleLayer::Global, &opened_with);
        let mut watch = rig.open().await;
        rig.write(&RuleLayer::Global, &later);

        let allow = rule(RuleLayer::Global, TARGET, RuleEffect::Allow);
        let listed = rig.rules(&mut watch).await.rules;
        assert_eq!(listed.contains(&allow), holds, "{CHANGED}");

        let unasked = rig.calls(&mut watch, PermissionAnswer::Deny).await;
        assert_eq!(unasked.is_some(), holds, "{CHANGED}");
    }

    /// It read its files, then a rule went, and only then the host knew of it.
    #[tokio::test]
    async fn a_session_that_opens_as_a_rule_goes_loses_it_too() {
        let _home = isolated_home();
        let cwd = TempDir::new().unwrap();
        let path = paths::config_dir().unwrap().join(FILE);
        fs::write(path, saved("allow")).unwrap();
        let session = || {
            let project = project(cwd.path(), true);
            let config = load_permissions(&project);
            let cwd = cwd.path().to_path_buf();
            Arc::new(PermissionManager::new(config, cwd, project, Arc::default()))
        };
        let (open, opening) = (session(), session());
        let saved = Arc::new(SavedRules::default());
        saved.enter(&open);
        let allow = rule(RuleLayer::Global, TARGET, RuleEffect::Allow);
        saved.remove(&open, &allow).unwrap();

        let mut rules = Rules::new(Arc::clone(&opening), saved);
        while !matches!(rules.heard().await, Heard::Done(_)) {}

        let check = opening.check(&ToolKey::native(TOOL), TARGET, None);
        assert!(matches!(check, PermissionCheck::NeedsPrompt { .. }));
    }
}
