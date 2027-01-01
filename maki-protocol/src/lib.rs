//! The contract between a session host and its frontends. It is plain data
//! that can cross a wire, so no channel, closure or pointer. Both sides speak
//! the same schema, so what one of them cannot read is an error (decision 2).
//! An immutable `Arc` around our own data is allowed: it saves copies in the
//! process and does not show on the wire (decision 18). Nine types of others
//! cross as they are: `Message`, `ToolOutput`, `TaskEnd`, `ImageMediaType` and
//! `StoredWriters`, which are on disk already, `StopReason`, `SnapshotLine`,
//! `FloatConfig` and `PickList`. The schema test has a sample of each kind of all
//! but `Message`, which follows its own `LOG_FORMAT_VERSION` rule.
//!
//! Beside it is what each client that stays builds on it: the fold, [`SessionView`], and the
//! list of what it sent, [`Outbox`].

mod ask;
mod command;
mod event;
mod ids;
pub mod outbox;
mod plain;
mod session;
mod tasks;
mod terminal;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod ui;
mod view;

pub use ask::{
    Ask, AskAnswer, AskKinds, AskResolver, PermissionAnswer, PermissionAsk, ProjectAnswers,
    Question, QuestionOption,
};
pub use command::{
    CancelTarget, Command, ConfigChange, Cursor, CursorSide, Draft, Image, Mode, PlanAct,
    PromptInput, TEXT_GAP, last_cut,
};
pub use event::{
    AttachedClient, BackgroundTask, BtwUpdate, ChunkKind, CommandInfo, CommittedMessage,
    CompactionStage, DoneReason, DropReason, EndReason, Failure, FailureKind, Location, McpServer,
    McpStatus, ModelInfo, ModelList, ModelProvider, ModelSpend, Origin, PermissionRule,
    PermissionRules, PlanOffer, ProviderQuota, ProviderState, QueueItem, QueuedWork, QuotaLimit,
    QuotaState, RuleEffect, RuleLayer, RunCause, RunOutcome, Sequenced, SessionConfig,
    SessionEvent, ShellEnd, ShellUpdate, SpentOn, SteerKind, Subagent, SubagentEnd,
    SubagentOptions, SubagentStatus, ToolBodyPatch, ToolCall, ToolInfo, ToolPart, ToolStatus,
    Unread, Waiting, splice_lines,
};
pub use ids::{
    AskId, BtwId, CommandKey, LogEpoch, MessageId, QueueItemId, RunId, Seq, SessionId, ShellId,
    SubscriptionId, ToolCallId, UiCallId, WinId,
};
pub use outbox::{HostLink, LinkState, Outbox, SameProcess, is_for_a_plugin, is_unanswered};
pub use plain::{plain_line, plain_text};
pub use session::{
    ApiError, BackgroundMode, ClientInfo, ClientKind, CommandAck, Ending, EventStream,
    ExcludedTools, FileSearch, FoundFiles, HostInfo, ListFilter, LiveState, McpServerConfig,
    Mention, NOT_SUPPORTED_BY_HOST, NameValue, Offer, Offers, OpenSession, Policy, QuestionMode,
    RejectCode, ResumePoint, SessionApi, SessionInfo, SessionSummary, SessionTotals, StartConfig,
    SubscribeRequest, Subscriber, Subscription, TokenUsage, TrustGrant, feature,
};
pub use tasks::{Task, TaskOwner, TaskStatus, is_wrapper, moves_tasks, part_task_id};
pub use terminal::{
    Bytes, OpenTerminal, Terminal, TerminalEnd, TerminalInput, TerminalOutput, TerminalProgram,
    TerminalSize,
};
pub use ui::{
    OpenPick, OpenWindow, PendingCall, UiAnswer, UiAsk, UiBinding, UiEvent, UiInput, UiKey, UiLists,
};
pub use view::{
    CallBody, CallState, Chunk, ContextFill, Encoder, PendingAsk, PlanFile, RunEnd, RunRecord,
    SessionView, ShellRun, StreamingMessage, ThreadView,
};

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fmt::Debug;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;

    use maki_agent::float::{Anchor, Border, Dimension, FloatConfig, Split, TitlePos};
    use maki_agent::pick::{
        PickDid, PickKey, PickList, PickPatch, PickRow, RowId, RowSplice, Then,
    };
    use maki_agent::{
        DefaultColor, GrepFileEntry, GrepLine, GrepMatchGroup, InlineStyle, InstructionBlock,
        LineLayout, SnapshotLine, SnapshotSpan, SpanColor, SpanStyle, TextOutput, TodoItem,
        TodoPriority, TodoStatus, ToolOutput,
    };
    use maki_providers::{ContentBlock, ImageMediaType, Message, StopReason, TaskEnd};
    use maki_storage::sessions::StoredWriters;
    use serde::Serialize;
    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};
    use test_case::test_case;

    use super::*;

    const TAG: &str = "type";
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
    const ASK: &str = "a-1";
    const BTW: &str = "b-1";
    const SHELL: &str = "k-1";
    const WINDOW: &str = "w-1";
    const UI_CALL: &str = "c-1";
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
    const IMAGE_DATA: &str = "iVBORw0KGgo=";
    const CLIENT_NAME: &str = "maki";
    const CLIENT_VERSION: &str = "0.8.0";
    const PROMPT_TAG: &str = "prompt";
    const COMMAND_NAME: &str = "project:review";
    const KEY: &str = "<C-n>";
    const STYLE: &str = "keyword";
    const COMMAND: &str = "notify";
    const MCP_COMMAND: &str = "/usr/bin/mcp-server";
    const URL: &str = "https://mcp.example.com";
    const TERM: &str = "xterm-256color";
    const HEADER: &str = "Authorization";
    const LOGIN_PROVIDER: &str = "openai";
    const SOURCE_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
    const SOURCE_EXTENSION: &str = "rs";
    /// Where others declare the types that cross the wire as they are.
    const FOREIGN_SOURCES: [&str; 6] = [
        include_str!("../../maki-agent/src/buffer.rs"),
        include_str!("../../maki-agent/src/float.rs"),
        include_str!("../../maki-agent/src/pick.rs"),
        include_str!("../../maki-agent/src/tool_output.rs"),
        include_str!("../../maki-providers/src/types.rs"),
        include_str!("../../maki-storage/src/sessions.rs"),
    ];
    const TESTS: &str = "\n#[cfg(test)]\nmod ";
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

    trait Examples: Serialize + DeserializeOwned + PartialEq + Debug {
        /// Each variant in declaration order. One with serde defaults may
        /// follow its full example with a minimal one.
        fn examples() -> Vec<Self>;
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

    fn terminal_size() -> TerminalSize {
        TerminalSize {
            rows: 40,
            columns: 120,
        }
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

    fn window() -> WinId {
        WinId(WINDOW.into())
    }

    fn float_config() -> FloatConfig {
        FloatConfig {
            row: Some(-1),
            col: Some(2),
            title: TEXT.into(),
            footer: vec![(KEY.into(), TEXT.into())],
            ..FloatConfig::default()
        }
    }

    fn open_window() -> OpenWindow {
        OpenWindow {
            win: window(),
            to: Some(subscription()),
            focus: true,
            keys: vec![KEY.into()],
            bound: vec![ui_binding()],
            config: float_config(),
            lines: vec![styled_line()],
            cursor: Some(2),
        }
    }

    fn bare_window() -> OpenWindow {
        OpenWindow {
            win: window(),
            to: None,
            focus: false,
            keys: Vec::new(),
            bound: Vec::new(),
            config: float_config(),
            lines: Vec::new(),
            cursor: None,
        }
    }

    fn open_pick() -> OpenPick {
        OpenPick {
            win: window(),
            to: Some(subscription()),
            list: pick_list(),
        }
    }

    fn bare_pick() -> OpenPick {
        OpenPick {
            win: window(),
            to: None,
            list: PickList::default(),
        }
    }

    fn pending_call() -> PendingCall {
        PendingCall {
            call: ui_call(),
            to: subscription(),
            ask: show_task(),
        }
    }

    fn window_changed() -> UiEvent {
        UiEvent::Change {
            win: window(),
            bound: Some(vec![ui_binding()]),
            config: Some(float_config()),
            body: Some(ToolBodyPatch::Append {
                lines: vec![styled_line()],
            }),
            cursor: Some(2),
        }
    }

    fn flash(to: Option<SubscriptionId>) -> UiEvent {
        UiEvent::Flash {
            to,
            text: TEXT.into(),
        }
    }

    fn window_closed() -> UiInput {
        UiInput::Close { win: window() }
    }

    fn row_id() -> RowId {
        RowId {
            key: KEY.into(),
            nth: 1,
        }
    }

    fn pick_row() -> PickRow {
        PickRow {
            id: row_id(),
            label: TEXT.into(),
            icon: vec![styled_span()],
            detail: vec![styled_span()],
            elastic: Some(0),
            section: Some(TEXT.into()),
            section_detail: vec![styled_span()],
            depth: 1,
            locked: Some(TEXT.into()),
            confirm: vec![(KEY.into(), TEXT.into())],
        }
    }

    fn plain_row() -> PickRow {
        PickRow {
            id: RowId {
                key: KEY.into(),
                nth: 0,
            },
            label: TEXT.into(),
            icon: Vec::new(),
            detail: Vec::new(),
            elastic: None,
            section: None,
            section_detail: Vec::new(),
            depth: 0,
            locked: None,
            confirm: Vec::new(),
        }
    }

    fn pick_key() -> PickKey {
        PickKey {
            key: KEY.into(),
            then: Then::Stay,
            confirm: Some(TEXT.into()),
            prompt: Some(TEXT.into()),
        }
    }

    fn pick_list() -> PickList {
        PickList {
            title: TEXT.into(),
            footer: vec![(KEY.into(), TEXT.into())],
            notice: TEXT.into(),
            query: TEXT.into(),
            cursor: Some(row_id()),
            keys: vec![pick_key()],
            says_moves: true,
            rows: vec![pick_row()],
        }
    }

    fn row_splice() -> RowSplice {
        RowSplice {
            start: 1,
            end: 2,
            rows: vec![pick_row()],
        }
    }

    fn pick_patch() -> PickPatch {
        PickPatch {
            title: Some(TEXT.into()),
            footer: Some(vec![(KEY.into(), TEXT.into())]),
            notice: Some(TEXT.into()),
            cursor: Some(row_id()),
            rows: Some(row_splice()),
        }
    }

    fn picked() -> PickDid {
        PickDid::Key {
            key: KEY.into(),
            row: Some(row_id()),
            query: TEXT.into(),
            text: Some(TEXT.into()),
        }
    }

    fn ui_call() -> UiCallId {
        UiCallId(UI_CALL.into())
    }

    fn show_task() -> UiAsk {
        UiAsk::ShowTask { task: CALL.into() }
    }

    fn ui_binding() -> UiBinding {
        UiBinding {
            key: KEY.into(),
            normal: true,
            desc: TEXT.into(),
        }
    }

    fn ui_lists() -> UiLists {
        UiLists {
            keys: vec![ui_binding()],
            hints: vec![(TEXT.into(), STYLE.into())],
            segments: vec![(TEXT.into(), STYLE.into())],
        }
    }

    fn committed() -> CommittedMessage {
        CommittedMessage {
            id: message(),
            message: Message::user(TEXT.into()).into(),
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
                        source: image().into(),
                        tool_use_id: Some(CALL.into()),
                    },
                ]
                .into(),
                ..Message::default()
            }
            .into(),
        }
    }

    fn set_draft(writers: Option<StoredWriters>) -> Command {
        Command::SetDraft {
            text: TEXT.into(),
            writers,
        }
    }

    fn draft(writers: Option<StoredWriters>) -> SessionEvent {
        SessionEvent::Draft {
            text: TEXT.into(),
            writers,
        }
    }

    fn background() -> SessionEvent {
        SessionEvent::Background {
            tasks: vec![background_task()],
            wakes: true,
        }
    }

    fn plan_file() -> SessionEvent {
        SessionEvent::PlanFile {
            path: Some(PATH.into()),
            shown: true,
        }
    }

    fn shell_command() -> Command {
        Command::Shell {
            command: TEXT.into(),
            hide_from_model: true,
        }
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
            provider_name: Some(TEXT.into()),
            state: quota_ready(),
        }
    }

    fn model_info() -> ModelInfo {
        ModelInfo {
            spec: MODEL.into(),
            provider_name: Some(TEXT.into()),
            context_window: Some(200_000),
            levels: Some(vec![TEXT.into()]),
            fast: Some(true),
            images: Some(false),
        }
    }

    fn model_provider() -> ModelProvider {
        ModelProvider {
            provider: LOGIN_PROVIDER.into(),
            provider_name: Some(TEXT.into()),
            state: ProviderState::NoKey,
        }
    }

    fn model_list() -> ModelList {
        ModelList {
            models: vec![model_info()],
            providers: vec![model_provider()],
            is_loading: true,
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

    fn location() -> Location {
        Location {
            folder: CWD.into(),
            branch: Some(TEXT.into()),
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

    fn todo_item() -> TodoItem {
        TodoItem {
            content: TEXT.into(),
            status: TodoStatus::InProgress,
            priority: TodoPriority::High,
        }
    }

    fn instruction_block() -> InstructionBlock {
        InstructionBlock {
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

    fn spent_on() -> SpentOn {
        SpentOn {
            model: MODEL.into(),
            spent: totals(),
        }
    }

    fn styled_line() -> SnapshotLine {
        vec![styled_span()].into()
    }

    fn markdown_line() -> SnapshotLine {
        SnapshotLine {
            layout: Some(LineLayout::Markdown {
                lines: 1,
                max_width: Some(80),
            }),
            ..styled_line()
        }
    }

    fn ask_kinds() -> AskKinds {
        AskKinds {
            permission: true,
            question: true,
            auth: false,
        }
    }

    fn subscriber() -> Subscriber {
        Subscriber {
            asks: ask_kinds(),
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
            workflow: Some(true),
            yolo: Some(false),
            context_window: Some(100_000),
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

    fn permission_ask() -> PermissionAsk {
        PermissionAsk {
            tool_call: call(),
            tool: TOOL.into(),
            raw_input: json!({ "command": TEXT }),
            scopes: vec![TEXT.into()],
            reason: Some(TEXT.into()),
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

    fn text_output() -> TextOutput {
        TextOutput {
            text: TEXT.into(),
            instructions: Some(vec![instruction_block()]),
            state: Some(json!({ "command": TEXT })),
            loaded_tools: vec![TOOL.into()],
            images: vec![image().into()],
        }
    }

    fn tool_call() -> ToolCall {
        ToolCall {
            id: call(),
            tool: TOOL.into(),
            status: ToolStatus::Done,
            summary: Some(TEXT.into()),
            raw_input: Some(Arc::new(json!({ "command": TEXT }))),
            annotation: Some(TEXT.into()),
            allowed_by: Some(PLUGIN.into()),
            written_path: Some(PATH.into()),
            backgrounded: true,
            parts: vec![tool_part()],
            output: Some(Arc::new(ToolOutput::Plain(text_output()))),
            header: Some(styled_line()),
            duration_ms: Some(1500),
            moved_at: Some(1_700_000_000_000),
            ended_at: Some(1_700_000_060_000),
        }
    }

    fn subagent() -> Subagent {
        Subagent {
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
            line_nr: 3,
            text: TEXT.into(),
            is_match: true,
            cut: true,
        }
    }

    fn grep_group() -> GrepMatchGroup {
        GrepMatchGroup {
            lines: vec![grep_line()],
        }
    }

    fn grep_file() -> GrepFileEntry {
        GrepFileEntry {
            path: PATH.into(),
            groups: vec![grep_group()],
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
        }
    }

    fn unread() -> Unread {
        Unread {
            id: item(),
            text: TEXT.into(),
        }
    }

    fn session_config() -> SessionConfig {
        SessionConfig {
            model: MODEL.into(),
            mode: Mode::Plan {
                path: Some(PATH.into()),
            },
            thinking: Some(THINKING.into()),
            thinking_picked: true,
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
            max_args: Some(1),
            plugin: true,
        }
    }

    fn mention() -> Mention {
        Mention {
            session: SessionId(SESSION.into()),
            client: TEXT.into(),
            nth: 1,
            trigger: '@',
            start: 4,
        }
    }

    fn offers() -> Offers {
        Offers {
            max_items: 10,
            rows: vec![offer()],
            complete: true,
        }
    }

    fn offer() -> Offer {
        Offer {
            text: TEXT.into(),
            label: Some(TEXT.into()),
            above_files: true,
            stale: true,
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
            error: Some(TEXT.into()),
            ended_at: Some(1_700_000_060_000),
        }
    }

    fn failure() -> Failure {
        Failure {
            message: TEXT.into(),
            kind: FailureKind::Auth,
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
            last_only: true,
        }
    }

    fn session_summary() -> SessionSummary {
        SessionSummary {
            id: session(),
            cwd: CWD.into(),
            title: Some(TEXT.into()),
            updated_at: Some(1_700_000_000_000),
            state: Some(LiveState::RequiresAction),
            needs_input: true,
        }
    }

    fn styled_span() -> SnapshotSpan {
        SnapshotSpan {
            text: TEXT.into(),
            style: SpanStyle::Named(STYLE.into()),
        }
    }

    fn inline_style() -> InlineStyle {
        InlineStyle {
            fg: Some(SpanColor::Rgb((255, 0, 0))),
            bg: Some(SpanColor::Ansi(4)),
            bold: true,
            italic: false,
            underline: false,
            dim: false,
            strikethrough: false,
            reversed: false,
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
                McpServerConfig::Unspoken { name: PLUGIN.into(), transport: TEXT.into() },
            ],
            ClientKind as "client_kind" => [ClientKind::Tui, ClientKind::Acp, ClientKind::Print, ClientKind::Sdk],
            CommandAck as "command_ack" => [CommandAck::Accepted, CommandAck::Queued { item: item() }, CommandAck::Took { count: 1 }],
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
            ],
            LiveState as "live_state" => [
                LiveState::Idle,
                LiveState::Running,
                LiveState::RequiresAction,
            ],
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
                Ask::Auth { provider: MODEL.into() },
            ],
            ProjectAnswers as "project_answers" => [
                ProjectAnswers::Saved,
                ProjectAnswers::SessionUntilTrusted,
                ProjectAnswers::SessionOnly,
            ],
            AskAnswer as "ask_answer" => [
                AskAnswer::Permission { answer: PermissionAnswer::AllowOnce },
                AskAnswer::Question { answers: vec![vec![TEXT.into()]] },
                AskAnswer::Auth,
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
            AskResolver as "ask_resolver" => [AskResolver::Answered, AskResolver::Timeout, AskResolver::Withdrawn],
            LineLayout as "line_layout" => [
                LineLayout::Markdown { lines: 3, max_width: Some(80) },
                LineLayout::Fold { lines: 3, max_lines: 2, open_lines: Some(9), tail: true, dropped: 4 },
                LineLayout::Row { tail: 2, flush: true },
            ],
            SpanStyle as "span_style" => [
                SpanStyle::Default,
                SpanStyle::Named(STYLE.into()),
                SpanStyle::Inline(inline_style()),
            ],
            Command as "command" => [
                Command::Prompt { input: input() },
                Command::QueueRemove { item: item() },
                Command::EndInput,
                Command::Cancel { target: CancelTarget::All },
                Command::Answer { ask: ask_id(), answer: AskAnswer::Dismissed },
                Command::Config { change: ConfigChange::Fast { on: true } },
                set_draft(Some(StoredWriters::Agent)),
                set_draft(None),
                Command::SetTitle { title: TEXT.into() },
                Command::SetCwd { cwd: CWD.into() },
                Command::Plan { act: PlanAct::Take },
                Command::Rewind { to: cursor() },
                Command::Compact { instructions: Some(TEXT.into()) },
                Command::Background { call: call() },
                Command::TaskStop { call: call() },
                Command::DrawCall { call: call(), child: None, click: None },
                Command::DrawCall {
                    call: call(),
                    child: Some(SessionId(CHILD.into())),
                    click: Some(1),
                },
                Command::TaskForget { call: call(), part: Some(ITEM.into()) },
                Command::TaskForget { call: call(), part: None },
                Command::HoldWakes { on: true },
                Command::SubagentSend { child: SessionId(CHILD.into()), input: input() },
                Command::Btw { id: btw_id(), question: TEXT.into() },
                shell_command(),
                Command::Shell { command: TEXT.into(), hide_from_model: false },
                Command::ReadQuota,
                Command::ReadModels,
                Command::ReadPermissionRules,
                Command::RemovePermissionRule { rule: Box::new(permission_rule()) },
                Command::McpToggle { server: PLUGIN.into(), enabled: false },
                Command::Ui(window_closed()),
            ],
            UiInput as "ui_input" => [
                UiInput::Screen { cols: 120, rows: 40 },
                UiInput::Focus { task: Some(CALL.into()) },
                UiInput::Focus { task: None },
                UiInput::Keys {
                    win: window(),
                    keys: vec![UiKey::Key(KEY.into()), UiKey::Paste(TEXT.into())],
                    normal: true,
                },
                UiInput::Press { key: KEY.into(), normal: true },
                UiInput::Resize { win: window(), width: 80, height: 24 },
                window_closed(),
                UiInput::Pick { win: window(), did: picked() },
                UiInput::Reply { call: ui_call(), answer: UiAnswer::Done },
                UiInput::Run { line: TEXT.into() },
            ],
            UiAnswer as "ui_answer" => [
                UiAnswer::Done,
                UiAnswer::Edited { code: 0, text: Some(TEXT.into()) },
                UiAnswer::Edited { code: 1, text: None },
                UiAnswer::Refused { why: TEXT.into() },
            ],
            UiAsk as "ui_ask" => [
                UiAsk::OpenSession { session: session(), focus: true },
                show_task(),
                UiAsk::Edit { path: PATH.into(), text: Some(TEXT.into()) },
                UiAsk::Edit { path: PATH.into(), text: None },
            ],
            PickDid as "pick_did" => [
                picked(),
                PickDid::Key { key: KEY.into(), row: None, query: String::new(), text: None },
                PickDid::Moved { row: row_id() },
            ],
            Then as "then" => [Then::Stay, Then::Close, Then::Pick],
            UiKey as "ui_key" => [UiKey::Key(KEY.into()), UiKey::Paste(TEXT.into())],
            PlanAct as "plan_act" => [
                PlanAct::Offer,
                PlanAct::Dismiss,
                PlanAct::Take,
                PlanAct::Edit,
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
                    ask: Ask::Auth { provider: MODEL.into() },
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
                background(),
                SessionEvent::TaskForgotten { call: call(), part: Some(ITEM.into()) },
                SessionEvent::TaskForgotten { call: call(), part: None },
                SessionEvent::Queue { items: vec![queue_item()] },
                SessionEvent::ItemDropped { item: item(), reason: DropReason::Cancelled },
                SessionEvent::Inbox { messages: vec![unread()] },
                SessionEvent::Usage {
                    message: message(),
                    model: MODEL.into(),
                    turn: totals(),
                    totals: totals(),
                    context_size: Some(1000),
                    context_window: 200_000,
                    stop_reason: Some(StopReason::ToolUse),
                },
                SessionEvent::Spend { models: vec![spent_on()] },
                SessionEvent::Notice { text: TEXT.into() },
                plan_file(),
                SessionEvent::PlanFile { path: None, shown: false },
                SessionEvent::PlanOffer { offer: PlanOffer::Closed },
                SessionEvent::Config { config: session_config() },
                SessionEvent::Commands {
                    commands: vec![
                        command_info(),
                        CommandInfo { hint: None, max_args: None, plugin: false, ..command_info() },
                    ],
                },
                SessionEvent::Title { title: TEXT.into() },
                SessionEvent::Cwd { cwd: CWD.into() },
                SessionEvent::Location(location()),
                draft(Some(StoredWriters::Unknown)),
                draft(None),
                mcp_servers(),
                SessionEvent::Mcp { servers: vec![McpServer { transport: None, ..mcp_server() }], error: None },
                SessionEvent::Btw { id: btw_id(), update: BtwUpdate::Done },
                SessionEvent::Shell { id: shell_id(), update: ShellUpdate::Ended(shell_end()) },
                SessionEvent::Quota { providers: vec![provider_quota()] },
                SessionEvent::PermissionRules(permission_rules()),
                SessionEvent::Clients { clients: vec![attached_client()] },
                SessionEvent::Models(model_list()),
                SessionEvent::Tools { tools: vec![ToolInfo { name: TOOL.into() }] },
                SessionEvent::Subagent(subagent()),
                SessionEvent::Compaction { stage: CompactionStage::Started { auto: true } },
                SessionEvent::HistoryReset { keep_through: Some(message()), messages: vec![committed()] },
                SessionEvent::Ui(UiEvent::Close { win: window() }),
                SessionEvent::ReplayComplete,
                SessionEvent::SessionEnded {
                    reason: EndReason::Failed,
                    failure: Some(failure()),
                    totals: totals(),
                },
            ],
            PlanOffer as "plan_offer" => [
                PlanOffer::Closed,
                PlanOffer::Reading,
                PlanOffer::Open { text: TEXT.into() },
            ],
            UiEvent as "ui_event" => [
                UiEvent::Open(open_window()),
                UiEvent::Open(bare_window()),
                window_changed(),
                UiEvent::Change {
                    win: window(),
                    bound: None,
                    config: None,
                    body: None,
                    cursor: Some(2),
                },
                UiEvent::Close { win: window() },
                UiEvent::Pick(open_pick()),
                UiEvent::Pick(bare_pick()),
                UiEvent::PickChange { win: window(), patch: pick_patch() },
                UiEvent::Call(pending_call()),
                UiEvent::CallOver { call: ui_call(), failed: Some(TEXT.into()) },
                UiEvent::CallOver { call: ui_call(), failed: None },
                UiEvent::Lists(ui_lists()),
                flash(Some(subscription())),
                flash(None),
            ],
            Dimension as "dimension" => [Dimension::Abs(40), Dimension::Percent(50)],
            Anchor as "anchor" => [Anchor::NW, Anchor::NE, Anchor::SW, Anchor::SE, Anchor::InputCaret],
            Border as "border" => [Border::None, Border::Single, Border::Double, Border::Rounded],
            TitlePos as "title_pos" => [TitlePos::Left, TitlePos::Center, TitlePos::Right],
            Split as "split" => [
                Split::None,
                Split::Above,
                Split::Below,
                Split::Left,
                Split::Right,
                Split::Panel,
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
            StopReason as "stop_reason" => [
                StopReason::EndTurn,
                StopReason::ToolUse,
                StopReason::MaxTokens,
                StopReason::Refusal,
            ],
            DropReason as "drop_reason" => [
                DropReason::Cancelled,
                DropReason::Removed,
                DropReason::SessionEnded,
                DropReason::Failed { message: TEXT.into() },
            ],
            ChunkKind as "chunk_kind" => [ChunkKind::Text, ChunkKind::Thinking, ChunkKind::Progress],
            ToolOutput as "tool_output" => [
                ToolOutput::Plain(text_output()),
                ToolOutput::Markdown(TEXT.into()),
                ToolOutput::ReadCode {
                    path: PATH.into(),
                    start_line: 3,
                    lines: vec![TEXT.into()],
                    total_lines: 40,
                    instructions: Some(vec![instruction_block()]),
                },
                ToolOutput::ReadDir(TEXT.into()),
                ToolOutput::Diff {
                    path: PATH.into(),
                    before: TEXT.into(),
                    after: TEXT.into(),
                    summary: TEXT.into(),
                },
                ToolOutput::TodoList(vec![todo_item()]),
                ToolOutput::WriteCode { path: PATH.into(), byte_count: 5, lines: vec![TEXT.into()] },
                ToolOutput::GrepResult { entries: vec![grep_file()] },
                ToolOutput::Batch { text: TEXT.into() },
                ToolOutput::Instructions { blocks: vec![instruction_block()] },
                ToolOutput::Image { source: image().into(), text: TEXT.into() },
            ],
            ToolStatus as "tool_status" => [
                ToolStatus::Pending,
                ToolStatus::Running,
                ToolStatus::Done,
                ToolStatus::Error,
                ToolStatus::Cancelled,
                ToolStatus::Lost,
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
            TodoStatus as "todo_status" => [
                TodoStatus::Pending,
                TodoStatus::InProgress,
                TodoStatus::Completed,
                TodoStatus::Cancelled,
            ],
            TodoPriority as "todo_priority" => [TodoPriority::High, TodoPriority::Medium, TodoPriority::Low],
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
            ProviderState as "provider_state" => [
                ProviderState::Live,
                ProviderState::NoKey,
                ProviderState::Offline { reason: TEXT.into() },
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
                EndReason::Failed,
            ],
            FailureKind as "failure_kind" => [FailureKind::Auth, FailureKind::Other],
            TrustGrant as "trust_grant" => [
                TrustGrant::Granted { files: vec![PATH.into()] },
                TrustGrant::AlreadyTrusted,
                TrustGrant::NothingToTrust,
            ],
            TerminalProgram as "terminal_program" => [
                TerminalProgram::Shell,
                TerminalProgram::Login,
            ],
            TerminalInput as "terminal_input" => [
                TerminalInput::Keys { keys: Bytes(TEXT.into()) },
                TerminalInput::Size { size: terminal_size() },
            ],
        }
        structs {
            PermissionAsk => [
                permission_ask(),
                PermissionAsk { reason: None, ..permission_ask() },
            ],
            Question => [question()],
            QuestionOption => [question_option()],
            AskKinds => [ask_kinds(), AskKinds::default()],
            PromptInput => [input(), PromptInput { images: Vec::new(), ..input() }],
            Image => [image()],
            ImageMediaType => [
                ImageMediaType::Png,
                ImageMediaType::Jpeg,
                ImageMediaType::Gif,
                ImageMediaType::Webp,
            ],
            StoredWriters => [StoredWriters::Agent, StoredWriters::Unknown],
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
            TextOutput => [text_output(), TEXT.into()],
            InstructionBlock => [instruction_block()],
            GrepFileEntry => [grep_file()],
            GrepMatchGroup => [grep_group()],
            GrepLine => [grep_line(), GrepLine { cut: false, ..grep_line() }],
            ToolPart => [tool_part()],
            BackgroundTask => [background_task()],
            QueueItem => [queue_item(), QueueItem { by: None, ..queue_item() }],
            Unread => [unread()],
            TodoItem => [todo_item(), TodoItem { priority: TodoPriority::default(), ..todo_item() }],
            SessionConfig => [
                session_config(),
                SessionConfig { thinking: None, context_window: None, ..session_config() },
            ],
            SpentOn => [spent_on()],
            AttachedClient => [attached_client()],
            ModelInfo => [
                model_info(),
                ModelInfo { spec: MODEL.into(), ..ModelInfo::default() },
            ],
            ModelList => [model_list(), ModelList { models: vec![model_info()], ..ModelList::default() }],
            ModelProvider => [
                model_provider(),
                ModelProvider { provider_name: None, ..model_provider() },
            ],
            ToolInfo => [ToolInfo { name: TOOL.into() }],
            CommandInfo => [
                command_info(),
                CommandInfo { hint: None, max_args: None, plugin: false, ..command_info() },
            ],
            McpServer => [mcp_server(), McpServer { transport: None, ..mcp_server() }],
            ShellEnd => [shell_end(), ShellEnd { message: None, ..shell_end() }],
            ProviderQuota => [provider_quota(), ProviderQuota { provider_name: None, ..provider_quota() }],
            QuotaLimit => [
                quota_limit(),
                QuotaLimit { percentage: None, reset_at: None, detail: None, ..quota_limit() },
            ],
            ModelSpend => [model_spend()],
            PermissionRules => [permission_rules(), PermissionRules { error: None, ..permission_rules() }],
            PermissionRule => [permission_rule(), PermissionRule { scope: None, ..permission_rule() }],
            Location => [location(), Location { branch: None, ..location() }],
            Subagent => [
                subagent(),
                Subagent {
                    prompt: None,
                    model: None,
                    parent_call: None,
                    options: None,
                    context_tokens: None,
                    ended: None,
                    plugin: None,
                    ..subagent()
                },
            ],
            SubagentOptions => [subagent_options()],
            SubagentEnd => [
                subagent_end(),
                SubagentEnd { summary: None, error: None, ended_at: None, ..subagent_end() },
            ],
            Failure => [failure()],
            StartConfig => [start_config(), StartConfig::default()],
            NameValue => [name_value(KEY)],
            SubscribeRequest => [
                subscribe_request(),
                SubscribeRequest { resume: None, rebind: None, ..subscribe_request() },
            ],
            ResumePoint => [resume_point()],
            SessionInfo => [session_info(), SessionInfo { history_cwd: None, ..session_info() }],
            HostInfo => [host_info()],
            ListFilter => [list_filter(), ListFilter::default()],
            SessionSummary => [
                session_summary(),
                SessionSummary { title: None, updated_at: None, state: None, ..session_summary() },
            ],
            FileSearch => [
                FileSearch { cwd: CWD.into(), query: TEXT.into(), mention: Some(mention()) },
                FileSearch { cwd: CWD.into(), query: TEXT.into(), mention: None },
            ],
            Mention => [mention()],
            FoundFiles => [
                FoundFiles { paths: vec![PATH.into()], complete: true, offers: Some(offers()) },
                FoundFiles { paths: vec![PATH.into()], complete: true, offers: None },
            ],
            Offers => [offers(), Offers { rows: Vec::new(), ..offers() }],
            Offer => [offer(), Offer { label: None, ..offer() }],
            OpenTerminal => [OpenTerminal {
                program: TerminalProgram::Shell,
                term: TERM.into(),
                size: terminal_size(),
            }],
            TerminalSize => [terminal_size()],
            Bytes => [Bytes(TEXT.into())],
            SessionTotals => [totals(), SessionTotals { cost: None, list_cost: None, ..totals() }],
            TokenUsage => [totals().usage],
            Subscriber => [subscriber()],
            ClientInfo => [subscriber().client],
            Policy => [policy()],
            ExcludedTools => [policy().tools],
            OpenWindow => [open_window(), bare_window()],
            OpenPick => [open_pick(), bare_pick()],
            PendingCall => [pending_call()],
            FloatConfig => [float_config(), FloatConfig::default()],
            PickList => [pick_list(), PickList::default()],
            PickRow => [pick_row(), plain_row()],
            PickKey => [pick_key(), PickKey { confirm: None, prompt: None, ..pick_key() }],
            PickPatch => [pick_patch(), PickPatch::default()],
            RowSplice => [row_splice()],
            RowId => [row_id(), plain_row().id],
            UiLists => [ui_lists()],
            UiBinding => [ui_binding()],
            SnapshotLine => [styled_line(), markdown_line()],
            SnapshotSpan => [styled_span()],
            InlineStyle => [inline_style(), InlineStyle::default()],
            SpanColor => [
                SpanColor::Rgb((255, 0, 0)),
                SpanColor::Ansi(4),
                SpanColor::Default(DefaultColor::Default),
            ],
            SessionId => [session()],
            MessageId => [message()],
            RunId => [run()],
            ToolCallId => [call()],
            QueueItemId => [item()],
            AskId => [ask_id()],
            BtwId => [btw_id()],
            ShellId => [shell_id()],
            WinId => [window()],
            UiCallId => [ui_call()],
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
    #[test_case(|| reads_without(&text_output(), &["instructions", "state", "loaded_tools", "images"]) ; "text_output")]
    #[test_case(|| reads_without(&subagent(), &["plugin"]) ; "subagent")]
    #[test_case(|| reads_without(&subagent_end(), &["error", "ended_at"]) ; "subagent_end")]
    #[test_case(|| reads_without(&markdown_line(), &["layout"]) ; "styled_line")]
    #[test_case(|| reads_without(&draft(Some(StoredWriters::Agent)), &["writers"]) ; "draft")]
    #[test_case(|| reads_without(&set_draft(Some(StoredWriters::Agent)), &["writers"]) ; "set_draft")]
    #[test_case(|| reads_without(&plan_file(), &["path", "shown"]) ; "plan_file")]
    #[test_case(|| reads_without(&background(), &["wakes"]) ; "background")]
    #[test_case(|| reads_without(&mcp_server(), &["transport"]) ; "mcp_server")]
    #[test_case(|| reads_without(&mcp_servers(), &["error"]) ; "mcp")]
    #[test_case(|| reads_without(&shell_command(), &["hide_from_model"]) ; "shell")]
    #[test_case(|| reads_without(&model_list(), &["providers", "is_loading"]) ; "model_list")]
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

    #[test_case(|| reads_past_a_newer_field(&text_output(), "") ; "text_output")]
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

    fn tag(raw: &Value) -> &str {
        let only_key = || raw.as_object()?.keys().next().map(String::as_str);
        let named = raw.as_str().or_else(|| raw[TAG].as_str());
        named.or_else(only_key).unwrap()
    }

    /// A tag nobody knows is an error, and serde names all it does know. So a
    /// variant without an example shows, which the hash of the wire would miss.
    fn wire_round_trip<T: Examples>() {
        let encoded = encoded::<T>();
        let mut tags: Vec<&str> = encoded.iter().map(tag).collect();
        tags.dedup();
        let raw = match encoded[0].get(TAG) {
            Some(_) => json!({ TAG: FUTURE_TAG }),
            None => json!(FUTURE_TAG),
        };

        let refused = serde_json::from_value::<T>(raw).unwrap_err().to_string();

        let mut quoted = refused.split('`').skip(1).step_by(2);
        assert_eq!(quoted.next(), Some(FUTURE_TAG), "{refused}");
        assert_eq!(quoted.collect::<Vec<_>>(), tags, "{refused}");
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
        let product = source.split(TESTS).next().unwrap_or_default();
        let lines: Vec<&str> = product.lines().map(str::trim).collect();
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
        let mut declared = BTreeMap::new();
        for source in FOREIGN_SOURCES {
            scan_wire_types(source, &mut declared);
        }
        declared.retain(|name, _| listed.contains_key(name));
        declared.append(&mut declared_wire_types());
        let declared: BTreeMap<String, usize> = declared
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

    /// A person learns which side lacks the feature. A host that never said
    /// its version gets the plain refusal.
    #[test_case(CLIENT_VERSION, true ; "a_host_that_named_its_version")]
    #[test_case("", false ; "a_host_of_no_version")]
    fn a_missing_feature_names_the_host_version(version: &str, named: bool) {
        let host = HostInfo {
            version: version.into(),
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
