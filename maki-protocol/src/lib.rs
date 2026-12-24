//! The contract between a session host and its frontends. It is plain data
//! that can cross a wire, so no channel, closure or pointer, and every enum
//! has an `Unknown` an older peer can carry (decision 2). An immutable `Arc`
//! around our own data is allowed: it saves copies in the process and does
//! not show on the wire (decision 18). `Message` is the one exception: it is
//! provider data already on disk, and it follows its own
//! `LOG_FORMAT_VERSION` rule.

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
    CancelTarget, Command, ConfigChange, Cursor, CursorSide, DraftWriters, Image, ImageMediaType,
    Mode, PromptInput,
};
pub use event::{
    AttachedClient, BackgroundTask, BtwUpdate, ChunkKind, CommandInfo, CommittedMessage,
    CompactionStage, DoneReason, DropReason, EndReason, Failure, FailureKind, GrepFile, GrepLine,
    InstructionFile, McpServer, McpStatus, ModelInfo, ModelSpend, Origin, PermissionRule,
    PermissionRules, PlanEntry, PlanPriority, PlanStatus, ProviderQuota, QueueItem, QueuedWork,
    QuotaLimit, QuotaState, RuleEffect, RuleLayer, RunCause, RunOutcome, Sequenced, SessionConfig,
    SessionEvent, ShellEnd, ShellUpdate, SteerKind, StopReason, SubagentEnd, SubagentOptions,
    SubagentStatus, TaskEnd, ToolBodyPatch, ToolCall, ToolContent, ToolInfo, ToolOutput, ToolPart,
    ToolStatus, splice_lines,
};
pub use ids::{
    AskId, BtwId, BufId, CommandKey, LogEpoch, MessageId, QueueItemId, RunId, Seq, SessionId,
    ShellId, SubscriptionId, ToolCallId, WinId,
};
pub use session::{
    ApiError, Attendance, BackgroundMode, ClientInfo, ClientKind, CommandAck, EventStream,
    ExcludedTools, HostInfo, ListFilter, LiveState, LoginFlow, LoginPage, LoginProvider,
    LoginRequest, LoginSite, McpServerConfig, NOT_SUPPORTED_BY_HOST, NameValue, OpenSession,
    Policy, QuestionMode, RejectCode, ResumePoint, SessionApi, SessionInfo, SessionSummary,
    SessionTotals, StartConfig, SubscribeRequest, Subscriber, Subscription, TokenUsage, feature,
};
pub use ui::{
    FloatAnchor, FloatBorder, FloatOptions, FloatPatch, FloatSize, FloatSplit, Hint, KeyHint,
    Keymap, LineLayout, Segment, SpanColor, SpanStyle, StyledLine, StyledSpan, TitlePos, UiCallId,
    UiEvent, UiRequest, UiSupport, Viewport,
};
pub use view::{
    CallBody, CallState, Chunk, ContextFill, Encoder, PendingAsk, PlanFile, RunEnd, RunRecord,
    SessionView, ShellRun, StreamingMessage, Subagent, ThreadView,
};

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fmt::Debug;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;

    use maki_providers::{ContentBlock, ImageSource, Message};
    use serde::Serialize;
    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};
    use strum::VariantNames;
    use test_case::test_case;

    use super::*;
    use crate::open_enum::{TAG, UNKNOWN, tag};

    const FUTURE_TAG: &str = "_sh.maki/from_a_newer_host";
    const FUTURE_FIELD: &str = "from_a_newer_host";
    /// Where [`committed_image`] holds its image.
    const IMAGE_BLOCK: &str = "/message/content/1";
    const SESSION: &str = "3n1JkqdKt4wRBXkNUyC5Ev";
    const CHILD: &str = "3n1JkqdKt4wRBXkNUyC5Ew";
    const SUBSCRIPTION: &str = "s-1";
    const MESSAGE: &str = "m-1";
    const CALL: &str = "toolu_01";
    const ITEM: &str = "q-1";
    const SECOND_ITEM: &str = "q-2";
    const ASK: &str = "a-1";
    const BTW: &str = "b-1";
    const SHELL: &str = "k-1";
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
    const SOURCE_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
    const SOURCE_EXTENSION: &str = "rs";
    const ATTRIBUTE: &str = "#[";
    const COMMENT: &str = "//";
    const VISIBILITY: &str = "pub";
    const STRUCT: &str = "struct";
    const ENUM: &str = "enum";
    const IMPL: &str = "impl";
    const MACRO_DEFINITION: &str = "macro_rules!";
    const MACRO_VARIABLE: char = '$';
    const SERDE_DERIVES: [&str; 2] = ["Serialize", "Deserialize"];
    const SERDE_IMPLS: [&str; 2] = ["Serialize for ", "Deserialize<'de> for "];
    const OPTIONAL_FIELD_MARKERS: [&str; 2] = ["Option<", "serde(default"];

    trait Examples: Serialize + DeserializeOwned + PartialEq + Debug + VariantNames {
        /// Each variant in declaration order, `Unknown` left out. One with
        /// serde defaults may follow its full example with a minimal one.
        fn examples() -> Vec<Self>;
        fn unknown(raw: Value) -> Self;
    }

    /// One entry per wire type feeds both its round-trip test and the schema
    /// snapshot, so a type cannot be in one and missing from the other.
    /// `catalog_lists_every_wire_type` fails on a serde type left out. A
    /// struct lists one full example, then a minimal one (every `Option`
    /// `None`, every serde default at its default) if it has such a field,
    /// so the snapshot shows how an absent field is written.
    macro_rules! catalog {
        (
            enums { $($enum_ty:ident as $name:tt => [$($example:expr),+ $(,)?]),+ $(,)? }
            structs { $($struct_ty:ident => [$($value:expr),+ $(,)?]),+ $(,)? }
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
                let structs = [$((stringify!($struct_ty), vec![$(round_trip::<$struct_ty>(&$value)),+])),+];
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

    fn shell_id() -> ShellId {
        ShellId(SHELL.into())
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

    /// The results of a call that returned an image, which names the call.
    fn committed_image() -> CommittedMessage {
        CommittedMessage {
            id: message(),
            message: Message {
                content: vec![
                    ContentBlock::tool_result(CALL, TEXT, false),
                    ContentBlock::Image {
                        source: image().try_into().unwrap(),
                        tool_use_id: Some(CALL.into()),
                    },
                ],
                ..Message::default()
            },
        }
    }

    fn set_draft(writers: Option<DraftWriters>) -> Command {
        Command::SetDraft {
            text: TEXT.into(),
            writers,
        }
    }

    fn draft(writers: Option<DraftWriters>) -> SessionEvent {
        SessionEvent::Draft {
            text: TEXT.into(),
            writers,
        }
    }

    fn set_plan_file() -> Command {
        Command::SetPlanFile {
            path: Some(PATH.into()),
            shown: true,
        }
    }

    fn plan_file() -> SessionEvent {
        SessionEvent::PlanFile {
            path: Some(PATH.into()),
            shown: true,
            content: Some(TEXT.into()),
        }
    }

    fn shell_command() -> Command {
        Command::Shell {
            command: TEXT.into(),
            hide_from_model: true,
        }
    }

    fn reload() -> Command {
        Command::Reload { force: true }
    }

    fn shell_started() -> ShellUpdate {
        ShellUpdate::Started {
            command: TEXT.into(),
            hide_from_model: true,
            after: Some(message()),
        }
    }

    fn shell_end() -> ShellEnd {
        ShellEnd {
            status: ToolStatus::Error,
            message: Some(TEXT.into()),
        }
    }

    fn quota_limit() -> QuotaLimit {
        QuotaLimit {
            label: TEXT.into(),
            percentage: Some(42),
            reset_at: Some(1_700_000_000_000),
            detail: Some(TEXT.into()),
        }
    }

    fn model_spend() -> ModelSpend {
        ModelSpend {
            model: MODEL.into(),
            input_tokens: 100,
            output_tokens: 20,
            total_tokens: 170,
            spend_microdollars: 2_330_000,
        }
    }

    fn quota_ready() -> QuotaState {
        QuotaState::Ready {
            plan: Some(TEXT.into()),
            limits: vec![quota_limit()],
            models_today: vec![model_spend()],
        }
    }

    fn provider_quota() -> ProviderQuota {
        ProviderQuota {
            provider: LOGIN_PROVIDER.into(),
            state: quota_ready(),
        }
    }

    fn permission_rule() -> PermissionRule {
        PermissionRule {
            layer: RuleLayer::Project,
            tool: TOOL.into(),
            scope: Some(TEXT.into()),
            effect: RuleEffect::Allow,
        }
    }

    fn permission_rules() -> PermissionRules {
        PermissionRules {
            rules: vec![permission_rule()],
            project_read_only: true,
            error: Some(TEXT.into()),
        }
    }

    fn mcp_servers() -> SessionEvent {
        SessionEvent::Mcp {
            servers: vec![mcp_server()],
            error: Some(TEXT.into()),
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
            spans: vec![styled_span()],
            layout: None,
        }
    }

    fn markdown_line() -> StyledLine {
        StyledLine {
            layout: Some(LineLayout::Markdown {
                lines: 1,
                max_width: Some(80),
            }),
            ..styled_line()
        }
    }

    fn float_options() -> FloatOptions {
        FloatOptions {
            width: FloatSize::Percent { n: 60 },
            height: FloatSize::Cells { n: 10 },
            row: Some(-1),
            col: Some(2),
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

    fn file_context() -> FileContext {
        FileContext {
            path: PATH.into(),
            old_text: Some(TEXT.into()),
        }
    }

    fn permission_ask() -> PermissionAsk {
        PermissionAsk {
            tool_call: call(),
            tool: TOOL.into(),
            raw_input: json!({ "command": TEXT }),
            scopes: vec![TEXT.into()],
            reason: Some(TEXT.into()),
            file_context: Some(file_context()),
            project_answers: ProjectAnswers::SessionUntilTrusted,
        }
    }

    fn question_option() -> QuestionOption {
        QuestionOption {
            label: TEXT.into(),
            description: TEXT.into(),
        }
    }

    fn question() -> Question {
        Question {
            question: TEXT.into(),
            header: TEXT.into(),
            options: vec![question_option()],
            multi_select: true,
        }
    }

    fn sequenced() -> Sequenced {
        Sequenced {
            seq: Seq(7),
            origin: Some(origin()),
            by: Some(subscription()),
            event: SessionEvent::ReplayComplete,
        }
    }

    fn tool_part() -> ToolPart {
        ToolPart {
            id: ITEM.into(),
            name: TEXT.into(),
            tool: TOOL.into(),
            status: ToolStatus::Done,
        }
    }

    fn tool_output() -> ToolOutput {
        ToolOutput {
            text: TEXT.into(),
            content: Some(ToolContent::Diff {
                path: PATH.into(),
                old_text: None,
                new_text: TEXT.into(),
                summary: TEXT.into(),
            }),
            instructions: vec![instruction_file()],
            images: vec![image()],
        }
    }

    fn tool_call() -> ToolCall {
        ToolCall {
            id: call(),
            tool: TOOL.into(),
            status: ToolStatus::Done,
            summary: Some(TEXT.into()),
            raw_input: Some(json!({ "command": TEXT })),
            annotation: Some(TEXT.into()),
            allowed_by: Some(PLUGIN.into()),
            written_path: Some(PATH.into()),
            backgrounded: true,
            parts: vec![tool_part()],
            output: Some(Arc::new(tool_output())),
            header: Some(styled_line()),
            duration_ms: Some(1500),
            moved_at: Some(1_700_000_000_000),
            ended_at: Some(1_700_000_060_000),
        }
    }

    fn subagent() -> SessionEvent {
        SessionEvent::Subagent {
            origin: origin(),
            name: TOOL.into(),
            prompt: Some(TEXT.into()),
            model: Some(MODEL.into()),
            parent_call: Some(call()),
            options: Some(subagent_options()),
            started_at: 1_700_000_000_000,
            context_tokens: Some(1000),
            ended: Some(subagent_end()),
            plugin: Some(PLUGIN.into()),
        }
    }

    fn grep_line() -> GrepLine {
        GrepLine {
            line: 3,
            text: TEXT.into(),
            is_match: true,
            cut: false,
        }
    }

    fn grep_file() -> GrepFile {
        GrepFile {
            path: PATH.into(),
            groups: vec![vec![grep_line()]],
        }
    }

    fn background_task() -> BackgroundTask {
        BackgroundTask {
            call: call(),
            tool: TOOL.into(),
            name: TEXT.into(),
            status: ToolStatus::Running,
            started_at: 1_700_000_000_000,
        }
    }

    fn queue_item() -> QueueItem {
        QueueItem {
            id: item(),
            by: Some(subscription()),
            work: QueuedWork::Prompt {
                input: input(),
                mode: Mode::Build,
                workflow: false,
                command: None,
            },
            steer: true,
        }
    }

    fn session_config() -> SessionConfig {
        SessionConfig {
            model: MODEL.into(),
            mode: Mode::Plan {
                path: Some(PATH.into()),
            },
            thinking: Some(THINKING.into()),
            fast: false,
            yolo: true,
            workflow: true,
            context_window: Some(100_000),
        }
    }

    fn command_info() -> CommandInfo {
        CommandInfo {
            name: COMMAND.into(),
            description: TEXT.into(),
            hint: Some(TEXT.into()),
            plugin: Some(PLUGIN.into()),
            max_args: Some(1),
        }
    }

    fn hint() -> Hint {
        Hint {
            plugin: PLUGIN.into(),
            session: Some(session()),
            keys: vec![key_hint()],
        }
    }

    fn segment() -> Segment {
        Segment {
            plugin: PLUGIN.into(),
            id: TEXT.into(),
            session: Some(session()),
            text: TEXT.into(),
            style: STYLE.into(),
        }
    }

    fn mcp_server() -> McpServer {
        McpServer {
            name: PLUGIN.into(),
            status: McpStatus::Connected {
                tools: 3,
                prompts: 2,
            },
            transport: Some(TEXT.into()),
        }
    }

    fn attached_client() -> AttachedClient {
        AttachedClient {
            subscription: subscription(),
            subscriber: subscriber(),
        }
    }

    fn subagent_options() -> SubagentOptions {
        SubagentOptions {
            thinking: THINKING.into(),
            fast: true,
        }
    }

    fn subagent_end() -> SubagentEnd {
        SubagentEnd {
            status: SubagentStatus::Done,
            summary: Some(TEXT.into()),
            ended_at: Some(1_700_000_060_000),
        }
    }

    fn failure() -> Failure {
        Failure {
            message: TEXT.into(),
            kind: FailureKind::Auth,
        }
    }

    fn login_provider() -> LoginProvider {
        LoginProvider {
            id: LOGIN_PROVIDER.into(),
            name: LOGIN_NAME.into(),
        }
    }

    fn login_page() -> LoginPage {
        LoginPage {
            url: URL.into(),
            code: Some(TEXT.into()),
            paste: true,
        }
    }

    fn resume_point() -> ResumePoint {
        ResumePoint {
            epoch: LogEpoch(EPOCH.into()),
            seq: Seq(7),
        }
    }

    fn subscribe_request() -> SubscribeRequest {
        SubscribeRequest {
            session: session(),
            subscriber: subscriber(),
            resume: Some(resume_point()),
            rebind: Some(subscription()),
        }
    }

    fn host_info() -> HostInfo {
        HostInfo {
            version: CLIENT_VERSION.into(),
            features: BTreeMap::from([(FEATURE.into(), 1)]),
            logins: vec![login_provider()],
            message_format: 3,
            trusted: Some(true),
        }
    }

    fn session_info() -> SessionInfo {
        SessionInfo {
            id: session(),
            cwd: CWD.into(),
            history_cwd: Some(PATH.into()),
            host: host_info(),
        }
    }

    fn list_filter() -> ListFilter {
        ListFilter {
            cwd: Some(CWD.into()),
            live_only: true,
        }
    }

    fn session_summary() -> SessionSummary {
        SessionSummary {
            id: session(),
            cwd: CWD.into(),
            title: Some(TEXT.into()),
            updated_at: Some(1_700_000_000_000),
            state: Some(LiveState::Unreachable),
            needs_input: true,
        }
    }

    fn styled_span() -> StyledSpan {
        StyledSpan {
            text: TEXT.into(),
            style: SpanStyle::Named { name: STYLE.into() },
        }
    }

    fn float_patch() -> FloatPatch {
        FloatPatch {
            width: Some(FloatSize::Cells { n: 40 }),
            height: Some(FloatSize::Percent { n: 50 }),
            row: Some(1),
            col: Some(2),
            anchor: Some(FloatAnchor::Nw),
            border: Some(FloatBorder::Single),
            title: Some(TEXT.into()),
            title_pos: Some(TitlePos::Left),
            footer: Some(vec![key_hint()]),
            zindex: Some(60),
            cursor_line: Some(false),
            reserved_top: Some(2),
            reserved_bottom: Some(1),
            split: Some(FloatSplit::Below),
            order: Some(10),
            visible: Some(false),
            needs_input: Some(true),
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
                    id: None,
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
                ApiError::Incompatible { message: TEXT.into() },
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
                RejectCode::StillRunning,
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
                BackgroundMode::Wake,
            ],
            QuestionMode as "question_mode" => [QuestionMode::Excluded, QuestionMode::Ask],
            Ask as "ask" => [
                Ask::Permission(Box::new(permission_ask())),
                Ask::Question { questions: vec![question()], tool_call: Some(call()) },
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
                UiRequest::KeybindDone { ticket: 9 },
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
            LineLayout as "line_layout" => [
                LineLayout::Markdown { lines: 3, max_width: Some(80) },
                LineLayout::Fold { lines: 3, max_lines: 2, open_lines: Some(9), tail: true, dropped: 4 },
            ],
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
                Command::QueueMove { item: item(), before: Some(QueueItemId(SECOND_ITEM.into())) },
                Command::Steer { input: input() },
                Command::EndInput,
                Command::Cancel { target: CancelTarget::All },
                Command::Answer { ask: ask_id(), answer: AskAnswer::Dismissed },
                Command::Config { change: ConfigChange::Fast { on: true } },
                set_draft(Some(DraftWriters::Agent)),
                set_draft(None),
                Command::SetTitle { title: TEXT.into() },
                Command::SetCwd { cwd: CWD.into() },
                set_plan_file(),
                Command::SetPlanFile { path: None, shown: false },
                Command::Rewind { to: cursor() },
                Command::Compact { instructions: Some(TEXT.into()) },
                Command::Background { call: call() },
                Command::TaskStop { call: call() },
                Command::TaskForget { call: call(), part: Some(ITEM.into()) },
                Command::TaskForget { call: call(), part: None },
                Command::HoldWakes { on: true },
                Command::SubagentSend { child: SessionId(CHILD.into()), input: input() },
                Command::Btw { id: btw_id(), question: TEXT.into() },
                shell_command(),
                Command::Shell { command: TEXT.into(), hide_from_model: false },
                reload(),
                Command::Reload { force: false },
                Command::ReadQuota,
                Command::ReadPermissionRules,
                Command::RemovePermissionRule { rule: Box::new(permission_rule()) },
                Command::McpToggle { server: PLUGIN.into(), enabled: false },
                Command::Ui { event: UiEvent::Closed { win: WinId(3) } },
                Command::Attend { attendance: Attendance::Unattended, asks: ask_kinds() },
            ],
            DraftWriters as "draft_writers" => [DraftWriters::Agent, DraftWriters::Unvouched],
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
                CancelTarget::Shell { id: shell_id() },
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
                    spent: totals(),
                },
                SessionEvent::MessageChunk { message: message(), kind: ChunkKind::Text, delta: TEXT.into() },
                SessionEvent::MessageCommitted(committed()),
                SessionEvent::ToolCall { call: tool_call() },
                SessionEvent::ToolBody { call: call(), body: ToolBodyPatch::Replace { head: 1, lines: vec![styled_line()] } },
                SessionEvent::PartBody {
                    call: call(),
                    part: ITEM.into(),
                    body: ToolBodyPatch::Append { lines: vec![styled_line()] },
                },
                SessionEvent::ToolMovable { call: call(), movable: true },
                SessionEvent::Ask {
                    id: ask_id(),
                    ask: Ask::Trust { path: CWD.into(), present: vec![GATED_FILE.into()], added: Vec::new() },
                },
                SessionEvent::AskResolved { id: ask_id(), resolver: AskResolver::Timeout },
                SessionEvent::Retry { attempt: 1, delay_ms: 500, message: TEXT.into() },
                SessionEvent::Steered { kind: SteerKind::Continued, text: TEXT.into(), item: Some(item()) },
                SessionEvent::Observation {
                    text: TEXT.into(),
                    detail: Some(TEXT.into()),
                    markdown: true,
                    end: Some(TaskEnd::Finished),
                },
                SessionEvent::PromptProgress { processed: 10, total: 20, cache: 5 },
                SessionEvent::Background { tasks: vec![background_task()] },
                SessionEvent::TaskForgotten { call: call(), part: Some(ITEM.into()) },
                SessionEvent::TaskForgotten { call: call(), part: None },
                SessionEvent::Queue { items: vec![queue_item()] },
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
                plan_file(),
                SessionEvent::PlanFile { path: None, shown: false, content: None },
                SessionEvent::Config { config: session_config() },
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
                SessionEvent::Hints { hints: vec![hint()], segments: vec![segment()] },
                SessionEvent::Title { title: TEXT.into() },
                SessionEvent::Cwd { cwd: CWD.into() },
                draft(Some(DraftWriters::Unvouched)),
                draft(None),
                mcp_servers(),
                SessionEvent::Mcp { servers: vec![McpServer { transport: None, ..mcp_server() }], error: None },
                SessionEvent::Btw { id: btw_id(), update: BtwUpdate::Done },
                SessionEvent::Shell { id: shell_id(), update: ShellUpdate::Ended(shell_end()) },
                SessionEvent::Quota { providers: vec![provider_quota()] },
                SessionEvent::PermissionRules(permission_rules()),
                SessionEvent::Clients { clients: vec![attached_client()] },
                SessionEvent::Models { models: vec![ModelInfo { spec: MODEL.into() }] },
                SessionEvent::Tools { tools: vec![ToolInfo { name: TOOL.into() }] },
                subagent(),
                SessionEvent::Compaction { stage: CompactionStage::Started { auto: true } },
                SessionEvent::HistoryReset { keep_through: Some(message()), messages: vec![committed()] },
                SessionEvent::ReplayComplete,
                SessionEvent::SessionEnded {
                    reason: EndReason::Failed,
                    failure: Some(failure()),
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
                RunOutcome::Error(failure()),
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
                ToolContent::GrepResult { files: vec![grep_file()] },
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
                ToolBodyPatch::Splice { head: 1, start: 2, end: 4, lines: vec![styled_line()] },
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
                McpStatus::Connected { tools: 3, prompts: 2 },
                McpStatus::Failed { error: TEXT.into() },
                McpStatus::Disabled,
                McpStatus::NeedsAuth,
            ],
            BtwUpdate as "btw_update" => [
                BtwUpdate::Asked { question: TEXT.into() },
                BtwUpdate::Chunk { kind: ChunkKind::Thinking, delta: TEXT.into() },
                BtwUpdate::Done,
                BtwUpdate::Failed { message: TEXT.into() },
            ],
            ShellUpdate as "shell_update" => [
                shell_started(),
                ShellUpdate::Started { command: TEXT.into(), hide_from_model: false, after: None },
                ShellUpdate::Output { delta: TEXT.into() },
                ShellUpdate::Ended(shell_end()),
            ],
            QuotaState as "quota_state" => [
                QuotaState::Loading,
                quota_ready(),
                QuotaState::Ready { plan: None, limits: Vec::new(), models_today: Vec::new() },
                QuotaState::Unsupported,
                QuotaState::Failed { message: TEXT.into() },
            ],
            RuleLayer as "rule_layer" => [RuleLayer::Session, RuleLayer::Project, RuleLayer::Global],
            RuleEffect as "rule_effect" => [RuleEffect::Allow, RuleEffect::Deny],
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
            FailureKind as "failure_kind" => [FailureKind::Auth, FailureKind::Other],
        }
        structs {
            PermissionAsk => [
                permission_ask(),
                PermissionAsk { reason: None, file_context: None, ..permission_ask() },
            ],
            FileContext => [file_context(), FileContext { old_text: None, ..file_context() }],
            Question => [question()],
            QuestionOption => [question_option()],
            AskKinds => [ask_kinds(), AskKinds::default()],
            PromptInput => [input(), PromptInput { images: Vec::new(), ..input() }],
            Image => [image()],
            Cursor => [cursor()],
            Sequenced => [sequenced(), Sequenced { origin: None, by: None, ..sequenced() }],
            Origin => [origin()],
            CommittedMessage => [committed_image()],
            ToolCall => [
                tool_call(),
                ToolCall {
                    summary: None,
                    raw_input: None,
                    annotation: None,
                    allowed_by: None,
                    written_path: None,
                    output: None,
                    header: None,
                    duration_ms: None,
                    moved_at: None,
                    ended_at: None,
                    ..tool_call()
                },
            ],
            ToolOutput => [
                tool_output(),
                ToolOutput { content: None, instructions: Vec::new(), images: Vec::new(), ..tool_output() },
            ],
            InstructionFile => [instruction_file()],
            GrepFile => [grep_file()],
            GrepLine => [grep_line()],
            ToolPart => [tool_part()],
            BackgroundTask => [background_task()],
            QueueItem => [queue_item(), QueueItem { by: None, steer: false, ..queue_item() }],
            PlanEntry => [plan_entry()],
            SessionConfig => [
                session_config(),
                SessionConfig { thinking: None, context_window: None, ..session_config() },
            ],
            AttachedClient => [attached_client()],
            ModelInfo => [ModelInfo { spec: MODEL.into() }],
            ToolInfo => [ToolInfo { name: TOOL.into() }],
            CommandInfo => [
                command_info(),
                CommandInfo { hint: None, plugin: None, max_args: None, ..command_info() },
            ],
            McpServer => [mcp_server(), McpServer { transport: None, ..mcp_server() }],
            ShellEnd => [shell_end(), ShellEnd { message: None, ..shell_end() }],
            ProviderQuota => [provider_quota()],
            QuotaLimit => [
                quota_limit(),
                QuotaLimit { percentage: None, reset_at: None, detail: None, ..quota_limit() },
            ],
            ModelSpend => [model_spend()],
            PermissionRules => [permission_rules(), PermissionRules { error: None, ..permission_rules() }],
            PermissionRule => [permission_rule(), PermissionRule { scope: None, ..permission_rule() }],
            SubagentOptions => [subagent_options()],
            SubagentEnd => [subagent_end(), SubagentEnd { summary: None, ended_at: None, ..subagent_end() }],
            Failure => [failure()],
            LoginProvider => [login_provider()],
            LoginRequest => [
                LoginRequest { provider: LOGIN_PROVIDER.into(), cwd: Some(CWD.into()) },
                LoginRequest { provider: LOGIN_PROVIDER.into(), cwd: None },
            ],
            LoginPage => [login_page(), LoginPage { code: None, ..login_page() }],
            StartConfig => [start_config(), StartConfig::default()],
            NameValue => [name_value(KEY)],
            SubscribeRequest => [
                subscribe_request(),
                SubscribeRequest { resume: None, rebind: None, ..subscribe_request() },
            ],
            ResumePoint => [resume_point()],
            SessionInfo => [session_info(), SessionInfo { history_cwd: None, ..session_info() }],
            HostInfo => [
                host_info(),
                HostInfo { logins: Vec::new(), trusted: None, ..host_info() },
            ],
            ListFilter => [list_filter(), ListFilter::default()],
            SessionSummary => [
                session_summary(),
                SessionSummary { title: None, updated_at: None, state: None, ..session_summary() },
            ],
            SessionTotals => [totals(), SessionTotals { cost: None, list_cost: None, ..totals() }],
            TokenUsage => [totals().usage],
            Subscriber => [subscriber()],
            ClientInfo => [subscriber().client],
            Policy => [policy()],
            ExcludedTools => [policy().tools],
            UiCallId => [UiCallId(2)],
            UiSupport => [subscriber().ui, UiSupport::default()],
            FloatOptions => [float_options(), FloatOptions { row: None, col: None, ..float_options() }],
            FloatPatch => [float_patch(), FloatPatch::default()],
            KeyHint => [key_hint()],
            StyledLine => [styled_line(), markdown_line()],
            StyledSpan => [styled_span()],
            Hint => [hint(), Hint { session: None, ..hint() }],
            Segment => [segment(), Segment { session: None, ..segment() }],
            Keymap => [keymap(), Keymap { buf: None, ..keymap() }],
            Viewport => [Viewport { scroll_top: 10, line_count: 200, height: 40, auto_scroll: false }],
            SessionId => [session()],
            MessageId => [message()],
            RunId => [run()],
            ToolCallId => [call()],
            QueueItemId => [item()],
            AskId => [ask_id()],
            BufId => [BufId(1)],
            WinId => [WinId(3)],
            BtwId => [btw_id()],
            ShellId => [shell_id()],
            CommandKey => [CommandKey(ITEM.into())],
            Seq => [Seq(7)],
            LogEpoch => [LogEpoch(EPOCH.into())],
            SubscriptionId => [subscription()],
        }
    }

    fn round_trip<T: Serialize + DeserializeOwned + PartialEq + Debug>(value: &T) -> Value {
        let json = serde_json::to_value(value).unwrap();
        let decoded: T = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(&decoded, value);
        assert_eq!(serde_json::to_value(&decoded).unwrap(), json);
        json
    }

    /// An older host sends none of `fields`. A newer build reads that and
    /// writes it back unchanged.
    fn reads_without<T: Serialize + DeserializeOwned + PartialEq + Debug>(
        value: &T,
        fields: &[&str],
    ) {
        let mut raw = serde_json::to_value(value).unwrap();
        for field in fields {
            let sent = raw.as_object_mut().and_then(|raw| raw.remove(*field));
            assert!(sent.is_some(), "{field} is on the wire when set");
        }
        let decoded: T = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(serde_json::to_value(&decoded).unwrap(), raw);
    }

    #[test_case(|| reads_without(&tool_call(), &["header", "duration_ms", "moved_at", "ended_at"]) ; "tool_call")]
    #[test_case(|| reads_without(&tool_output(), &["instructions", "images"]) ; "tool_output")]
    #[test_case(|| reads_without(&subagent(), &["plugin"]) ; "subagent")]
    #[test_case(|| reads_without(&subagent_end(), &["ended_at"]) ; "subagent_end")]
    #[test_case(|| reads_without(&markdown_line(), &["layout"]) ; "styled_line")]
    #[test_case(|| reads_without(&draft(Some(DraftWriters::Agent)), &["writers"]) ; "draft")]
    #[test_case(|| reads_without(&set_draft(Some(DraftWriters::Agent)), &["writers"]) ; "set_draft")]
    #[test_case(|| reads_without(&set_plan_file(), &["path", "shown"]) ; "set_plan_file")]
    #[test_case(|| reads_without(&plan_file(), &["content"]) ; "plan_file")]
    #[test_case(|| reads_without(&mcp_server(), &["transport"]) ; "mcp_server")]
    #[test_case(|| reads_without(&mcp_servers(), &["error"]) ; "mcp")]
    #[test_case(|| reads_without(&shell_command(), &["hide_from_model"]) ; "shell")]
    #[test_case(|| reads_without(&reload(), &["force"]) ; "reload")]
    fn an_older_host_leaves_added_fields_out(check: fn()) {
        check();
    }

    /// What a build without the fields added since makes of them: it reads
    /// past a field it does not know, at `at` in the value, and keeps the rest.
    fn reads_past_a_newer_field<T: Serialize + DeserializeOwned + PartialEq + Debug>(
        value: &T,
        at: &str,
    ) {
        let mut raw = serde_json::to_value(value).unwrap();
        raw.pointer_mut(at).unwrap()[FUTURE_FIELD] = json!(TEXT);
        assert_eq!(serde_json::from_value::<T>(raw).unwrap(), *value);
    }

    #[test_case(|| reads_past_a_newer_field(&tool_output(), "") ; "tool_output")]
    #[test_case(|| reads_past_a_newer_field(&subagent_end(), "") ; "subagent_end")]
    #[test_case(|| reads_past_a_newer_field(&styled_line(), "") ; "styled_line")]
    #[test_case(|| reads_past_a_newer_field(&committed_image(), IMAGE_BLOCK) ; "image_block")]
    #[test_case(|| reads_past_a_newer_field(&draft(None), "") ; "draft")]
    #[test_case(|| reads_past_a_newer_field(&set_draft(None), "") ; "set_draft")]
    #[test_case(|| reads_past_a_newer_field(&plan_file(), "") ; "plan_file")]
    #[test_case(|| reads_past_a_newer_field(&mcp_servers(), "/servers/0/status") ; "mcp_status")]
    #[test_case(|| reads_past_a_newer_field(&Command::ReadQuota, "") ; "a_command_of_no_fields")]
    fn an_older_client_ignores_added_fields(check: fn()) {
        check();
    }

    /// It says nothing of prompts, which reads as none.
    #[test]
    fn an_older_host_counts_only_the_tools_of_an_mcp_server() {
        let raw = json!({ TAG: "connected", "tools": 3 });
        let read: McpStatus = serde_json::from_value(raw).unwrap();
        let expected = McpStatus::Connected {
            tools: 3,
            prompts: 0,
        };
        assert_eq!(read, expected);
    }

    fn encoded<T: Examples>() -> Vec<Value> {
        T::examples().iter().map(round_trip).collect()
    }

    fn wire_round_trip<T: Examples>() {
        let encoded = encoded::<T>();
        let mut tags: Vec<Option<&str>> = encoded.iter().map(tag).collect();
        tags.dedup();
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

    /// The serde types the crate's source declares, each with the examples it
    /// needs: `None` for an enum, which `wire_round_trip` holds to every
    /// variant, and for a struct one, plus a minimal one if a field is
    /// optional. Read from the source, so no list of them can go stale.
    fn declared_wire_types() -> BTreeMap<String, Option<usize>> {
        let mut types = BTreeMap::new();
        let mut dirs = vec![PathBuf::from(SOURCE_DIR)];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|ext| ext == SOURCE_EXTENSION) {
                    scan_wire_types(&fs::read_to_string(path).unwrap(), &mut types);
                }
            }
        }
        types
    }

    /// A type a `macro_rules!` declares at `$name` is named by each call of
    /// that macro, like the ids of `id!`.
    fn scan_wire_types(source: &str, types: &mut BTreeMap<String, Option<usize>>) {
        let lines: Vec<&str> = source.lines().map(str::trim).collect();
        let mut type_macros = Vec::new();
        let mut current_macro = "";
        let mut attributes = String::new();
        let mut open_brackets = 0;
        for (at, line) in lines.iter().enumerate() {
            if let Some(rest) = line.strip_prefix(MACRO_DEFINITION) {
                current_macro = ident(rest);
            }
            if open_brackets > 0 || line.starts_with(ATTRIBUTE) {
                open_brackets += line.matches('[').count();
                open_brackets -= line.matches(']').count();
                attributes.push_str(line);
                continue;
            }
            if line.is_empty() || line.starts_with(COMMENT) {
                continue;
            }
            let derives_serde = SERDE_DERIVES
                .iter()
                .any(|derive| attributes.contains(derive));
            if let Some((kind, name)) = declared_item(line)
                && derives_serde
            {
                let examples = (kind == STRUCT).then(|| {
                    let body_len = lines[at..].iter().position(|body_line| *body_line == "}");
                    let end = if line.ends_with('{') {
                        body_len.map_or(at, |len| at + len)
                    } else {
                        at
                    };
                    let optional = lines[at..=end]
                        .iter()
                        .filter(|body_line| !body_line.starts_with(COMMENT))
                        .chain([&attributes.as_str()])
                        .any(|text| {
                            OPTIONAL_FIELD_MARKERS
                                .iter()
                                .any(|marker| text.contains(marker))
                        });
                    1 + usize::from(optional)
                });
                if name.starts_with(MACRO_VARIABLE) {
                    type_macros.push((current_macro, examples));
                } else {
                    types.insert(name.to_owned(), examples);
                }
            } else if line.starts_with(IMPL)
                && let Some((_, rest)) = SERDE_IMPLS
                    .iter()
                    .find_map(|serde_impl| line.split_once(serde_impl))
                && !rest.starts_with(MACRO_VARIABLE)
            {
                types.entry(ident(rest).to_owned()).or_insert(None);
            }
            attributes.clear();
        }
        for (macro_name, examples) in type_macros {
            let call = format!("{macro_name}!");
            for (at, line) in lines.iter().enumerate() {
                let Some(arguments) = line.strip_prefix(&call) else {
                    continue;
                };
                let name = [arguments.trim_start_matches(['(', '{', '['])]
                    .into_iter()
                    .chain(lines[at + 1..].iter().copied())
                    .find(|argument| !argument.is_empty() && !argument.starts_with(COMMENT))
                    .map(ident)
                    .unwrap();
                types.insert(name.to_owned(), examples);
            }
        }
    }

    fn declared_item(line: &str) -> Option<(&str, &str)> {
        let mut words = line
            .split_whitespace()
            .skip_while(|word| word.starts_with(VISIBILITY));
        let kind = words.next().filter(|kind| [STRUCT, ENUM].contains(kind))?;
        Some((kind, ident(words.next()?)))
    }

    fn ident(text: &str) -> &str {
        let text = text.trim_start();
        let end = text
            .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == MACRO_VARIABLE))
            .unwrap_or(text.len());
        &text[..end]
    }

    #[test]
    fn catalog_lists_every_wire_type() {
        let listed: BTreeMap<String, usize> = catalog()
            .into_iter()
            .map(|(name, examples)| (name.to_owned(), examples.len()))
            .collect();
        let declared: BTreeMap<String, usize> = declared_wire_types()
            .into_iter()
            .map(|(name, examples)| {
                let examples = examples.or_else(|| listed.get(&name).copied());
                (name, examples.unwrap_or_default())
            })
            .collect();
        assert_eq!(listed, declared);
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

    /// A person learns which side lacks the feature. A host that never said
    /// its version gets the plain refusal.
    #[test_case(CLIENT_VERSION, true ; "a_host_that_named_its_version")]
    #[test_case("", false ; "a_host_of_no_version")]
    fn a_missing_feature_names_the_host_version(version: &str, named: bool) {
        let host = HostInfo {
            version: version.into(),
            ..HostInfo::default()
        };
        let missing = ApiError::Unsupported {
            feature: FEATURE.into(),
        };

        let told = missing.describe(&host);

        let expected = format!("{FEATURE} {NOT_SUPPORTED_BY_HOST} v{CLIENT_VERSION}");
        assert_eq!(told == expected, named, "{told}");
        assert!(told.contains(FEATURE), "{told}");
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
