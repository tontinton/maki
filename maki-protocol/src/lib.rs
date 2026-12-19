//! The contract between a session host and its frontends. It is plain data
//! that can cross a wire, so no `Arc`, channel, closure or pointer, and every
//! enum has an `Unknown` an older peer can carry (decision 2). `Message` is
//! the one exception: it is provider data already on disk, and it follows
//! its own `LOG_FORMAT_VERSION` rule.

mod ask;
mod command;
mod event;
mod ids;
mod open_enum;
mod session;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod ui;
mod view;

pub use ask::{
    Ask, AskAnswer, AskKinds, AskResolver, FileContext, PermissionAnswer, PermissionAsk,
    ProjectAnswers, Question, QuestionOption, TrustAnswer,
};
pub use command::{
    CancelTarget, Command, ConfigChange, Cursor, CursorSide, Image, ImageMediaType, Mode,
    PromptInput,
};
pub use event::{
    AttachedClient, BackgroundTask, BtwUpdate, ChunkKind, CommandInfo, CommittedMessage,
    CompactionStage, DoneReason, DropReason, EndReason, Failure, GrepFile, GrepLine,
    InstructionFile, McpServer, McpStatus, ModelInfo, Origin, PlanEntry, PlanPriority, PlanStatus,
    QueueItem, QueuedWork, RunCause, RunOutcome, Sequenced, SessionConfig, SessionEvent, SteerKind,
    StopReason, SubagentEnd, SubagentOptions, SubagentStatus, TaskEnd, ToolBodyPatch, ToolCall,
    ToolContent, ToolInfo, ToolOutput, ToolPart, ToolStatus,
};
pub use ids::{
    AskId, BtwId, BufId, CommandKey, LogEpoch, MessageId, QueueItemId, RunId, Seq, SessionId,
    SubscriptionId, ToolCallId, WinId,
};
pub use session::{
    ApiError, Attendance, BackgroundMode, ClientInfo, ClientKind, CommandAck, EventStream,
    ExcludedTools, HostInfo, ListFilter, LiveState, LoginFlow, LoginPage, LoginProvider,
    LoginRequest, LoginSite, McpServerConfig, NameValue, OpenSession, Policy, QuestionMode,
    RejectCode, ResumePoint, SessionApi, SessionInfo, SessionSummary, SessionTotals, StartConfig,
    SubscribeRequest, Subscriber, Subscription, TokenUsage, feature,
};
pub use ui::{
    FloatAnchor, FloatBorder, FloatOptions, FloatPatch, FloatSize, FloatSplit, Hint, KeyHint,
    Keymap, Segment, SpanColor, SpanStyle, StyledLine, StyledSpan, TitlePos, UiCallId, UiEvent,
    UiRequest, UiSupport, Viewport,
};
pub use view::{
    CallBody, CallState, Chunk, ContextFill, Encoder, PendingAsk, RunEnd, RunRecord, SessionView,
    StreamingMessage, Subagent, ThreadView,
};

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fmt::Debug;

    use maki_providers::{ImageSource, Message};
    use serde::Serialize;
    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};
    use strum::VariantNames;
    use test_case::test_case;

    use super::*;
    use crate::open_enum::{TAG, UNKNOWN, tag};

    const FUTURE_TAG: &str = "_sh.maki/from_a_newer_host";
    const SESSION: &str = "3n1JkqdKt4wRBXkNUyC5Ev";
    const CHILD: &str = "3n1JkqdKt4wRBXkNUyC5Ew";
    const SUBSCRIPTION: &str = "s-1";
    const MESSAGE: &str = "m-1";
    const CALL: &str = "toolu_01";
    const ITEM: &str = "q-1";
    const ASK: &str = "a-1";
    const BTW: &str = "b-1";
    const RUN: &str = "r-1";
    const EPOCH: &str = "e-1";
    const FEATURE: &str = "steer";
    const TEXT: &str = "hello";
    const TOOL: &str = "bash";
    const PLUGIN: &str = "notify";
    const MODEL: &str = "anthropic/claude-sonnet-4-5";
    const THINKING: &str = "high";
    const PATH: &str = "/work/src/main.rs";
    const CWD: &str = "/work";
    const GATED_FILE: &str = "init.lua";
    const IMAGE_DATA: &str = "iVBORw0KGgo=";
    const CLIENT_NAME: &str = "maki";
    const CLIENT_VERSION: &str = "0.8.0";
    const PROMPT_TAG: &str = "prompt";
    const COMMAND_NAME: &str = "project:review";
    const KEY: &str = "<C-n>";
    const MODE: &str = "n";
    const STYLE: &str = "keyword";
    const COMMAND: &str = "notify";
    const MCP_COMMAND: &str = "/usr/bin/mcp-server";
    const URL: &str = "https://mcp.example.com";
    const HEADER: &str = "Authorization";
    const LOGIN_PROVIDER: &str = "openai";
    const LOGIN_NAME: &str = "OpenAI";
    const ONE_UNKNOWN: &str = "every open enum has exactly one `unknown` variant";

    trait Examples: Serialize + DeserializeOwned + PartialEq + Debug + VariantNames {
        /// One per variant, in declaration order, `Unknown` left out.
        fn examples() -> Vec<Self>;
        fn unknown(raw: Value) -> Self;
    }

    /// One entry per wire type feeds both its round-trip test and the schema
    /// snapshot, so a type cannot be in one and missing from the other.
    macro_rules! catalog {
        (
            enums { $($enum_ty:ident as $name:tt => [$($example:expr),+ $(,)?]),+ $(,)? }
            structs { $($struct_ty:ident => $value:expr),+ $(,)? }
        ) => {
            $(impl Examples for $enum_ty {
                fn examples() -> Vec<Self> {
                    vec![$($example),+]
                }

                fn unknown(raw: Value) -> Self {
                    Self::Unknown(raw)
                }
            })+

            $(#[test_case(wire_round_trip::<$enum_ty> ; $name)])+
            fn every_enum_round_trips(check: fn()) {
                check();
            }

            fn catalog() -> BTreeMap<&'static str, Vec<Value>> {
                let enums = [$((stringify!($enum_ty), encoded::<$enum_ty>())),+];
                let structs = [$((stringify!($struct_ty), vec![round_trip(&$value)])),+];
                enums.into_iter().chain(structs).collect()
            }
        };
    }

    fn session() -> SessionId {
        SessionId(SESSION.into())
    }

    fn subscription() -> SubscriptionId {
        SubscriptionId(SUBSCRIPTION.into())
    }

    fn message() -> MessageId {
        MessageId(MESSAGE.into())
    }

    fn call() -> ToolCallId {
        ToolCallId(CALL.into())
    }

    fn item() -> QueueItemId {
        QueueItemId(ITEM.into())
    }

    fn ask_id() -> AskId {
        AskId(ASK.into())
    }

    fn btw_id() -> BtwId {
        BtwId(BTW.into())
    }

    fn run() -> RunId {
        RunId(RUN.into())
    }

    fn committed() -> CommittedMessage {
        CommittedMessage {
            id: message(),
            message: Message::user(TEXT.into()),
        }
    }

    fn cursor() -> Cursor {
        Cursor {
            message: message(),
            side: CursorSide::Before,
        }
    }

    fn input() -> PromptInput {
        PromptInput {
            text: TEXT.into(),
            images: vec![image()],
        }
    }

    fn policy() -> Policy {
        Policy {
            background: BackgroundMode::Detached,
            questions: QuestionMode::Ask,
            tools: ExcludedTools(vec![TOOL.into()]),
        }
    }

    fn image() -> Image {
        Image {
            media_type: ImageMediaType::Png,
            data: IMAGE_DATA.into(),
        }
    }

    fn plan_entry() -> PlanEntry {
        PlanEntry {
            content: TEXT.into(),
            status: PlanStatus::InProgress,
            priority: PlanPriority::High,
        }
    }

    fn instruction_file() -> InstructionFile {
        InstructionFile {
            path: PATH.into(),
            content: TEXT.into(),
        }
    }

    fn origin() -> Origin {
        Origin {
            parent_tool_call: call(),
            child: SessionId(CHILD.into()),
            depth: 1,
        }
    }

    fn totals() -> SessionTotals {
        SessionTotals {
            usage: TokenUsage {
                input: 100,
                output: 20,
                cache_creation: 5,
                cache_read: 50,
            },
            cost: Some(0.25),
            list_cost: Some(0.5),
        }
    }

    fn key_hint() -> KeyHint {
        KeyHint {
            key: KEY.into(),
            label: TEXT.into(),
        }
    }

    fn styled_line() -> StyledLine {
        StyledLine {
            spans: vec![StyledSpan {
                text: TEXT.into(),
                style: SpanStyle::Named { name: STYLE.into() },
            }],
        }
    }

    fn float_options() -> FloatOptions {
        FloatOptions {
            width: FloatSize::Percent { n: 60 },
            height: FloatSize::Cells { n: 10 },
            row: Some(-1),
            col: None,
            anchor: FloatAnchor::InputCaret,
            border: FloatBorder::Rounded,
            title: TEXT.into(),
            title_pos: TitlePos::Center,
            footer: vec![key_hint()],
            zindex: 50,
            cursor_line: true,
            reserved_top: 1,
            reserved_bottom: 0,
            split: FloatSplit::Panel,
            order: 50,
            visible: true,
            needs_input: false,
            stack: true,
            keys: vec![KEY.into()],
        }
    }

    fn ask_kinds() -> AskKinds {
        AskKinds {
            permission: true,
            question: true,
            auth: false,
            trust: true,
            plugin: false,
        }
    }

    fn keymap() -> Keymap {
        Keymap {
            id: 4,
            key: KEY.into(),
            mode: MODE.into(),
            buf: Some(BufId(1)),
            plugin: PLUGIN.into(),
            desc: TEXT.into(),
        }
    }

    fn subscriber() -> Subscriber {
        Subscriber {
            attendance: Attendance::AutoAllow,
            asks: ask_kinds(),
            ui: UiSupport {
                floats: true,
                calls: true,
            },
            client: ClientInfo {
                name: CLIENT_NAME.into(),
                version: CLIENT_VERSION.into(),
                kind: ClientKind::Acp,
            },
        }
    }

    fn start_config() -> StartConfig {
        StartConfig {
            model: Some(MODEL.into()),
            mode: Some(Mode::Plan { path: None }),
            thinking: Some(THINKING.into()),
            fast: Some(true),
            yolo: Some(false),
        }
    }

    fn name_value(name: &str) -> NameValue {
        NameValue {
            name: name.into(),
            value: TEXT.into(),
        }
    }

    fn http_server() -> McpServerConfig {
        McpServerConfig::Http {
            name: PLUGIN.into(),
            url: URL.into(),
            headers: vec![name_value(HEADER)],
        }
    }

    catalog! {
        enums {
            OpenSession as "open_session" => [
                OpenSession::New {
                    id: Some(session()),
                    cwd: CWD.into(),
                    policy: policy(),
                    config: start_config(),
                    mcp_servers: vec![http_server()],
                },
                OpenSession::Resume {
                    id: session(),
                    cwd: Some(CWD.into()),
                    policy: policy(),
                    config: StartConfig::default(),
                    mcp_servers: Vec::new(),
                },
                OpenSession::Fork {
                    source: session(),
                    cwd: Some(CWD.into()),
                    at: Some(cursor()),
                    policy: policy(),
                    config: start_config(),
                    mcp_servers: vec![http_server()],
                },
            ],
            McpServerConfig as "mcp_server_config" => [
                McpServerConfig::Stdio {
                    name: PLUGIN.into(),
                    command: MCP_COMMAND.into(),
                    args: vec![TEXT.into()],
                    env: vec![name_value(KEY)],
                },
                http_server(),
                McpServerConfig::Sse { name: PLUGIN.into(), url: URL.into(), headers: Vec::new() },
            ],
            ClientKind as "client_kind" => [ClientKind::Tui, ClientKind::Acp, ClientKind::Print, ClientKind::Sdk],
            CommandAck as "command_ack" => [CommandAck::Accepted, CommandAck::Queued { item: item() }],
            ApiError as "api_error" => [
                ApiError::NotFound { session: session() },
                ApiError::AlreadyOpen { session: session() },
                ApiError::Ended { session: session() },
                ApiError::NotSubscribed { subscription: subscription() },
                ApiError::Rejected { code: RejectCode::AlreadyResolved, message: TEXT.into() },
                ApiError::Unsupported { feature: TEXT.into() },
                ApiError::Transport { message: TEXT.into() },
                ApiError::Internal { message: TEXT.into() },
            ],
            RejectCode as "reject_code" => [
                RejectCode::AlreadyResolved,
                RejectCode::CursorNotCuttable,
                RejectCode::InvalidCursor,
                RejectCode::KeyReused,
                RejectCode::ItemNotQueued,
                RejectCode::NotMovable,
                RejectCode::UnknownModel,
                RejectCode::SessionExists,
                RejectCode::InvalidValue,
                RejectCode::CommandUsage,
                RejectCode::NotRunning,
                RejectCode::LoginFailed,
                RejectCode::LoginInProgress,
            ],
            LiveState as "live_state" => [
                LiveState::Idle,
                LiveState::Running,
                LiveState::RequiresAction,
                LiveState::Unreachable,
            ],
            Attendance as "attendance" => [Attendance::Interactive, Attendance::Unattended, Attendance::AutoAllow],
            BackgroundMode as "background_mode" => [
                BackgroundMode::Blocking,
                BackgroundMode::Detached,
                BackgroundMode::KeepAlive { wait_ms: 60_000 },
            ],
            QuestionMode as "question_mode" => [QuestionMode::Excluded, QuestionMode::Ask],
            Ask as "ask" => [
                Ask::Permission(Box::new(PermissionAsk {
                    tool_call: call(),
                    tool: TOOL.into(),
                    raw_input: json!({ "command": TEXT }),
                    scopes: vec![TEXT.into()],
                    reason: Some(TEXT.into()),
                    origin: Some(origin()),
                    file_context: Some(FileContext { path: PATH.into(), old_text: Some(TEXT.into()) }),
                    project_answers: ProjectAnswers::SessionUntilTrusted,
                })),
                Ask::Question {
                    questions: vec![Question {
                        question: TEXT.into(),
                        header: TEXT.into(),
                        options: vec![QuestionOption { label: TEXT.into(), description: TEXT.into() }],
                        multi_select: true,
                    }],
                    tool_call: Some(call()),
                },
                Ask::Auth { provider: MODEL.into(), url: PATH.into(), code: Some(TEXT.into()) },
                Ask::Trust { path: CWD.into(), present: vec![GATED_FILE.into()], added: Vec::new() },
                Ask::Plugin { plugin: PLUGIN.into(), payload: json!({ "text": TEXT }) },
            ],
            ProjectAnswers as "project_answers" => [
                ProjectAnswers::Saved,
                ProjectAnswers::SessionUntilTrusted,
                ProjectAnswers::SessionOnly,
            ],
            AskAnswer as "ask_answer" => [
                AskAnswer::Permission { answer: PermissionAnswer::AllowOnce },
                AskAnswer::Question { answers: vec![vec![TEXT.into()]] },
                AskAnswer::Auth { code: Some(TEXT.into()) },
                AskAnswer::Trust { answer: TrustAnswer::NotNow },
                AskAnswer::Plugin { value: json!(TEXT) },
                AskAnswer::Dismissed,
            ],
            PermissionAnswer as "permission_answer" => [
                PermissionAnswer::AllowOnce,
                PermissionAnswer::AllowSession,
                PermissionAnswer::AllowAlwaysProject,
                PermissionAnswer::AllowAlwaysGlobal,
                PermissionAnswer::Deny,
                PermissionAnswer::DenyWithGuidance { guidance: TEXT.into() },
                PermissionAnswer::DenyAlwaysProject,
                PermissionAnswer::DenyAlwaysGlobal,
            ],
            TrustAnswer as "trust_answer" => [TrustAnswer::Trust, TrustAnswer::NotNow, TrustAnswer::Never],
            AskResolver as "ask_resolver" => [AskResolver::Answered, AskResolver::Timeout, AskResolver::Withdrawn],
            UiRequest as "ui_request" => [
                UiRequest::Flash { text: TEXT.into() },
                UiRequest::SetTitle { title: TEXT.into() },
                UiRequest::FloatOpen {
                    win: WinId(3),
                    buf: BufId(1),
                    session: Some(session()),
                    focus: true,
                    options: float_options(),
                    lines: vec![styled_line()],
                },
                UiRequest::BufLines { buf: BufId(1), start: 1, end: 2, lines: vec![styled_line()] },
                UiRequest::FloatPatch {
                    win: WinId(3),
                    patch: FloatPatch { title: Some(TEXT.into()), visible: Some(false), ..FloatPatch::default() },
                },
                UiRequest::FloatCursor { win: WinId(3), row: 3 },
                UiRequest::FloatClose { win: WinId(3) },
                UiRequest::KeyReturned { win: WinId(3), key: KEY.into() },
                UiRequest::OpenEditor { call: UiCallId(2), path: PATH.into() },
                UiRequest::SaveView { call: UiCallId(2) },
                UiRequest::RestoreView { scroll_top: 10 },
                UiRequest::Cancel { call: UiCallId(2) },
            ],
            UiEvent as "ui_event" => [
                UiEvent::Closed { win: WinId(3) },
                UiEvent::Key { win: WinId(3), key: KEY.into() },
                UiEvent::Resize { win: WinId(3), width: 80, height: 24 },
                UiEvent::Paste { win: WinId(3), text: TEXT.into() },
                UiEvent::Keybind { ticket: 9, keymap: 4 },
                UiEvent::Reply { call: UiCallId(2), value: json!(0) },
                UiEvent::Dropped { call: UiCallId(2) },
            ],
            FloatSize as "float_size" => [FloatSize::Cells { n: 40 }, FloatSize::Percent { n: 60 }],
            FloatAnchor as "float_anchor" => [
                FloatAnchor::Nw,
                FloatAnchor::Ne,
                FloatAnchor::Sw,
                FloatAnchor::Se,
                FloatAnchor::InputCaret,
            ],
            FloatBorder as "float_border" => [
                FloatBorder::None,
                FloatBorder::Single,
                FloatBorder::Double,
                FloatBorder::Rounded,
            ],
            FloatSplit as "float_split" => [
                FloatSplit::None,
                FloatSplit::Above,
                FloatSplit::Below,
                FloatSplit::Left,
                FloatSplit::Right,
                FloatSplit::Panel,
            ],
            TitlePos as "title_pos" => [TitlePos::Left, TitlePos::Center, TitlePos::Right],
            SpanStyle as "span_style" => [
                SpanStyle::Default,
                SpanStyle::Named { name: STYLE.into() },
                SpanStyle::Inline {
                    fg: Some(SpanColor::Rgb { r: 255, g: 0, b: 0 }),
                    bg: None,
                    bold: true,
                    italic: false,
                    underline: false,
                    dim: false,
                    strikethrough: false,
                    reversed: false,
                },
            ],
            SpanColor as "span_color" => [
                SpanColor::Rgb { r: 255, g: 0, b: 0 },
                SpanColor::Ansi { index: 4 },
                SpanColor::Terminal,
            ],
            Command as "command" => [
                Command::Prompt { input: input() },
                Command::QueueRemove { item: item() },
                Command::QueueMove { item: item(), to: 0 },
                Command::Steer { input: input() },
                Command::EndInput,
                Command::Cancel { target: CancelTarget::All },
                Command::Answer { ask: ask_id(), answer: AskAnswer::Dismissed },
                Command::Config { change: ConfigChange::Fast { on: true } },
                Command::SetDraft { text: TEXT.into() },
                Command::Rewind { to: cursor() },
                Command::Compact { instructions: Some(TEXT.into()) },
                Command::Background { call: call() },
                Command::TaskStop { call: call() },
                Command::SubagentSend { child: SessionId(CHILD.into()), input: input() },
                Command::Btw { id: btw_id(), question: TEXT.into() },
                Command::Shell { command: TEXT.into() },
                Command::Reload,
                Command::McpToggle { server: PLUGIN.into(), enabled: false },
                Command::Ui { event: UiEvent::Closed { win: WinId(3) } },
                Command::Attend { attendance: Attendance::Unattended, asks: ask_kinds() },
            ],
            ImageMediaType as "image_media_type" => [
                ImageMediaType::Png,
                ImageMediaType::Jpeg,
                ImageMediaType::Gif,
                ImageMediaType::Webp,
            ],
            CursorSide as "cursor_side" => [CursorSide::Before, CursorSide::After],
            CancelTarget as "cancel_target" => [
                CancelTarget::Run { run: run() },
                CancelTarget::Subagent { child: SessionId(CHILD.into()) },
                CancelTarget::Tool { call: call() },
                CancelTarget::Item { item: item() },
                CancelTarget::Btw { id: btw_id() },
                CancelTarget::All,
            ],
            ConfigChange as "config_change" => [
                ConfigChange::Model { model: MODEL.into() },
                ConfigChange::Mode { mode: Mode::Build },
                ConfigChange::Thinking { thinking: Some(THINKING.into()) },
                ConfigChange::Fast { on: true },
                ConfigChange::Yolo { on: false },
                ConfigChange::Workflow { on: true },
                ConfigChange::ContextWindow { tokens: Some(100_000) },
            ],
            Mode as "mode" => [Mode::Build, Mode::Plan { path: Some(PATH.into()) }],
            SessionEvent as "session_event" => [
                SessionEvent::RunStarted { run: run(), cause: RunCause::Prompt { items: vec![item()] } },
                SessionEvent::RunEnded {
                    run: run(),
                    outcome: RunOutcome::Done { reason: DoneReason::EndTurn, num_turns: 2 },
                    totals: totals(),
                },
                SessionEvent::MessageChunk { message: message(), kind: ChunkKind::Text, delta: TEXT.into() },
                SessionEvent::MessageCommitted(committed()),
                SessionEvent::ToolCall {
                    call: ToolCall {
                        id: call(),
                        tool: TOOL.into(),
                        status: ToolStatus::Done,
                        summary: Some(TEXT.into()),
                        raw_input: Some(json!({ "command": TEXT })),
                        annotation: Some(TEXT.into()),
                        allowed_by: Some(PLUGIN.into()),
                        written_path: Some(PATH.into()),
                        backgrounded: true,
                        parts: vec![ToolPart {
                            id: ITEM.into(),
                            name: TEXT.into(),
                            tool: TOOL.into(),
                            status: ToolStatus::Done,
                        }],
                        output: Some(ToolOutput {
                            text: TEXT.into(),
                            content: Some(ToolContent::Diff {
                                path: PATH.into(),
                                old_text: None,
                                new_text: TEXT.into(),
                                summary: TEXT.into(),
                            }),
                        }),
                    },
                },
                SessionEvent::ToolBody { call: call(), body: ToolBodyPatch::Replace { head: 1, lines: vec![styled_line()] } },
                SessionEvent::ToolMovable { call: call(), movable: true },
                SessionEvent::Ask {
                    id: ask_id(),
                    ask: Ask::Trust { path: CWD.into(), present: vec![GATED_FILE.into()], added: Vec::new() },
                },
                SessionEvent::AskResolved { id: ask_id(), by: AskResolver::Timeout },
                SessionEvent::Retry { attempt: 1, delay_ms: 500, message: TEXT.into() },
                SessionEvent::Steered { kind: SteerKind::Continued, text: TEXT.into(), item: Some(item()) },
                SessionEvent::Observation {
                    text: TEXT.into(),
                    detail: Some(TEXT.into()),
                    markdown: true,
                    end: Some(TaskEnd::Finished),
                },
                SessionEvent::PromptProgress { processed: 10, total: 20, cache: 5 },
                SessionEvent::Background {
                    tasks: vec![BackgroundTask {
                        call: call(),
                        tool: TOOL.into(),
                        name: TEXT.into(),
                        status: ToolStatus::Running,
                        started_at: 1_700_000_000_000,
                    }],
                },
                SessionEvent::Queue {
                    items: vec![QueueItem {
                        id: item(),
                        by: Some(subscription()),
                        work: QueuedWork::Prompt { input: input(), mode: Mode::Build, workflow: false, command: None },
                        steer: false,
                    }],
                },
                SessionEvent::ItemDropped { item: item(), reason: DropReason::Cancelled },
                SessionEvent::Usage {
                    message: message(),
                    model: MODEL.into(),
                    turn: totals(),
                    totals: totals(),
                    context_size: Some(1000),
                    context_window: 200_000,
                    stop_reason: Some(StopReason::ToolUse),
                },
                SessionEvent::Notice { text: TEXT.into() },
                SessionEvent::Plan { entries: vec![plan_entry()] },
                SessionEvent::Config {
                    config: SessionConfig {
                        model: MODEL.into(),
                        mode: Mode::Plan { path: Some(PATH.into()) },
                        thinking: Some(THINKING.into()),
                        fast: false,
                        yolo: true,
                        workflow: true,
                        context_window: Some(100_000),
                    },
                },
                SessionEvent::Commands {
                    commands: vec![
                        CommandInfo { name: TOOL.into(), description: TEXT.into(), hint: Some(TEXT.into()), ..CommandInfo::default() },
                        CommandInfo {
                            name: COMMAND.into(),
                            description: TEXT.into(),
                            hint: None,
                            plugin: Some(PLUGIN.into()),
                            max_args: Some(1),
                        },
                    ],
                },
                SessionEvent::Keymaps { keymaps: vec![keymap()] },
                SessionEvent::Hints {
                    hints: vec![Hint { plugin: PLUGIN.into(), session: Some(session()), keys: vec![key_hint()] }],
                    segments: vec![Segment {
                        plugin: PLUGIN.into(),
                        id: TEXT.into(),
                        session: None,
                        text: TEXT.into(),
                        style: STYLE.into(),
                    }],
                },
                SessionEvent::Title { title: TEXT.into() },
                SessionEvent::Draft { text: TEXT.into() },
                SessionEvent::Mcp {
                    servers: vec![McpServer { name: PLUGIN.into(), status: McpStatus::Connected { tools: 3 } }],
                },
                SessionEvent::Btw { id: btw_id(), update: BtwUpdate::Done },
                SessionEvent::Clients {
                    clients: vec![AttachedClient { subscription: subscription(), subscriber: subscriber() }],
                },
                SessionEvent::Models { models: vec![ModelInfo { spec: MODEL.into() }] },
                SessionEvent::Tools { tools: vec![ToolInfo { name: TOOL.into() }] },
                SessionEvent::Subagent {
                    origin: origin(),
                    name: TOOL.into(),
                    prompt: Some(TEXT.into()),
                    model: Some(MODEL.into()),
                    parent_call: Some(call()),
                    options: Some(SubagentOptions { thinking: THINKING.into(), fast: true }),
                    started_at: 1_700_000_000_000,
                    context_tokens: Some(1000),
                    ended: Some(SubagentEnd { status: SubagentStatus::Done, summary: Some(TEXT.into()) }),
                },
                SessionEvent::Compaction { stage: CompactionStage::Started { auto: true } },
                SessionEvent::HistoryReset { keep_through: Some(message()), messages: vec![committed()] },
                SessionEvent::ReplayComplete,
                SessionEvent::SessionEnded {
                    reason: EndReason::Failed,
                    failure: Some(Failure { message: TEXT.into(), auth: true }),
                    totals: totals(),
                },
                SessionEvent::Ui { request: UiRequest::Flash { text: TEXT.into() } },
            ],
            RunCause as "run_cause" => [
                RunCause::Prompt { items: vec![item()] },
                RunCause::Compact { item: item() },
                RunCause::Wake,
            ],
            RunOutcome as "run_outcome" => [
                RunOutcome::Done { reason: DoneReason::MaxTurns, num_turns: 3 },
                RunOutcome::Error { message: TEXT.into(), auth: true },
            ],
            DoneReason as "done_reason" => [
                DoneReason::EndTurn,
                DoneReason::MaxTokens,
                DoneReason::MaxTurns,
                DoneReason::MaxBudget,
                DoneReason::Cancelled,
                DoneReason::Compact,
                DoneReason::Dropped,
            ],
            StopReason as "stop_reason" => [StopReason::EndTurn, StopReason::ToolUse, StopReason::MaxTokens],
            DropReason as "drop_reason" => [
                DropReason::Cancelled,
                DropReason::Removed,
                DropReason::SessionEnded,
                DropReason::Failed { message: TEXT.into() },
            ],
            ChunkKind as "chunk_kind" => [ChunkKind::Text, ChunkKind::Thinking, ChunkKind::Progress],
            ToolContent as "tool_content" => [
                ToolContent::Diff {
                    path: PATH.into(),
                    old_text: Some(TEXT.into()),
                    new_text: TEXT.into(),
                    summary: TEXT.into(),
                },
                ToolContent::ReadCode {
                    path: PATH.into(),
                    start_line: 3,
                    lines: vec![TEXT.into()],
                    total_lines: 40,
                    instructions: vec![instruction_file()],
                },
                ToolContent::WriteCode { path: PATH.into(), byte_count: 5, lines: vec![TEXT.into()] },
                ToolContent::TodoList { entries: vec![plan_entry()] },
                ToolContent::GrepResult {
                    files: vec![GrepFile {
                        path: PATH.into(),
                        groups: vec![vec![GrepLine { line: 3, text: TEXT.into(), is_match: true, cut: false }]],
                    }],
                },
                ToolContent::Image { image: image() },
                ToolContent::Markdown,
                ToolContent::Instructions { files: vec![instruction_file()] },
            ],
            ToolStatus as "tool_status" => [
                ToolStatus::Pending,
                ToolStatus::Running,
                ToolStatus::Done,
                ToolStatus::Error,
                ToolStatus::Cancelled,
            ],
            ToolBodyPatch as "tool_body_patch" => [
                ToolBodyPatch::Append { lines: vec![styled_line()] },
                ToolBodyPatch::Replace { head: 1, lines: vec![styled_line()] },
            ],
            SteerKind as "steer_kind" => [
                SteerKind::MessageRewritten,
                SteerKind::MessageDropped,
                SteerKind::Continued,
                SteerKind::CompactDeferred,
                SteerKind::CompactContinued,
                SteerKind::Interrupted,
            ],
            QueuedWork as "queued_work" => [
                QueuedWork::Prompt {
                    input: input(),
                    mode: Mode::Plan { path: Some(PATH.into()) },
                    workflow: true,
                    command: Some(COMMAND_NAME.into()),
                },
                QueuedWork::Compact { instructions: Some(TEXT.into()) },
            ],
            TaskEnd as "task_end" => [TaskEnd::Finished, TaskEnd::Failed, TaskEnd::Cancelled, TaskEnd::Lost],
            PlanStatus as "plan_status" => [
                PlanStatus::Pending,
                PlanStatus::InProgress,
                PlanStatus::Completed,
                PlanStatus::Cancelled,
            ],
            PlanPriority as "plan_priority" => [PlanPriority::High, PlanPriority::Medium, PlanPriority::Low],
            McpStatus as "mcp_status" => [
                McpStatus::Connecting,
                McpStatus::Connected { tools: 3 },
                McpStatus::Failed { error: TEXT.into() },
                McpStatus::Disabled,
            ],
            BtwUpdate as "btw_update" => [
                BtwUpdate::Asked { question: TEXT.into() },
                BtwUpdate::Chunk { kind: ChunkKind::Thinking, delta: TEXT.into() },
                BtwUpdate::Done,
                BtwUpdate::Failed { message: TEXT.into() },
            ],
            SubagentStatus as "subagent_status" => [
                SubagentStatus::Done,
                SubagentStatus::Error,
                SubagentStatus::Cancelled,
            ],
            CompactionStage as "compaction_stage" => [
                CompactionStage::Started { auto: false },
                CompactionStage::Done {
                    context_size_before: 150_000,
                    context_size_after: 20_000,
                    context_window: 200_000,
                    summary: TEXT.into(),
                    duration_ms: 1500,
                    plugin: Some(PLUGIN.into()),
                },
            ],
            EndReason as "end_reason" => [
                EndReason::Closed,
                EndReason::Completed,
                EndReason::Deleted,
                EndReason::Shutdown,
                EndReason::Replaced,
                EndReason::Failed,
            ],
        }
        structs {
            Sequenced => Sequenced {
                seq: Seq(7),
                origin: Some(origin()),
                by: Some(subscription()),
                event: SessionEvent::ReplayComplete,
            },
            Subscriber => subscriber(),
            StartConfig => start_config(),
            SessionInfo => SessionInfo {
                id: session(),
                cwd: CWD.into(),
                history_cwd: Some(PATH.into()),
                host: HostInfo {
                    version: CLIENT_VERSION.into(),
                    features: BTreeMap::from([(FEATURE.into(), 1)]),
                    logins: vec![LoginProvider { id: LOGIN_PROVIDER.into(), name: LOGIN_NAME.into() }],
                },
            },
            LoginRequest => LoginRequest { provider: LOGIN_PROVIDER.into() },
            LoginPage => LoginPage { url: URL.into(), code: Some(TEXT.into()), paste: true },
            SubscribeRequest => SubscribeRequest {
                session: session(),
                subscriber: subscriber(),
                resume: Some(ResumePoint { epoch: LogEpoch(EPOCH.into()), seq: Seq(7) }),
                rebind: Some(subscription()),
            },
            ListFilter => ListFilter { cwd: Some(CWD.into()), live_only: true },
            Viewport => Viewport { scroll_top: 10, line_count: 200, height: 40, auto_scroll: false },
            SessionSummary => SessionSummary {
                id: session(),
                cwd: CWD.into(),
                title: Some(TEXT.into()),
                updated_at: Some(1_700_000_000_000),
                state: Some(LiveState::Unreachable),
                needs_input: true,
            },
        }
    }

    fn round_trip<T: Serialize + DeserializeOwned + PartialEq + Debug>(value: &T) -> Value {
        let json = serde_json::to_value(value).unwrap();
        let decoded: T = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(&decoded, value);
        assert_eq!(serde_json::to_value(&decoded).unwrap(), json);
        json
    }

    fn encoded<T: Examples>() -> Vec<Value> {
        T::examples().iter().map(round_trip).collect()
    }

    fn wire_round_trip<T: Examples>() {
        let encoded = encoded::<T>();
        let tags: Vec<Option<&str>> = encoded.iter().map(tag).collect();
        let known: Vec<Option<&str>> = T::VARIANTS
            .iter()
            .copied()
            .filter(|name| *name != UNKNOWN)
            .map(Some)
            .collect();
        assert_eq!(known.len() + 1, T::VARIANTS.len(), "{ONE_UNKNOWN}");
        assert_eq!(tags, known);

        for unknown_tag in [FUTURE_TAG, UNKNOWN] {
            let raw = if encoded[0].is_string() {
                json!(unknown_tag)
            } else {
                json!({ TAG: unknown_tag, "field": TEXT })
            };
            let decoded: T = serde_json::from_value(raw.clone()).unwrap();
            assert_eq!(decoded, T::unknown(raw.clone()));
            assert_eq!(serde_json::to_value(&decoded).unwrap(), raw);
        }
    }

    #[test]
    fn known_tag_with_bad_body_is_an_error() {
        let raw = json!({ TAG: PROMPT_TAG, "input": TEXT });
        assert!(serde_json::from_value::<Command>(raw).is_err());
    }

    #[test]
    fn image_of_unknown_type_is_unsupported() {
        let image = Image {
            media_type: ImageMediaType::Unknown(json!(FUTURE_TAG)),
            data: IMAGE_DATA.into(),
        };
        assert_eq!(
            ImageSource::try_from(image).err(),
            Some(ApiError::Unsupported {
                feature: FUTURE_TAG.into()
            })
        );
    }

    #[test]
    fn schema() {
        // serde_json keeps insertion order only when another crate in the build
        // turns on `preserve_order`, so a scoped run and a workspace run disagree.
        insta::with_settings!({ sort_maps => true }, {
            insta::assert_json_snapshot!(catalog());
        });
    }
}
