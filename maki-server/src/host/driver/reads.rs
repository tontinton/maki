//! Asks whose file is still read. The session goes on meanwhile, and whatever
//! settles such an ask leaves nothing for a client to hear.

use std::borrow::Cow;
use std::iter;
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::Duration;

use futures::future::join;
use maki_agent::tools::{
    BoxFuture, DescriptionContext, ExecFuture, HeaderFuture, HeaderResult, ParseError,
    PermissionScopes, Tool, ToolContext, ToolExecResult, ToolInvocation, ToolRegistry, ToolSource,
};
use maki_agent::{AgentEvent, Envelope, SubagentInfo, ToolOutput, ToolStartEvent};
use maki_config::{ToolKey, UnattendedAsks};
use maki_protocol::{
    Ask, AskAnswer, AskId, AskKinds, AskResolver, Attendance, BackgroundMode, CancelTarget,
    ClientInfo, ClientKind, Command, CommandKey, ExcludedTools, OpenSession, PermissionAnswer,
    PermissionAsk, Policy, PromptInput, QuestionMode, Sequenced, SessionApi, SessionEvent,
    SessionId, StartConfig, Subscriber, SubscriptionId,
};
use maki_storage::StateDir;
use serde_json::{Value, json};
use tempfile::TempDir;
use test_case::test_case;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::{advance, sleep};

use crate::asks::tests::{hang_the_disk, with_one_disk_thread};
use crate::asks::{DISK_LIMIT, UNREAD_FILE};
use crate::host::{HostParams, HostSettings, LocalHost, mint};
use crate::testing::{ScriptedProvider, ScriptedStack, Turn, Watch};

const CLIENT: &str = "reads-tests";
const PROMPT: &str = "go";
const REPLY: &str = "done";
const TITLE: &str = "meanwhile";
const CALL: &str = "toolu_write";
const FILE_CALL: &str = "toolu_child_write";
const BARE_CALL: &str = "toolu_child_bash";
const WRITE_TOOL: &str = "write";
const BARE_TOOL: &str = "bash";
const PATH_FIELD: &str = "path";
const RELAYS_FIELD: &str = "relays";
const FILE: &str = "notes.txt";
const DENY_AFTER: Duration = Duration::from_secs(60);
const MARGIN: Duration = Duration::from_secs(1);
/// The paused clock stands still while a file is read, so past this every read is
/// over and heard.
const A_WHILE: Duration = Duration::from_millis(1);
const HEARD: &str = "a client heard of an ask that was settled before it was raised";
const RAISED_EARLY: &str = "the ask was raised before its file was read";
const DENIED_EARLY: &str = "the wait for an answer started before anybody heard of the ask";

/// Hangs the disk right before it asks. With `relays` it asks for a subagent, once
/// about a file, once about none and once to sign in.
struct Write {
    hung: UnboundedSender<Sender<()>>,
}

struct WriteCall {
    hung: UnboundedSender<Sender<()>>,
    relays: bool,
}

impl Tool for Write {
    fn name(&self) -> &str {
        WRITE_TOOL
    }

    fn description(&self, _ctx: &DescriptionContext) -> Cow<'_, str> {
        WRITE_TOOL.into()
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                PATH_FIELD: { "type": "string" },
                RELAYS_FIELD: { "type": "boolean" },
            },
        })
    }

    fn parse(&self, input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
        Ok(Box::new(WriteCall {
            hung: self.hung.clone(),
            relays: input[RELAYS_FIELD].as_bool().unwrap_or_default(),
        }))
    }
}

impl WriteCall {
    async fn hang(&self) {
        let release = hang_the_disk().await;
        self.hung.send(release).unwrap();
    }
}

impl ToolInvocation for WriteCall {
    fn start_header(&self) -> HeaderFuture {
        HeaderFuture::Ready(HeaderResult::plain(WRITE_TOOL.into()))
    }

    fn permission_scopes(&self) -> BoxFuture<'_, Option<PermissionScopes>> {
        Box::pin(async move {
            if self.relays {
                return None;
            }
            self.hang().await;
            Some(PermissionScopes::force_prompt(FILE.into()))
        })
    }

    fn execute<'a>(self: Box<Self>, ctx: &'a ToolContext) -> ExecFuture<'a> {
        Box::pin(async move {
            if self.relays {
                self.hang().await;
                let _answers = relay(ctx);
                ctx.cancel.cancelled().await;
            }
            ToolExecResult::from(Ok(ToolOutput::Plain(REPLY.into())))
        })
    }
}

/// Where the answers go, which the asks last no longer than.
fn relay(ctx: &ToolContext) -> UnboundedReceiver<String> {
    let (answer_tx, answers) = unbounded_channel();
    let subagent = SubagentInfo {
        parent_tool_use_id: CALL.into(),
        name: CLIENT.into(),
        prompt: None,
        model: None,
        opts: None,
        answer_tx: Some(answer_tx),
        control: Arc::default(),
        parent_call: None,
        plugin: None,
    };
    let start = AgentEvent::ToolStart(Box::new(ToolStartEvent {
        id: FILE_CALL.into(),
        tool: Arc::from(WRITE_TOOL),
        summary: String::new(),
        render_header: None,
        annotation: None,
        input: None,
        raw_input: Some(json!({ PATH_FIELD: FILE })),
        compact_header: None,
    }));
    let asks = [(FILE_CALL, WRITE_TOOL), (BARE_CALL, BARE_TOOL)];
    let asks = asks.map(|(id, tool)| AgentEvent::PermissionRequest {
        id: id.into(),
        tool: ToolKey::native(tool),
        scopes: Vec::new(),
        reason: None,
    });
    let events = iter::once(start).chain(asks);
    for event in events.chain([AgentEvent::AuthRequired]) {
        let envelope = Envelope {
            event,
            subagent: Some(subagent.clone()),
            run_id: ctx.event_tx.run_id(),
        };
        ctx.event_tx.send_envelope(envelope).unwrap();
    }
    answers
}

struct Rig {
    host: LocalHost,
    session: SessionId,
    watch: Watch,
    hung: UnboundedReceiver<Sender<()>>,
    _cwd: TempDir,
    _state: TempDir,
}

impl Rig {
    async fn new(input: Value, unattended_asks: UnattendedAsks) -> Self {
        let (hangs, hung) = unbounded_channel();
        let registry = ToolRegistry::new();
        let source = ToolSource {
            plugin: Arc::from(CLIENT),
        };
        registry
            .register(Arc::new(Write { hung: hangs }), source)
            .unwrap();
        let turns = vec![Turn::tool(CALL, WRITE_TOOL, input), Turn::Text(REPLY)];
        let provider = ScriptedProvider::new(turns);
        let stack = ScriptedStack::with_registry(provider, Arc::new(registry));
        let state = TempDir::new().unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let host = LocalHost::new(HostParams {
            settings: HostSettings {
                unattended_asks,
                ..HostSettings::default()
            },
            ..HostParams::new(Arc::new(stack), storage)
        });
        let cwd = TempDir::new().unwrap();
        let open = OpenSession::New {
            id: None,
            cwd: cwd.path().to_path_buf(),
            policy: Policy {
                background: BackgroundMode::Blocking,
                questions: QuestionMode::Excluded,
                tools: ExcludedTools::default(),
            },
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        let session = host.open(open).await.unwrap().id;
        let watch = attach(&host, &session, Attendance::Interactive).await;
        Self {
            host,
            session,
            watch,
            hung,
            _cwd: cwd,
            _state: state,
        }
    }

    async fn send(&self, by: &SubscriptionId, command: Command) {
        let sent = self.host.send(by, CommandKey(mint()), command);
        sent.await.unwrap();
    }

    async fn rename(&self, by: &SubscriptionId) {
        let title = TITLE.into();
        self.send(by, Command::SetTitle { title }).await;
    }

    /// The call asked, and its file is on a disk that hangs until the sender drops.
    /// The driver takes a command nevertheless, which comes after the ask.
    async fn reading(&mut self) -> Sender<()> {
        let input = PromptInput {
            text: PROMPT.into(),
            images: Vec::new(),
        };
        self.send(&self.watch.id, Command::Prompt { input }).await;
        let hung = self.hung.recv().await.unwrap();
        self.rename(&self.watch.id).await;
        hung
    }
}

async fn attach(host: &LocalHost, session: &SessionId, attendance: Attendance) -> Watch {
    let subscriber = Subscriber {
        attendance,
        asks: AskKinds {
            permission: true,
            auth: true,
            ..AskKinds::default()
        },
        client: ClientInfo {
            name: CLIENT.into(),
            version: CLIENT.into(),
            kind: ClientKind::Tui,
        },
    };
    Watch::attach(host, session, subscriber).await
}

fn raised(told: &Sequenced) -> Option<(AskId, Box<PermissionAsk>)> {
    match &told.event {
        SessionEvent::Ask {
            id,
            ask: Ask::Permission(asked),
        } => Some((id.clone(), asked.clone())),
        _ => None,
    }
}

fn asks_to_sign_in(told: &Sequenced) -> Option<()> {
    let SessionEvent::Ask { ask, .. } = &told.event else {
        return None;
    };
    matches!(ask, Ask::Auth { .. }).then_some(())
}

fn resolved(told: &Sequenced) -> Option<(AskId, AskResolver)> {
    match &told.event {
        SessionEvent::AskResolved { id, resolver } => Some((id.clone(), resolver.clone())),
        _ => None,
    }
}

#[test]
fn an_ask_whose_disk_never_answers_holds_up_no_session() {
    with_one_disk_thread(async {
        let input = json!({ PATH_FIELD: FILE });
        let mut rig = Rig::new(input, UnattendedAsks::Wait).await;
        let hung = rig.reading().await;
        rig.watch.ready();
        assert_eq!(rig.watch.view.title.as_deref(), Some(TITLE));
        assert!(rig.watch.view.asks.is_empty(), "{RAISED_EARLY}");

        advance(DISK_LIMIT).await;
        let (ask, asked) = rig.watch.find(raised).await;
        assert_eq!(asked.file_context, None);
        assert_eq!(asked.reason.as_deref(), Some(UNREAD_FILE));

        drop(hung);
        let answer = AskAnswer::Permission {
            answer: PermissionAnswer::AllowOnce,
        };
        rig.send(&rig.watch.id, Command::Answer { ask, answer })
            .await;
        rig.watch.run_ended().await;
    });
}

#[test_case(false ; "by_an_esc")]
#[test_case(true ; "as_the_session_closes")]
fn a_run_that_ends_while_the_file_is_read_asks_nobody(closes: bool) {
    with_one_disk_thread(async move {
        let input = json!({ PATH_FIELD: FILE });
        let mut rig = Rig::new(input, UnattendedAsks::Wait).await;
        let hung = rig.reading().await;

        let by = rig.watch.id.clone();
        let (host, session, watch) = (&rig.host, rig.session.clone(), &mut rig.watch);
        let end = async {
            if closes {
                host.close(session).await.unwrap();
            } else {
                let target = CancelTarget::All;
                let cancel = host.send(&by, CommandKey(mint()), Command::Cancel { target });
                cancel.await.unwrap();
            }
        };
        let told = async {
            watch.run_ended().await;
            drop(hung);
        };
        join(end, told).await;

        sleep(A_WHILE).await;
        watch.ready();
        let mut seen = watch.seen.iter();
        let heard = seen.any(|told| raised(told).is_some() || resolved(told).is_some());
        assert!(!heard, "{HEARD}");
    });
}

/// The others are about no file, and still come after the one that is.
#[test]
fn asks_come_in_the_order_they_were_made() {
    with_one_disk_thread(async {
        let input = json!({ RELAYS_FIELD: true });
        let mut rig = Rig::new(input, UnattendedAsks::Wait).await;
        let _hung = rig.reading().await;
        rig.watch.ready();
        assert!(rig.watch.view.asks.is_empty(), "{RAISED_EARLY}");

        advance(DISK_LIMIT).await;
        for call in [FILE_CALL, BARE_CALL] {
            let (_, asked) = rig.watch.find(raised).await;
            assert_eq!(asked.tool_call.0, call);
        }
        rig.watch.find(asks_to_sign_in).await;
    });
}

/// Whoever is left has all of `deny_after` from when it could first hear of the
/// ask.
#[test]
fn a_client_that_left_meanwhile_does_not_attend() {
    with_one_disk_thread(async {
        let input = json!({ PATH_FIELD: FILE });
        let mut rig = Rig::new(input, UnattendedAsks::DenyAfter(DENY_AFTER)).await;
        let mut left = attach(&rig.host, &rig.session, Attendance::Unattended).await;
        let _hung = rig.reading().await;
        rig.host.detach(&rig.watch.id).await.unwrap();
        advance(DISK_LIMIT).await;
        let (ask, _) = left.find(raised).await;

        advance(DENY_AFTER - MARGIN).await;
        rig.rename(&left.id).await;
        left.ready();
        assert_eq!(left.view.asks.len(), 1, "{DENIED_EARLY}");
        advance(MARGIN * 2).await;
        assert_eq!(left.find(resolved).await, (ask, AskResolver::Timeout));
    });
}
