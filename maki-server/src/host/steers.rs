//! Who answers the asks of a run that a client other than its own steered
//! (decision 5).

use std::sync::Arc;

use maki_protocol::{
    Ask, AskAnswer, AskId, AskKinds, Attendance, BackgroundMode, CancelTarget, ClientInfo,
    ClientKind, Command, CommandAck, CommandKey, ExcludedTools, OpenSession, PermissionAnswer,
    Policy, PromptInput, QuestionMode, SessionApi, SessionEvent, SessionId, StartConfig,
    Subscriber, ToolCallId, ToolStatus, UiSupport,
};
use serde_json::json;
use tempfile::TempDir;
use test_case::test_case;

use super::{HostSettings, LocalHost, mint};
use crate::testing::{Turn, Watch, guarded_call, scripted_host};

const HOLD_TOOL: &str = "hold";
const DELEGATE_TOOL: &str = "delegate";
const HELD_CALL: &str = "toolu_held";
const FIRST_CALL: &str = "toolu_first";
const SECOND_CALL: &str = "toolu_second";
const PROMPT: &str = "go";
const REPLY: &str = "done";
const CLIENT: &str = "steers-tests";
const ALLOWED_UNSEEN: &str = "work an interactive client gave was allowed unseen";
const ASKED_FOR_NOTHING: &str = "a script's own work asked";
const LOOSENED: &str = "a steer of a script loosened the work of an interactive client";

struct Rig {
    host: Arc<LocalHost>,
    session: SessionId,
    _cwd: TempDir,
    _state: TempDir,
}

impl Rig {
    async fn new(script: Vec<Turn>) -> Self {
        let (host, state) = scripted_host(script, HostSettings::default());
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
        Self {
            host,
            session,
            _cwd: cwd,
            _state: state,
        }
    }

    async fn attach(&self, attendance: Attendance) -> Watch {
        let subscriber = Subscriber {
            attendance,
            asks: permissions(),
            ui: UiSupport::default(),
            client: ClientInfo {
                name: CLIENT.into(),
                version: CLIENT.into(),
                kind: ClientKind::Tui,
            },
        };
        Watch::attach(&*self.host, &self.session, subscriber).await
    }

    async fn send(&self, watch: &Watch, command: Command) {
        let sent = self.host.send(&watch.id, CommandKey(mint()), command);
        assert!(matches!(
            sent.await.unwrap(),
            CommandAck::Accepted | CommandAck::Queued { .. }
        ));
    }

    /// Ends the held call, so the run reads the steers queued behind it.
    async fn let_it_land(&self, watch: &mut Watch) {
        let target = CancelTarget::Tool {
            call: ToolCallId(HELD_CALL.into()),
        };
        self.send(watch, Command::Cancel { target }).await;
        steered(watch).await;
    }

    async fn allow(&self, watch: &Watch, ask: AskId) {
        let answer = AskAnswer::Permission {
            answer: PermissionAnswer::AllowOnce,
        };
        self.send(watch, Command::Answer { ask, answer }).await;
    }
}

fn permissions() -> AskKinds {
    AskKinds {
        permission: true,
        ..AskKinds::default()
    }
}

fn input() -> PromptInput {
    PromptInput {
        text: PROMPT.into(),
        images: Vec::new(),
    }
}

fn prompt() -> Command {
    Command::Prompt { input: input() }
}

fn steer() -> Command {
    Command::Steer { input: input() }
}

fn hold() -> Turn {
    Turn::tool(HELD_CALL, HOLD_TOOL, json!({}))
}

fn delegate(call: &'static str) -> Turn {
    Turn::tool(call, DELEGATE_TOOL, json!({}))
}

async fn holds(watch: &mut Watch) {
    let running = |event: &SessionEvent| matches!(event, SessionEvent::ToolCall { call } if call.id.0 == HELD_CALL && call.status == ToolStatus::Running);
    watch.find(|told| running(&told.event).then_some(())).await;
}

async fn steered(watch: &mut Watch) {
    let landed =
        |event: &SessionEvent| matches!(event, SessionEvent::Steered { item: Some(_), .. });
    watch.find(|told| landed(&told.event).then_some(())).await;
}

/// The next permission ask, or `None` once the run ended without one.
async fn asked(watch: &mut Watch) -> Option<AskId> {
    watch
        .find(|told| match &told.event {
            SessionEvent::Ask {
                id,
                ask: Ask::Permission(_),
            } => Some(Some(id.clone())),
            SessionEvent::RunEnded { .. } if told.origin.is_none() => Some(None),
            _ => None,
        })
        .await
}

#[test_case(guarded_call(FIRST_CALL) ; "a_call_of_the_run")]
#[test_case(delegate(FIRST_CALL) ; "a_subagent_the_run_opens")]
#[tokio::test(start_paused = true)]
async fn an_interactive_steer_is_asked_about_what_the_run_does_next(next: Turn) {
    let rig = Rig::new(vec![hold(), next, Turn::Text(REPLY)]).await;
    let mut script = rig.attach(Attendance::AutoAllow).await;
    let mut person = rig.attach(Attendance::Interactive).await;
    rig.send(&script, prompt()).await;
    holds(&mut script).await;
    rig.send(&person, steer()).await;
    rig.let_it_land(&mut person).await;

    let ask = asked(&mut person).await.expect(ALLOWED_UNSEEN);
    rig.allow(&person, ask).await;

    assert_eq!(asked(&mut person).await, None);
}

/// Its own steer changes nothing for a script, and the next run of the script is
/// its own work again.
#[tokio::test(start_paused = true)]
async fn a_script_is_asked_nothing_about_work_it_alone_gave() {
    let turns = vec![
        hold(),
        guarded_call(FIRST_CALL),
        Turn::Text(REPLY),
        guarded_call(SECOND_CALL),
        Turn::Text(REPLY),
    ];
    let rig = Rig::new(turns).await;
    let mut script = rig.attach(Attendance::AutoAllow).await;
    let person = rig.attach(Attendance::Interactive).await;
    rig.send(&script, prompt()).await;
    holds(&mut script).await;
    rig.send(&script, steer()).await;
    rig.let_it_land(&mut script).await;
    assert_eq!(asked(&mut script).await, None, "{ASKED_FOR_NOTHING}");

    rig.send(&script, prompt()).await;

    assert_eq!(asked(&mut script).await, None, "{ASKED_FOR_NOTHING}");
    drop(person);
}

/// Also once the interactive client is gone, when the ask waits for the next one.
#[test_case(false ; "while_it_is_there")]
#[test_case(true ; "once_it_left")]
#[tokio::test(start_paused = true)]
async fn a_script_that_steers_loosens_nothing(leaves: bool) {
    let rig = Rig::new(vec![hold(), guarded_call(FIRST_CALL), Turn::Text(REPLY)]).await;
    let mut person = rig.attach(Attendance::Interactive).await;
    let mut script = rig.attach(Attendance::AutoAllow).await;
    rig.send(&person, prompt()).await;
    holds(&mut script).await;
    rig.send(&script, steer()).await;
    if leaves {
        rig.host.detach(&person.id).await.unwrap();
        person = rig.attach(Attendance::Unattended).await;
    }
    rig.let_it_land(&mut script).await;

    let ask = asked(&mut person).await.expect(LOOSENED);
    if leaves {
        person = rig.attach(Attendance::Interactive).await;
    }
    rig.allow(&person, ask).await;

    assert_eq!(asked(&mut person).await, None);
}

/// A queued steer gave the run nothing yet. So the client that starts to allow
/// its own work allows the ask that is open, and none after the steer.
#[tokio::test(start_paused = true)]
async fn a_steer_behind_an_open_ask_counts_from_the_moment_it_lands() {
    let turns = vec![
        guarded_call(FIRST_CALL),
        guarded_call(SECOND_CALL),
        Turn::Text(REPLY),
    ];
    let rig = Rig::new(turns).await;
    let mut owner = rig.attach(Attendance::Interactive).await;
    let mut person = rig.attach(Attendance::Interactive).await;
    rig.send(&owner, prompt()).await;
    let open = asked(&mut person).await.unwrap();
    rig.send(&person, steer()).await;

    let attend = Command::Attend {
        attendance: Attendance::AutoAllow,
        asks: permissions(),
    };
    rig.send(&owner, attend).await;
    let settled =
        |event: &SessionEvent| matches!(event, SessionEvent::AskResolved { id, .. } if *id == open);
    owner.find(|told| settled(&told.event).then_some(())).await;
    steered(&mut owner).await;

    let ask = asked(&mut person).await.expect(ALLOWED_UNSEEN);
    assert_ne!(ask, open);
    rig.allow(&person, ask).await;
    assert_eq!(asked(&mut person).await, None);
}
