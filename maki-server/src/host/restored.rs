//! What waited as a host went, on the next one.

use std::future::pending;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use maki_agent::agent::{AgentCall, AgentHook, AgentSlot};
use maki_agent::session::{StoredSession, store_new};
use maki_agent::tools::ToolRegistry;
use maki_agent::tools::hook::Verdict;
use maki_agent::tools::registry::BoxFuture;
use maki_protocol::{
    ApiError, AskKinds, BackgroundMode, ClientInfo, ClientKind, Command, CommandAck, CommandKey,
    ExcludedTools, LogEpoch, OpenSession, Policy, PromptInput, QuestionMode, ResumePoint, Seq,
    SessionApi, SessionEvent, SessionId, SessionView, StartConfig, SubscribeRequest, Subscriber,
    Subscription, SubscriptionId,
};
use maki_providers::Message;
use maki_storage::StateDir;
use serde_json::Value;
use tempfile::TempDir;
use test_case::test_case;
use tokio::time::timeout;

use super::{HostParams, HostSettings, LocalHost};
use crate::testing::{ScriptedProvider, ScriptedStack, Turn, local_host};

const MODEL: &str = "scripted/model";
const CLIENT: &str = "restored-tests";
const SAID: &str = "fix the login bug";
const ANSWER: &str = "Fixed.";
const PARTIAL: &str = "Fixi";
const DRAFT: &str = "half a thought";
const FIRST: &str = "now the tests";
const SECOND: &str = "and the docs";
const LAST_EPOCH: &str = "an epoch of the last host";
const LAST_SUBSCRIPTION: &str = "a subscription there";
const HANG_GUARD: Duration = Duration::from_secs(10);
const NEVER_CAME: &str = "the event the test waits for never came";
const STILL_THERE: &str = "a prompt that runs must not stand in the box too";
const LOST: &str = "a prompt that waited must not be lost";
const UNTOUCHED: &str = "a look at a session must not change its file";

struct Rig {
    host: LocalHost,
    provider: ScriptedProvider,
    /// The folder of the host.
    folder: TempDir,
    state: TempDir,
}

/// A client and what it was told.
struct Tab {
    subscription: Subscription,
    view: SessionView,
    sent: usize,
}

fn storage(state: &TempDir) -> StateDir {
    StateDir::from_path(state.path().to_path_buf())
}

fn settings_of(folder: &TempDir) -> HostSettings {
    HostSettings {
        folder: Some(folder.path().canonicalize().unwrap()),
        ..HostSettings::default()
    }
}

fn host_of(folder: &TempDir, state: &TempDir, provider: &ScriptedProvider) -> LocalHost {
    local_host(provider.clone(), storage(state), settings_of(folder))
}

/// A plugin that looks at each prompt for good.
struct Undecided;

impl AgentHook for Undecided {
    fn wraps(&self, slot: AgentSlot) -> bool {
        slot == AgentSlot::UserMessage
    }

    fn answer_grace(&self) -> Duration {
        HANG_GUARD
    }

    fn run<'a>(
        &'a self,
        _slot: AgentSlot,
        _value: Value,
        _call: &'a AgentCall<'a>,
        _deadline: Instant,
    ) -> BoxFuture<'a, Verdict> {
        Box::pin(pending())
    }
}

impl Rig {
    fn new(script: Vec<Turn>) -> Self {
        let [folder, state] = [(); 2].map(|()| TempDir::new().unwrap());
        let provider = ScriptedProvider::new(script);
        Self {
            host: host_of(&folder, &state, &provider),
            provider,
            folder,
            state,
        }
    }

    /// A session the last host left with these in its file.
    fn left(&self, draft: Option<&str>, queued: &[&str]) -> SessionId {
        let cwd = self.folder.path().canonicalize().unwrap();
        let mut session = StoredSession::new(MODEL, &cwd.to_string_lossy());
        session.replace_messages(vec![Message::user(SAID.into())]);
        session.meta.input_draft = draft.map(str::to_owned);
        session.meta.queued_messages = queued.iter().map(|it| (*it).to_owned()).collect();
        let id = store_new(session, &storage(&self.state)).unwrap();
        SessionId(id.to_string())
    }

    async fn open(&self) -> SessionId {
        let new = OpenSession::New {
            id: None,
            cwd: self.folder.path().to_path_buf(),
            policy: policy(),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        self.host.open(new).await.unwrap().id
    }

    async fn resume(&self, id: &SessionId) {
        let resume = OpenSession::Resume {
            id: id.clone(),
            cwd: None,
            policy: policy(),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        self.host.open(resume).await.unwrap();
    }

    /// One that was on the session before this host had it if it `returns`.
    async fn attach(&self, session: &SessionId, returns: bool) -> Tab {
        let resume = returns.then(|| ResumePoint {
            epoch: LogEpoch(LAST_EPOCH.into()),
            seq: Seq(1),
        });
        let request = SubscribeRequest {
            session: session.clone(),
            subscriber: Subscriber {
                asks: AskKinds::default(),
                client: ClientInfo {
                    name: CLIENT.into(),
                    version: CLIENT.into(),
                    kind: ClientKind::Tui,
                },
            },
            resume,
            rebind: returns.then(|| SubscriptionId(LAST_SUBSCRIPTION.into())),
        };
        let mut tab = Tab {
            subscription: self.host.subscribe(request).await.unwrap(),
            view: SessionView::default(),
            sent: 0,
        };
        tab.hear(|event| matches!(event, SessionEvent::ReplayComplete))
            .await;
        tab
    }

    async fn send(&self, tab: &mut Tab, command: Command) -> Result<CommandAck, ApiError> {
        tab.sent += 1;
        let key = CommandKey(format!("{}-{}", tab.subscription.id, tab.sent));
        self.host.send(&tab.subscription.id, key, command).await
    }

    async fn prompts(&self, tab: &mut Tab, text: &str) {
        let input = PromptInput {
            text: text.into(),
            images: Vec::new(),
        };
        self.send(tab, Command::Prompt { input }).await.unwrap();
    }

    async fn drafts(&self, tab: &mut Tab, text: &str) -> String {
        let draft = Command::SetDraft {
            text: text.into(),
            writers: None,
        };
        self.send(tab, draft).await.unwrap();
        tab.hear(|event| matches!(event, SessionEvent::Draft { .. }))
            .await;
        tab.view.draft.clone()
    }

    fn stored(&self, session: &SessionId) -> StoredSession {
        let id = session.0.parse().unwrap();
        StoredSession::read_only(id, &storage(&self.state)).expect(LOST)
    }
}

impl Tab {
    async fn hear(&mut self, is_last: impl Fn(&SessionEvent) -> bool) {
        let read = async {
            loop {
                let told = self.subscription.events.next().await.expect(NEVER_CAME);
                self.view.apply(&told);
                if is_last(&told.event) {
                    return;
                }
            }
        };
        timeout(HANG_GUARD, read).await.expect(NEVER_CAME);
    }
}

fn policy() -> Policy {
    Policy {
        background: BackgroundMode::Blocking,
        questions: QuestionMode::Excluded,
        tools: ExcludedTools::default(),
    }
}

fn boxed(texts: &[&str]) -> String {
    texts.iter().map(|text| format!("{text}\n\n")).collect()
}

/// As with `maki serve stop`, and nobody there who could send it again.
#[tokio::test]
async fn a_prompt_that_waits_survives_a_stopped_host() {
    let mut rig = Rig::new(vec![Turn::Stall(PARTIAL)]);
    let session = rig.open().await;
    let mut tab = rig.attach(&session, false).await;
    rig.prompts(&mut tab, SAID).await;
    tab.hear(|event| matches!(event, SessionEvent::MessageChunk { .. }))
        .await;
    rig.prompts(&mut tab, FIRST).await;
    rig.drafts(&mut tab, DRAFT).await;
    rig.host.close(session.clone()).await.unwrap();
    let stored = rig.stored(&session);
    assert_eq!(stored.meta.queued_messages, [FIRST], "{LOST}");
    assert_eq!(stored.meta.input_draft.as_deref(), Some(DRAFT));

    let asked = rig.provider.requests();
    rig.host = host_of(&rig.folder, &rig.state, &rig.provider);
    rig.resume(&session).await;
    let tab = rig.attach(&session, false).await;
    assert_eq!(tab.view.draft, boxed(&[DRAFT, FIRST]), "{LOST}");
    assert!(tab.view.queue.is_empty() && tab.view.root.runs.is_empty());
    rig.host.close(session.clone()).await.unwrap();
    assert_eq!(rig.provider.requests(), asked);
    let queued = rig.stored(&session).meta.queued_messages;
    assert_eq!(queued, [FIRST], "{UNTOUCHED}");
}

/// Its run has the prompt and no client was told of a message yet. The tab that sent it is
/// still there, so only the host knows that it never ran.
#[tokio::test]
async fn a_prompt_whose_run_another_client_cuts_with_the_session_stays_queued() {
    let mut rig = Rig::new(Vec::new());
    let registry = Arc::new(ToolRegistry::new());
    registry.set_agent_hook(Undecided);
    let stack = ScriptedStack::with_registry(rig.provider.clone(), registry);
    rig.host = LocalHost::new(HostParams {
        settings: settings_of(&rig.folder),
        ..HostParams::new(Arc::new(stack), storage(&rig.state))
    });
    let session = rig.left(None, &[]);
    rig.resume(&session).await;
    let mut tab = rig.attach(&session, false).await;
    rig.prompts(&mut tab, FIRST).await;
    tab.hear(|event| matches!(event, SessionEvent::RunStarted { .. }))
        .await;

    rig.host.close(session.clone()).await.unwrap();

    let queued = rig.stored(&session).meta.queued_messages;
    assert_eq!(queued, [FIRST], "{LOST}");
}

/// Two tabs had one waiting each, and only one of them comes back. Its box takes the
/// place of the stored one and of nothing else, until somebody who sees all of it says
/// what is left.
#[tokio::test]
async fn a_prompt_sent_again_leaves_the_draft() {
    let rig = Rig::new(vec![Turn::Text(ANSWER)]);
    let session = rig.left(Some(DRAFT), &[FIRST, SECOND]);
    rig.resume(&session).await;
    let mut tab = rig.attach(&session, true).await;
    assert_eq!(tab.view.draft, boxed(&[DRAFT, FIRST, SECOND]));

    rig.prompts(&mut tab, FIRST).await;
    tab.hear(|event| matches!(event, SessionEvent::RunEnded { .. }))
        .await;
    assert_eq!(tab.view.draft, boxed(&[DRAFT, SECOND]), "{STILL_THERE}");
    let drafted = rig.drafts(&mut tab, SAID).await;
    assert_eq!(drafted, boxed(&[SAID, SECOND]), "{LOST}");

    let mut other = rig.attach(&session, false).await;
    assert_eq!(rig.drafts(&mut other, "").await, "");
    rig.host.close(session.clone()).await.unwrap();
    let meta = rig.stored(&session).meta;
    assert_eq!((meta.input_draft, meta.queued_messages), (None, vec![]));
}

/// The tab that comes back never heard of what another client had waiting. The file keeps that
/// apart, so it outlives the next restart too.
#[tokio::test]
async fn what_nobody_sent_again_outlives_another_restart() {
    let mut rig = Rig::new(Vec::new());
    let session = rig.left(Some(DRAFT), &[FIRST]);
    for draft in [SAID, SECOND] {
        rig.resume(&session).await;
        let mut tab = rig.attach(&session, true).await;
        assert_eq!(rig.drafts(&mut tab, draft).await, boxed(&[draft, FIRST]));
        rig.host.close(session.clone()).await.unwrap();
        let meta = rig.stored(&session).meta;
        assert_eq!(meta.input_draft.as_deref(), Some(draft));
        assert_eq!(meta.queued_messages, [FIRST], "{LOST}");
        rig.host = host_of(&rig.folder, &rig.state, &rig.provider);
    }
}

/// A tab that opened on one host and typed nothing before the next one says all it was told.
#[tokio::test]
async fn a_box_said_as_it_was_told_doubles_nothing() {
    let rig = Rig::new(Vec::new());
    let session = rig.left(Some(DRAFT), &[FIRST]);
    rig.resume(&session).await;
    let mut tab = rig.attach(&session, true).await;
    let whole = boxed(&[DRAFT, FIRST]);
    assert_eq!(rig.drafts(&mut tab, &whole).await, whole);
}

/// He typed the same words again. That is no prompt from before.
#[tokio::test]
async fn a_prompt_of_a_client_that_just_came_changes_no_draft() {
    let rig = Rig::new(vec![Turn::Text(ANSWER)]);
    let session = rig.left(None, &[FIRST]);
    rig.resume(&session).await;
    let mut tab = rig.attach(&session, false).await;
    rig.prompts(&mut tab, FIRST).await;
    tab.hear(|event| matches!(event, SessionEvent::RunEnded { .. }))
        .await;
    assert_eq!(tab.view.draft, boxed(&[FIRST]));
}

#[test_case(false ; "of_a_stored_session")]
#[test_case(true ; "of_a_live_one")]
#[tokio::test]
async fn a_fork_leaves_the_draft_to_its_source(is_live: bool) {
    let rig = Rig::new(Vec::new());
    let source = rig.left(Some(DRAFT), &[FIRST]);
    if is_live {
        rig.resume(&source).await;
    }
    let fork = OpenSession::Fork {
        source,
        id: None,
        cwd: None,
        at: None,
        policy: policy(),
        config: StartConfig::default(),
        mcp_servers: Vec::new(),
    };
    let fork = rig.host.open(fork).await.unwrap().id;
    assert_eq!(rig.attach(&fork, false).await.view.draft, "");
}

/// Else a kill in the first run takes all of the session.
#[tokio::test]
async fn a_session_of_a_folder_has_a_file_before_its_first_answer() {
    let rig = Rig::new(vec![Turn::Stall(PARTIAL)]);
    let session = rig.open().await;
    let mut tab = rig.attach(&session, false).await;
    rig.prompts(&mut tab, SAID).await;
    tab.hear(|event| matches!(event, SessionEvent::MessageChunk { .. }))
        .await;
    rig.host.writer().flush().await;
    assert_eq!(rig.stored(&session).messages().len(), 1);
    rig.host.close(session).await.unwrap();
}
