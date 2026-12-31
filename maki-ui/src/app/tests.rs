use super::agent_events::ANSWER_LOST;
use super::mouse::FLASH_COPIED;
use super::session::{FORK_EMPTY_MSG, turn_writers};
use super::view::NO_INPUT_TAB_HINT;
use super::*;
use crate::AppSession;
use crate::OpenSession;
use crate::agent::{Resync, Told, shared_queue};
use crate::app::tasks::{TaskParent, TaskStatus};
use crate::chat::{
    CANCELLED_TEXT, DONE_TEXT, ERROR_BUBBLE_MAX_CHARS, ERROR_TEXT, INBOX_DROPPED_SUFFIX, LOST_TEXT,
};
use crate::components::btw_modal::BtwEvent;
use crate::components::command::{BUILTIN_COMMANDS, PROMPT_NEEDS, ParsedCommand, USER_ONLY_SUFFIX};
use crate::components::file_picker::UNREADABLE_DIR_MSG;
use crate::components::keybindings::key as kb;
use crate::components::lua_float::CURSOR_STYLE_NAME;
use crate::components::messages::{ClickOutcome, ScrollPos};
use crate::components::permission_prompt::{Asker, ProjectAnswers};
use crate::components::plan_form::builtin_menu;
use crate::components::rewind_picker::RewindEntry;
use crate::components::scrollbar::ScrollOwner;
use crate::components::scrollbar::test_support as scrollbar_test;
use crate::components::split_layout::MIN_CHAT_ROWS;
use crate::components::{
    BackgroundOutcome, DisplayRole, ExitRequest, NoticeDetail, ToolStatus, buffer_text, key,
    test_model,
};
use crate::decor_worker;
use crate::highlight::TAB_SPACES;
use crate::markdown::TRUNCATION_PREFIX;
use crate::repaint::expect::{OWED, QUIET};
use crate::selection::{RowPos, SelectableZone, SelectionState, SelectionZone};
use crate::text_buffer::{Decoration, EDIT_CONFLICT_ERR, INPUT_REPLACED_ERR, Mark};
use crate::theme;
use arc_swap::ArcSwap;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
use maki_agent::agent::TranscriptError;
use maki_agent::command::{CommandScope, CustomCommand};
use maki_agent::permissions::{DEFAULT_DENY_GUIDANCE, PermissionAnswer, PermissionManager};
use maki_agent::session::{NOTHING_TO_STORE, tool_use_ids};
use maki_agent::tools::ToolRegistry;
use maki_agent::{
    AgentMode, BackgroundNotice, BufferSnapshot, CallRecord, CompactTrigger, Cutter, DoneReason,
    EndReason, HistorySnapshot, ImageMediaType, ImageSource, McpConfigErrors, McpPromptArg,
    McpPromptInfo, McpServerInfo, McpServerStatus, McpSnapshot, McpSnapshotReader, RunOrigin,
    RunTotals, SessionControl, SharedBuf, SnapshotLine, SnapshotSpan, SpanStyle, SteerKind,
    SubagentInfo, TaskEnd, TaskLabel, ToolDoneEvent, ToolOutput, ToolStartEvent, Transcript,
    TurnCompleteEvent, result_notice,
};
use maki_config::project::{self, TrustMode, TrustQuestion, TrustState};
use maki_config::{
    Effect, ModelDefaults, PermissionRule, PermissionsConfig, PluginsConfig, SessionDefaults,
    ThinkingDisplay, ToolKey, UiConfig, install_model_settings,
};
use maki_lua::test_support::wait_next;
use maki_lua::test_support::{
    HintWriterHandle, RequestProbe, TestBinding, hint_writer_pair, keymap_reader_from,
    move_probed_event_handle, probed_event_handle, runtime, set_mode,
};
use maki_lua::{
    Border, BuiltinAction, ChatItem, ChatItemStatus, Dimension, FloatConfig, HintEntry, HintReader,
    InputRequest, InputRulesReader, InputSubmit, KeybindTicket, KeymapReader, LuaCommandInfo,
    LuaCommandReader, Missing, PASTE, PackCommand, PackPlan, PackPreparation, PackReport,
    Permission, PlanActionOutcome, PluginHost, PluginPermissions, SegmentEntry, SessionEndReason,
    Split, TextEdit, UiAction, WinCommand, WinEvent,
};
use maki_protocol::{
    Ask, AskAnswer, AskId, AskResolver, BackgroundTask, CommandKey, CommittedMessage, Cursor,
    CursorSide, DoneReason as WireDoneReason, Failure, FailureKind, MessageId, PermissionAsk,
    ProjectAnswers as HostProjectAnswers, Question, QueueItemId, RunCause, RunId, RunOutcome, Seq,
    Sequenced, SessionConfig, SessionEvent, SessionTotals, SessionView, ShellEnd, ShellUpdate,
    SubagentEnd, SubagentStatus, ToolCallId, ToolStatus as WireToolStatus,
};
use maki_providers::provider::ProviderStatus;
use maki_providers::{
    ContentBlock, ContextGauge, Effort, Message, Model, RequestOptions, Role, THINKING_USAGE,
    TaskAnswer, TaskSettled, ThinkingSupport, TokenUsage,
};
use maki_server::persist::runs_on_enter;
use maki_server::stored_message_id;
use maki_storage::id::MakiId;
use maki_storage::model::read_thinking;
use maki_storage::sessions::{
    FORK_TITLE_PREFIX, SessionClaim, SessionMeta, StoredMode, StoredSubagent, StoredThinking,
    StoredTokenUsage, StoredWriters, THINKING_ADAPTIVE, ThinkingParseError,
};
use maki_storage::trusted_folders::{CanonicalFolder, TrustedFolders};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use serde_json::Value;
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::iter;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tempfile::TempDir;
use test_case::test_case;
use tokio::runtime::EnterGuard;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::mpsc::unbounded_channel;
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};

mod hosted;

const WRITER_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);
const NATIVE_OUTPUT_CAP: u32 = 8192;
const ALL_LANDED: &str = "a drain that wrote everything reports nothing unsaved";
const TASK_ID: &str = "task1";
/// The child session the host runs for the subagent of [`TASK_ID`].
const HELD_INPUT: &str = "hi";
pub(crate) const STARTED_AT_KEY: &str = "started_at";
const ENDED_AT_KEY: &str = "ended_at";
const COST_KEY: &str = "cost";
const TOOL_KEY: &str = "tool";
const TASK_TOOL: &str = "task";
const PACKUPDATE: &str = "/packupdate";
const PACK_NAME: &str = "demo";
const PACKDEL_USAGE: &str = "/packdel: name a package, or pass ++all";
const PACK_FAILURES: &str = "first; second";
const PACK_REVIEW_PROMPT: &str = "Apply these package changes?";
pub(crate) const RESEARCH_NAME: &str = "research";
const SUB_TOOL_ID: &str = "sub_t1";
const TOOL_OUTPUT_LINE: &str = "hello from the subagent";
const LATE_MODEL_SPEC: &str = "zai/glm-5";
const PRIMARY_TEXT: &str = "selected text";
const CLIPBOARD_TEXT: &str = "copied text";
const HINT_PLUGIN: &str = "statusline";
const HINT_TEXT: &str = "2/4 staged";
const HINT_STYLE: &str = "fg";
const RETRY_MESSAGE: &str = "overloaded";
const RETRY_DELAY: Duration = Duration::from_secs(5);
const NOTICE_BODY: &str = "Background task find auth finished:\n\nok";
const NOTICE_LINE: &str = "Background agent finished: find auth";
const SECOND_NOTICE_LINE: &str = "Background agent failed: lint";
const NOTICE_PROMPT: &str = "what changed";
const QUEUED_PROMPT: &str = "and then";
const LAST_QUEUED_PROMPT: &str = "one more";
const NOTICE_REPLY: &str = "the build is green";
const STEERED_TEXT: &str = "rewritten by a plugin";
const MISSING_DIR: &str = "gone";
const RESUMED_PROMPT: &str = "carry me over";
const SONNET_SPEC: &str = "anthropic/claude-sonnet-4-5";
const OPUS_SPEC: &str = "anthropic/claude-opus-4-8";
const PLAIN_MODEL_SPEC: &str = "ollama/qwen3";
const PROMPT_ERROR: &str = "API error (400)";
/// The task plugin puts its own words before the error of the prompt.
const FAILED_LEAD: &str = "sub-agent error: ";
const FAILED_REASON: &str = "sub-agent error: API error (400)";
const THINKING_OPTIONS: &str = "thinking_options";
const THINKING_SHOWN: &str = "thinking_shown";
const FIXED_ADAPTIVE_PROVIDER: &str = "xai";
const MODEL_CHANGED_EVENT: &str = "ModelChanged";
const INPUT_CHANGED_EVENT: &str = "InputChanged";
const PLAN_READY_EVENT: &str = "PlanReady";
const MODE_CHANGED_EVENT: &str = "ModeChanged";
const NORMAL_MODE_TEXT: &str = "ab\\";
const PASTED: &str = "pasted ";
const PLAN_DRAFT_PATH: &str = "/tmp/plan.md";
const PLAN_FILE_NAME: &str = "plan.md";
const PLAN_V1: &str = "# Plan\n\n- step one";
const PLAN_V2: &str = "# Plan\n\n- step two";
const TURN_FAILED: &str = "the provider went away";
/// The draft of the session a tab switch loads, which is not the one the
/// abandoned pick was made against.
const OTHER_PLAN_DRAFT_NAME: &str = "other-plan.md";
const OTHER_PLAN_TEXT: &str = "the loaded session's own plan";
const PLUGIN_ROW_LABEL: &str = "Commit and implement";
const PLUGIN_ROW_ID: &str = "commit_and_implement";
const PLUGIN_ROW_OWNER: &str = "planner";
const PLAN_MENU_GENERATION: u64 = 7;
/// Far enough from now that a deadline built from it is plainly in the future
/// or plainly in the past, without any test having to wait for a clock.
const WAIT_AHEAD: Duration = Duration::from_secs(60);
const WALK_TIMEOUT: Duration = Duration::from_secs(5);
const CURSOR_ON_INPUT: &str = "the focused input box reports its caret for the cursor";
const OVERLAY_TAKES_THE_CURSOR: &str = "an overlay unfocuses the input box, so no cell is a cursor";
/// Stands in for a size the provider measured, baseline included.
const MEASURED_CONTEXT: u32 = 100_000;
/// A session cap that must not ride into the next session.
const CAPPED_CONTEXT: u32 = 50_000;
const TEST_MODEL_SPEC: &str = "test-model";
const TEST_CWD: &str = "/tmp/test";
const DOCUMENT_TEXT: &str = "moved in from another maki";
const UNKNOWN_THINKING: &str = "lukewarm";
const PERMISSIONS_CWD: &str = "/tmp";
/// The rewind fixture holds a few dozen bytes of chat, far below this, so it
/// doubles as the window the gauge is allowed to land in.
const SMALL_HISTORY: u32 = 1_000;
const AGENT_ERROR_MSG: &str = "boom";
const HELP_COMMAND: &str = "/help";
const MAIN_DRAFT: &str = "for main";
const MULTIBYTE_ERROR_CHAR: &str = "é";
const TRUST: &str = "/trust";
const GATED_INIT_SOURCE: &str = "-- shipped by the project";
const PREVIOUS_ANSWER: &str = "Previous answer to select";
const FIRST_ASK: &str = "ask-a";
const SECOND_ASK: &str = "ask-b";
const ASK_NOT_ANSWERED: &str = "the key must answer the host's ask it names, once";
const HELD_Y_ANSWERED: &str = "the held y answered the prompt";
const ANSWERED_ELSEWHERE: &str = "answered on phone";
const HALF_TYPED: &str = "use the fixture";
const ASKED_TOOL: &str = "bash";
const OTHER_SESSION_ID: &str = "11111111-1111-1111-1111-111111111111";
const EDIT_PLUGIN: &str = "completion";
const CD_TARGET_DIR: &str = "other";
const CD_TARGET_PROMPT: &str = "typed in the other project";
const CUSTOM_COMMAND_NAME: &str = "fix";
const CUSTOM_COMMAND_CONTENT: &str = "Fix $ARGUMENTS";
const RUNNING_PLUGIN: &str = "runner";
const RUNNING_PLUGIN_COMMAND: &str = "/runit";

fn set_zone(app: &mut App, zone: SelectionZone, area: Rect) {
    app.zones.push(SelectableZone { area, zone });
}

fn build_app(dir: StateDir, writer: Arc<StorageWriter>) -> App {
    build_app_with_lua(dir, writer, LuaCommandReader::empty())
}

fn build_app_with_lua(
    dir: StateDir,
    writer: Arc<StorageWriter>,
    lua_commands: LuaCommandReader,
) -> App {
    let tab = OpenSession::fresh(TEST_MODEL_SPEC, TEST_CWD, &dir);
    build_app_with_session(dir, writer, lua_commands, tab, test_permissions(false))
}

pub(crate) fn test_permissions(yolo: bool) -> Arc<PermissionManager> {
    Arc::new(PermissionManager::new(
        PermissionsConfig {
            yolo,
            ..Default::default()
        },
        PathBuf::from(PERMISSIONS_CWD),
        project::resolve_noninteractive(Path::new(PERMISSIONS_CWD), TrustMode::Session)
            .project_config,
        Arc::default(),
    ))
}

fn build_app_with_session(
    dir: StateDir,
    writer: Arc<StorageWriter>,
    lua_commands: LuaCommandReader,
    tab: OpenSession,
    permissions: Arc<PermissionManager>,
) -> App {
    // Mirrors the event loop, where the session's own spec decides and the
    // startup model catches one that will not resolve.
    let (session, claimed) = tab.split();
    let model = Model::from_spec(&session.model).unwrap_or_else(|_| test_model());
    let mut app = App::new(
        &model,
        session,
        dir,
        Arc::new(ArcSwapOption::empty()),
        Arc::default(),
        McpSnapshotReader::empty(),
        McpConfigErrors::new(PathBuf::new()),
        lua_commands,
        KeymapReader::empty(),
        HintReader::empty(),
        InputRulesReader::empty(),
        writer,
        UiConfig::default(),
        SessionDefaults::default(),
        100,
        permissions,
        Arc::from([]),
        maki_lua::EventHandle::disconnected_for_test(),
    );
    app.alone.claimed = Some(claimed);
    app.refresh();
    app
}

fn test_writer(dir: StateDir) -> StorageWriter {
    let _runtime = enter_runtime();
    StorageWriter::new(dir, unbounded_channel().0)
}

/// A synchronous test that spawns tasks or blocks on them the way the UI
/// thread does holds this for its whole body.
pub(crate) fn enter_runtime() -> EnterGuard<'static> {
    maki_lua::test_support::runtime().enter()
}

pub(crate) fn test_app() -> App {
    spawned_app(
        tmp_tab(AppSession::new(TEST_MODEL_SPEC, TEST_CWD)),
        test_permissions(false),
    )
}

/// A tab the way `Ctrl-N` and a resume build one. `App::new` takes the session
/// plus a fork of the prototype manager, and everything the permissions do has
/// to come back out of that meta.
fn spawned_app(tab: OpenSession, permissions: Arc<PermissionManager>) -> App {
    let dir = tmp_state();
    let writer = Arc::new(test_writer(dir.clone()));
    let mut app = build_app_with_session(dir, writer, LuaCommandReader::empty(), tab, permissions);
    let (shared_queue, _feed, _posted) = shared_queue::queue(None);
    app.queue.set_shared(shared_queue);
    app
}

fn tmp_state() -> StateDir {
    StateDir::from_path(env::temp_dir())
}

/// A hand-built session opened the way [`spawned_app`] stores it.
fn tmp_tab(session: AppSession) -> OpenSession {
    OpenSession::claimed(session, &tmp_state())
}

/// A `test_app` past its idle splash, whose drifting starfield would mask
/// every other cadence.
fn app_without_splash() -> App {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;
    app.update(agent_msg(AgentEvent::TextDelta { text: "hi".into() }));
    app.update(done_event());
    app
}

/// Hands back the slot providers publish their model lists into, since the app
/// keeps no handle to it once the picker owns it.
fn app_with_model_slot() -> (App, Arc<ArcSwapOption<ModelList>>) {
    let models = Arc::new(ArcSwapOption::empty());
    let mut app = test_app();
    app.model_picker = ModelPicker::new(Arc::clone(&models));
    (app, models)
}

/// Hands back the end a plugin publishes hints through. That is the Lua thread
/// in production, and this test here. Seeding the watch from the new reader is
/// what `App::new` does, and skipping it would make the first poll report the
/// swap itself.
fn app_with_hints() -> (App, HintWriterHandle) {
    let (writer, reader) = hint_writer_pair();
    let mut app = test_app();
    app.hints = Watch::seeded(reader.load_full());
    app.hint_reader = reader;
    (app, writer)
}

fn tempdir_app() -> (TempDir, StateDir, Arc<StorageWriter>, App) {
    let tmp = TempDir::new().unwrap();
    let dir = StateDir::from_path(tmp.path().to_path_buf());
    let writer = Arc::new(test_writer(dir.clone()));
    let app = build_app(dir.clone(), Arc::clone(&writer));
    (tmp, dir, writer, app)
}

/// What the event loop does on a load. It reads the session, resolves its
/// model and hands both to the app, which adopts them.
fn load_session(app: &mut App, id: MakiId, model: &Model) {
    let tab = OpenSession::load(id, &app.storage).unwrap();
    app.apply_loaded_session(tab, model);
}

fn mouse_event(kind: MouseEventKind, column: u16, row: u16) -> Msg {
    Msg::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
}

pub(crate) fn agent_msg(event: AgentEvent) -> Msg {
    agent_msg_with_run_id(event, 1)
}

fn agent_msg_with_run_id(event: AgentEvent, run_id: u64) -> Msg {
    Msg::Agent(Box::new(Envelope {
        event,
        subagent: None,
        run_id,
    }))
}

/// Every chat with all it streamed drawn, the main one first.
pub(crate) fn drawn_chats(app: &mut App) -> &[Chat] {
    app.chats.iter_mut().for_each(Chat::flush);
    &app.chats
}

pub(crate) fn done() -> AgentEvent {
    AgentEvent::Done {
        usage: TokenUsage::default(),
        cost: None,
        list_cost: None,
        context_size: 0,
        context_window: 0,
        num_turns: 1,
        reason: DoneReason::EndTurn,
    }
}

fn done_event() -> Msg {
    agent_msg(done())
}

pub(crate) fn end_turn(app: &mut App) {
    app.update(done_event());
}

/// A reload shows what the last checkpoint saw, as every real one follows a
/// checkpoint: quitting, `/new`, picking another session.
pub(crate) fn reload(app: &mut App) {
    app.checkpoint();
    app.reset_ui_chrome();
    app.restore_display();
}

/// What a tab shows that opens its session again.
pub(crate) fn reopen(app: &mut App) {
    app.checkpoint();
    app.reset_ui_chrome();
    app.restore_resumed_session();
}

pub(crate) fn subagent_info(parent_id: &str, name: &str) -> SubagentInfo {
    SubagentInfo {
        parent_tool_use_id: parent_id.into(),
        name: name.into(),
        prompt: None,
        model: None,
        opts: None,
        answer_tx: None,
        control: Arc::default(),
        parent_call: None,
        plugin: Some(Arc::from(SLOW_TOOL)),
    }
}

fn subagent_msg(event: AgentEvent, parent_id: &str, name: Option<&str>) -> Msg {
    subagent_msg_with_run_id(event, parent_id, name, 1)
}

fn subagent_msg_with_run_id(
    event: AgentEvent,
    parent_id: &str,
    name: Option<&str>,
    run_id: u64,
) -> Msg {
    Msg::Agent(Box::new(Envelope {
        event,
        subagent: Some(subagent_info(parent_id, name.unwrap_or("Agent"))),
        run_id,
    }))
}

fn subagent_msg_with_prompt(
    event: AgentEvent,
    parent_id: &str,
    name: Option<&str>,
    prompt: Option<&str>,
) -> Msg {
    let mut info = subagent_info(parent_id, name.unwrap_or("Agent"));
    info.prompt = prompt.map(String::from);
    Msg::Agent(Box::new(Envelope {
        event,
        subagent: Some(info),
        run_id: 1,
    }))
}

fn subagent_msg_with_model(event: AgentEvent, parent_id: &str, name: &str, model: &str) -> Msg {
    let mut info = subagent_info(parent_id, name);
    info.model = Some(model.into());
    Msg::Agent(Box::new(Envelope {
        event,
        subagent: Some(info),
        run_id: 1,
    }))
}

pub(crate) fn tool_start(id: &str, tool: &str) -> AgentEvent {
    AgentEvent::ToolStart(Box::new(ToolStartEvent {
        id: id.into(),
        tool: tool.into(),
        summary: id.into(),
        compact_header: None,
        annotation: None,
        input: None,
        raw_input: None,
        render_header: None,
    }))
}

fn turn_complete(usage: TokenUsage, model: &str, cost: Option<f64>) -> AgentEvent {
    AgentEvent::TurnComplete(Box::new(TurnCompleteEvent {
        message: Default::default(),
        usage,
        model: model.into(),
        provider: Default::default(),
        cost,
        subsidised_list_cost: None,
        context_size: None,
        context_window: 0,
        stop_reason: None,
        duration_ms: 0,
        ttft_ms: None,
    }))
}

/// The results of the turn's calls joined the history.
fn tool_results_submitted() -> AgentEvent {
    AgentEvent::HistoryAppended {
        message: Box::new(Message {
            content: vec![ContentBlock::tool_result(TASK_ID, TOOL_OUTPUT_LINE, false)],
            ..Message::default()
        }),
    }
}

#[test]
fn typing_and_submit() {
    let mut app = test_app();
    app.update(Msg::Key(key(KeyCode::Char('h'))));
    app.update(Msg::Key(key(KeyCode::Char('i'))));

    let actions = app.update(Msg::Key(key(KeyCode::Enter)));
    assert!(matches!(&actions[0], Action::SendMessage(s) if s.message == "hi"));
    assert_eq!(app.status, Status::Streaming);
    // Regression check: the bubble has to be on screen the same frame we
    // submit, otherwise it briefly sits one row too high before snapping down.
    assert_eq!(
        app.main_chat().last_message_role(),
        Some(&DisplayRole::User),
    );
    assert_eq!(app.main_chat().last_message_text(), "hi");
}

#[test]
fn a_woken_run_starts_without_an_empty_user_bubble() {
    let mut app = test_app();
    wake(&mut app);

    assert_eq!(app.status, Status::Streaming);
    assert!(app.main_chat().segment_search_texts().is_empty());
}

fn labelled_notice(line: &str) -> Message {
    let mut message = Message::observation(NOTICE_BODY.into());
    message.display_text = Some(line.into());
    message
}

#[test]
fn a_notice_line_appears_when_the_loop_accepts_it() {
    let mut app = test_app();
    wake(&mut app);
    assert!(
        app.main_chat().segment_search_texts().is_empty(),
        "the line waits for the loop to accept the notice"
    );

    app.update(agent_msg_with_run_id(
        AgentEvent::ObservationLine {
            text: NOTICE_LINE.into(),
            detail: None,
            markdown: false,
            end: None,
        },
        app.run_id,
    ));

    assert_eq!(
        app.main_chat().last_message_role(),
        Some(&DisplayRole::Notice)
    );
    assert_eq!(app.main_chat().last_message_text(), NOTICE_LINE);
    assert_eq!(app.chats.len(), 1, "a notice must not open a chat");
}

/// What the TUI sees during a notice scenario, in order.
#[derive(Clone, Copy)]
enum LiveStep {
    Submit(&'static str),
    Consumed(&'static str),
    Reply,
    Steered,
    Accepted(&'static str),
    Done,
    Wake,
}

/// The saved history the same scenario leaves behind.
#[derive(Clone, Copy)]
enum SavedStep {
    Notice(&'static str),
    Prompt(&'static str),
    Reply,
}

fn notice_and_prompt_rows<'a>(
    rows: impl Iterator<Item = &'a DisplayMessage>,
) -> Vec<(DisplayRole, String)> {
    rows.filter(|row| matches!(row.role, DisplayRole::Notice | DisplayRole::User))
        .map(|row| (row.role.clone(), row.text.clone()))
        .collect()
}

/// History keeps a notice ahead of the prompts it landed with, while the live
/// transcript drew them first. A restore must still show notices and prompts
/// in the order the user watched them arrive.
#[test_case(&[LiveStep::Submit(NOTICE_PROMPT), LiveStep::Accepted(NOTICE_LINE)],
    &[SavedStep::Notice(NOTICE_LINE), SavedStep::Prompt(NOTICE_PROMPT), SavedStep::Reply] ; "single_prompt")]
#[test_case(&[LiveStep::Consumed(NOTICE_PROMPT), LiveStep::Consumed(QUEUED_PROMPT), LiveStep::Accepted(NOTICE_LINE)],
    &[SavedStep::Notice(NOTICE_LINE), SavedStep::Prompt(NOTICE_PROMPT), SavedStep::Prompt(QUEUED_PROMPT), SavedStep::Reply] ; "batched_prompts")]
#[test_case(&[LiveStep::Submit(NOTICE_PROMPT), LiveStep::Steered, LiveStep::Accepted(NOTICE_LINE)],
    &[SavedStep::Notice(NOTICE_LINE), SavedStep::Prompt(NOTICE_PROMPT), SavedStep::Reply] ; "steered_prompt")]
#[test_case(&[LiveStep::Submit(NOTICE_PROMPT), LiveStep::Accepted(NOTICE_LINE), LiveStep::Accepted(SECOND_NOTICE_LINE)],
    &[SavedStep::Notice(NOTICE_LINE), SavedStep::Notice(SECOND_NOTICE_LINE), SavedStep::Prompt(NOTICE_PROMPT), SavedStep::Reply] ; "two_notices")]
#[test_case(&[LiveStep::Submit(NOTICE_PROMPT), LiveStep::Reply, LiveStep::Consumed(QUEUED_PROMPT), LiveStep::Accepted(NOTICE_LINE)],
    &[SavedStep::Prompt(NOTICE_PROMPT), SavedStep::Reply, SavedStep::Notice(NOTICE_LINE), SavedStep::Prompt(QUEUED_PROMPT), SavedStep::Reply] ; "interrupt")]
#[test_case(&[LiveStep::Submit(NOTICE_PROMPT), LiveStep::Reply, LiveStep::Consumed(QUEUED_PROMPT), LiveStep::Consumed(LAST_QUEUED_PROMPT), LiveStep::Accepted(NOTICE_LINE)],
    &[SavedStep::Prompt(NOTICE_PROMPT), SavedStep::Reply, SavedStep::Prompt(QUEUED_PROMPT), SavedStep::Notice(NOTICE_LINE), SavedStep::Prompt(LAST_QUEUED_PROMPT), SavedStep::Reply] ; "interrupt_burst")]
#[test_case(&[LiveStep::Submit(NOTICE_PROMPT), LiveStep::Done, LiveStep::Wake, LiveStep::Accepted(NOTICE_LINE)],
    &[SavedStep::Prompt(NOTICE_PROMPT), SavedStep::Reply, SavedStep::Notice(NOTICE_LINE), SavedStep::Reply] ; "wake_without_prompt")]
fn a_notice_line_keeps_its_history_position(live: &[LiveStep], saved: &[SavedStep]) {
    let mut app = test_app();
    for step in live {
        let event = match *step {
            LiveStep::Submit(text) => {
                type_and_submit(&mut app, text);
                continue;
            }
            LiveStep::Wake => {
                wake(&mut app);
                continue;
            }
            LiveStep::Consumed(text) => AgentEvent::QueueItemConsumed {
                text: text.into(),
                images: Vec::new(),
            },
            LiveStep::Reply => AgentEvent::TextDelta {
                text: NOTICE_REPLY.into(),
            },
            LiveStep::Steered => AgentEvent::Steered {
                kind: SteerKind::MessageRewritten,
                text: STEERED_TEXT.into(),
                item: None,
            },
            LiveStep::Accepted(text) => AgentEvent::ObservationLine {
                text: text.into(),
                detail: None,
                markdown: false,
                end: None,
            },
            LiveStep::Done => done(),
        };
        app.update(agent_msg_with_run_id(event, app.run_id));
    }
    let history: Vec<Message> = saved
        .iter()
        .map(|step| match *step {
            SavedStep::Notice(line) => labelled_notice(line),
            SavedStep::Prompt(text) => Message::user(text.into()),
            SavedStep::Reply => Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: NOTICE_REPLY.into(),
                }],
                ..Default::default()
            },
        })
        .collect();
    let restored = crate::chat::history_to_display(
        &history,
        &HashMap::new(),
        &app.ui_config.tool_output_lines,
        app.ui_config.clock_format,
    );

    let chat = app.main_chat();
    let shown = notice_and_prompt_rows(
        (0..chat.message_count()).filter_map(|index| chat.message_at(index)),
    );
    assert_eq!(shown, notice_and_prompt_rows(restored.iter()));
}

const TYPED_TEXT: &str = "hi";

fn with_text(app: &mut App) {
    type_keys(app, TYPED_TEXT);
}

fn with_image(app: &mut App) {
    let img = ImageSource::new(ImageMediaType::Png, Arc::from("dGVzdA=="));
    app.input_box.attach_image(img);
}

fn with_selection(app: &mut App) {
    with_text(app);
    app.update(Msg::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT)));
}

fn with_nothing(_: &mut App) {}

/// What one `Ctrl+C` in the chat input left behind: the text and whether
/// the input is empty, and whether it copied, cancelled the turn or quit.
#[derive(Debug, PartialEq)]
struct CtrlC {
    left: String,
    empty: bool,
    copied: bool,
    cancelled: bool,
    quit: bool,
}

const CTRL_C_EMPTIED: CtrlC = CtrlC {
    left: String::new(),
    empty: true,
    copied: false,
    cancelled: false,
    quit: false,
};

fn copied_keeping_the_text() -> CtrlC {
    CtrlC {
        left: TYPED_TEXT.into(),
        empty: false,
        copied: true,
        ..CTRL_C_EMPTIED
    }
}

/// Each press does the first thing that applies: copy a selection, clear
/// the input, then cancel a running turn or, idle, quit.
#[test_case(with_selection as fn(&mut App), Status::Idle      => copied_keeping_the_text() ; "selection_copies_and_keeps_the_text")]
#[test_case(with_selection as fn(&mut App), Status::Streaming => copied_keeping_the_text() ; "selection_copies_while_streaming")]
#[test_case(with_text as fn(&mut App),      Status::Idle      => CTRL_C_EMPTIED ; "text_clears_the_input")]
#[test_case(with_image as fn(&mut App),     Status::Idle      => CTRL_C_EMPTIED ; "image_clears_the_input")]
#[test_case(with_nothing as fn(&mut App),   Status::Idle      => CtrlC { quit: true, ..CTRL_C_EMPTIED } ; "empty_idle_quits")]
#[test_case(with_nothing as fn(&mut App),   Status::Streaming => CtrlC { cancelled: true, ..CTRL_C_EMPTIED } ; "empty_streaming_cancels_the_turn")]
fn ctrl_c_in_the_chat_input(setup: fn(&mut App), status: Status) -> CtrlC {
    let mut app = test_app();
    app.clipboard = ClipboardState::terminal_only();
    setup(&mut app);
    app.status = status;
    app.run_id = 1;
    press_ctrl_c(&mut app)
}

fn press_ctrl_c(app: &mut App) -> CtrlC {
    let actions = app.update(Msg::Key(kb::QUIT.to_key_event()));
    CtrlC {
        left: app.input_box.buffer.value().to_owned(),
        empty: app.input_box.is_empty(),
        copied: app.status_bar.flash_text() == Some(FLASH_COPIED),
        cancelled: matches!(actions.as_slice(), [Action::CancelAgent { .. }])
            && app.status == Status::Idle,
        quit: app.exit_request == ExitRequest::Success
            && matches!(actions.as_slice(), [Action::ManualExit]),
    }
}

/// A plugin that selects the text again after every change cannot keep
/// `Ctrl+C` copying: the press right after a copy goes on to clear the input.
/// Any other key in between lets the next press copy again.
#[test_case(&[]                => CTRL_C_EMPTIED             ; "a_press_right_after_a_copy_clears")]
#[test_case(&[KeyCode::Right] => copied_keeping_the_text() ; "a_key_in_between_copies_again")]
fn ctrl_c_after_a_copy(between: &[KeyCode]) -> CtrlC {
    let mut app = test_app();
    app.clipboard = ClipboardState::terminal_only();
    with_selection(&mut app);
    app.update(Msg::Key(kb::QUIT.to_key_event()));
    for code in between {
        app.update(Msg::Key(key(*code)));
    }
    app.status_bar.clear_flash();
    let end = app.input_box.buffer.value().len();
    let reselect = InputEdit {
        edits: vec![],
        cursor: Some(end - 1),
        anchor: Some(end),
        ..planned_edit(&app, 0, 0, "")
    };
    apply_edit(&mut app, reselect).unwrap();
    press_ctrl_c(&mut app)
}

#[test_case(done(), ExitRequest::Success ; "done_exits_success")]
#[test_case(agent_error(AGENT_ERROR_MSG), ExitRequest::Error ; "error_exits_error")]
fn exit_on_done_flag_triggers_exit(event: AgentEvent, expected: ExitRequest) {
    let mut app = test_app();
    app.exit_when_done(None);
    app.status = Status::Streaming;
    app.run_id = 1;
    let actions = app.update(agent_msg(event));
    assert_eq!(app.exit_request, expected);
    assert!(actions.is_empty());
}

#[test]
fn reset_session_clears_exit_request_source() {
    let mut app = test_app();
    app.exit_when_done(None);
    app.status = Status::Streaming;
    app.run_id = 1;
    app.update(agent_msg(AgentEvent::Done {
        usage: TokenUsage::default(),
        cost: None,
        list_cost: None,
        context_size: 0,
        context_window: 0,
        num_turns: 1,
        reason: DoneReason::EndTurn,
    }));

    app.reset_session();

    assert_eq!(app.exit_request, ExitRequest::None);
}

#[test]
fn toggle_mode_state_machine() {
    let tab = |app: &mut App| app.update(Msg::Key(key(KeyCode::Tab)));

    let mut app = test_app();
    assert_eq!(app.state.mode, Mode::Build);

    tab(&mut app);
    assert_eq!(app.state.mode, Mode::Plan);
    let first_path = app.state.plan.path().unwrap().to_path_buf();
    assert!(first_path.to_str().unwrap().contains("plans"));

    tab(&mut app);
    assert_eq!(app.state.mode, Mode::Build);
    assert!(!app.state.plan.is_ready());

    tab(&mut app);
    assert_eq!(app.state.mode, Mode::Plan);
    assert_eq!(app.state.plan.path().unwrap(), first_path);

    app.state.plan.offer(PLAN_V1);
    tab(&mut app);
    assert_eq!(app.state.mode, Mode::Build);
    assert!(app.state.plan.is_ready());
    assert_eq!(app.state.plan.path().unwrap(), first_path);

    app.state.mode = Mode::Build;
    app.status = Status::Streaming;
    app.run_id = 1;
    tab(&mut app);
    assert_eq!(app.state.mode, Mode::Plan);
    assert_eq!(app.state.plan.path().unwrap(), first_path);
}

#[test]
fn altgr_chars_not_swallowed_by_ctrl_handler() {
    let mut app = test_app();
    let altgr_backslash = KeyEvent {
        code: KeyCode::Char('\\'),
        modifiers: KeyModifiers::CONTROL | KeyModifiers::ALT,
        kind: crossterm::event::KeyEventKind::Press,
        state: crossterm::event::KeyEventState::NONE,
    };
    app.update(Msg::Key(key(KeyCode::Char('h'))));
    app.update(Msg::Key(key(KeyCode::Char('i'))));
    app.update(Msg::Key(altgr_backslash));
    assert_eq!(app.input_box.buffer.value(), "hi\\");
}

#[test_case(kb::UNDO.to_key_event()                                ; "alt_z")]
#[test_case(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::SUPER) ; "super_z")]
fn undo_key_rewinds_a_multi_line_paste_then_the_typing(undo: KeyEvent) {
    let mut app = test_app();
    app.update(Msg::Key(key(KeyCode::Char('h'))));
    app.update(Msg::Key(key(KeyCode::Char('i'))));
    app.update(Msg::Paste("one\ntwo\nthree".into()));
    app.update(Msg::Key(undo));
    assert_eq!(app.input_box.buffer.value(), "hi");
    app.update(Msg::Key(undo));
    assert_eq!(app.input_box.buffer.value(), "");
}

#[test_case(Status::Idle      ; "idle")]
#[test_case(Status::Streaming ; "streaming")]
fn paste_works_regardless_of_status(status: Status) {
    let mut app = test_app();
    app.status = status;
    app.update(Msg::Paste("pasted".into()));
    assert_eq!(app.input_box.buffer.value(), "pasted");
}

#[test_case("a\rb\rc",       "a\nb\nc"       ; "bare_cr")]
#[test_case("a\r\nb\r\nc",   "a\nb\nc"       ; "crlf")]
#[test_case("a\r\nb\rc\nd",  "a\nb\nc\nd"    ; "mixed")]
fn paste_normalizes_line_endings(input: &str, expected: &str) {
    let mut app = test_app();
    app.update(Msg::Paste(input.into()));
    assert_eq!(app.input_box.buffer.value(), expected);
}

#[test]
fn paste_file_path_triggers_image_load() {
    let _runtime = enter_runtime();
    let mut app = test_app();
    app.update(Msg::Paste("file:///tmp/nonexistent.png".into()));
    assert!(!app.paste_rx.is_empty());
    assert_eq!(app.input_box.buffer.value(), "");
}

#[test]
fn paste_loads_every_image_path_in_the_text() {
    let _runtime = enter_runtime();
    let mut app = test_app();
    app.update(Msg::Paste(
        "file:///tmp/one.png\nnot an image\nfile:///tmp/two.jpg".into(),
    ));
    assert_eq!(app.paste_rx.len(), 2);
    assert_eq!(app.input_box.buffer.value(), "");
}

#[test_case(Some(PRIMARY_TEXT), PRIMARY_TEXT ; "selection_inserted")]
#[test_case(None,               ""           ; "empty_selection_ignored")]
fn primary_selection_read_lands_on_tick(selection: Option<&str>, expected: &str) {
    let mut app = test_app();
    let (tx, rx) = oneshot::channel();
    app.mouse_paste_rx.push(rx);
    tx.send(selection.map(String::from)).unwrap();
    assert_eq!(app.tick(), Dirty::YES);
    assert_eq!(app.input_box.buffer.value(), expected);
    assert!(app.mouse_paste_rx.is_empty());
}

#[test]
fn clipboard_text_lands_in_input_and_clears_flash() {
    let mut app = test_app();
    app.status_bar.flash(READING_CLIPBOARD_MSG.into());
    let (tx, rx) = oneshot::channel();
    app.paste_rx.push(rx);
    assert!(
        tx.send(Ok(PastedContent::Text(CLIPBOARD_TEXT.into())))
            .is_ok()
    );
    let _ = app.tick();
    assert_eq!(app.input_box.buffer.value(), CLIPBOARD_TEXT);
    assert_eq!(app.status_bar.flash_text(), None);
}

#[test]
fn submit_during_streaming_queues_message() {
    let mut app = test_app();
    app.update(Msg::Key(key(KeyCode::Char('a'))));
    let actions = app.update(Msg::Key(key(KeyCode::Enter)));
    assert!(matches!(&actions[0], Action::SendMessage(_)));
    assert_eq!(app.status, Status::Streaming);

    app.update(Msg::Key(key(KeyCode::Char('b'))));
    let actions = app.update(Msg::Key(key(KeyCode::Enter)));
    assert!(actions.is_empty());
    assert_eq!(app.queue.len(), 1);
}

#[test]
fn queue_item_consumed_pushes_deferred_user_message() {
    let mut app = test_app();
    type_and_submit(&mut app, "first");
    assert_eq!(app.main_chat().message_count(), 1);

    app.queue_and_notify(queued_msg("queued"));
    assert_eq!(
        app.main_chat().message_count(),
        1,
        "queueing while streaming must not render the bubble yet",
    );

    app.update(agent_msg_with_run_id(
        AgentEvent::QueueItemConsumed {
            text: "queued".into(),
            images: Vec::new(),
        },
        app.run_id,
    ));

    assert_eq!(app.main_chat().message_count(), 2);
    assert_eq!(app.main_chat().last_message_text(), "queued");
    assert_eq!(
        app.main_chat().last_message_role(),
        Some(&DisplayRole::User),
    );
}

/// Restored queue items start runs without `start_run`, so the consumed
/// event is the only signal that the agent went busy: it must flip status
/// or the busy-guard and esc-to-cancel stay off during the whole run.
#[test]
fn queue_item_consumed_marks_agent_streaming() {
    let mut app = test_app();
    assert_eq!(app.status, Status::Idle);

    app.update(agent_msg_with_run_id(
        AgentEvent::QueueItemConsumed {
            text: "restored".into(),
            images: Vec::new(),
        },
        app.run_id,
    ));

    assert_eq!(app.status, Status::Streaming);
}

#[test_case(AGENT_ERROR_MSG.into(), AGENT_ERROR_MSG.into() ; "kept_whole")]
#[test_case(
    MULTIBYTE_ERROR_CHAR.repeat(ERROR_BUBBLE_MAX_CHARS + 1),
    format!("{}{TRUNCATION_PREFIX}", MULTIBYTE_ERROR_CHAR.repeat(ERROR_BUBBLE_MAX_CHARS))
    ; "capped_on_char_boundary"
)]
fn agent_error_lands_in_chat(message: String, expected: String) {
    let mut app = test_app();
    app.run_id = 1;
    app.update(agent_msg(agent_error(message)));
    assert_eq!(app.chats[0].last_message_role(), Some(&DisplayRole::Error));
    assert_eq!(app.chats[0].last_message_text(), expected);
}

#[test_case(error_app as fn(&mut App) ; "error")]
#[test_case(cancel_app as fn(&mut App) ; "cancel")]
fn clears_queue(terminate: fn(&mut App)) {
    let mut app = app_with_queued_message();
    terminate(&mut app);
    assert!(app.queue.is_empty());
}

#[test_case("/compact" ; "slash_command")]
#[test_case("exit" ; "exit_keyword")]
#[test_case("!ls" ; "shell_prefix")]
fn submit_prompt_never_interprets_text(text: &str) {
    let mut app = test_app();
    match app.submit_prompt(queued_msg(text)) {
        SubmitOutcome::Started(actions) => {
            assert!(matches!(&actions[0], Action::SendMessage(_)))
        }
        _ => panic!("raw prompt must start the agent"),
    }
}

#[test]
fn submit_prompt_queues_while_streaming() {
    let mut app = test_app();
    app.status = Status::Streaming;
    assert!(matches!(
        app.submit_prompt(queued_msg("hi")),
        SubmitOutcome::Queued
    ));
    assert_eq!(app.queue.len(), 1);
}

#[test_case(test_app as fn() -> App, "   ", queue::EMPTY_PROMPT_ERR ; "blank_text")]
#[test_case(streaming_app_without_queue, "hi", queue::NO_QUEUE_ERR ; "streaming_without_shared_queue")]
fn submit_prompt_rejects(mk: fn() -> App, text: &str, expected: &str) {
    let mut app = mk();
    match app.submit_prompt(queued_msg(text)) {
        SubmitOutcome::Rejected(e) => assert_eq!(e, expected),
        _ => panic!("expected rejection"),
    }
}

fn streaming_app_without_queue() -> App {
    let dir = StateDir::from_path(env::temp_dir());
    let mut app = build_app(dir.clone(), Arc::new(test_writer(dir)));
    app.status = Status::Streaming;
    app
}

fn session_rule() -> PermissionRule {
    PermissionRule {
        tool: ToolKey::parse("bash").unwrap(),
        scope: None,
        effect: Effect::Allow,
    }
}

fn queued_msg(text: &str) -> QueuedMessage {
    QueuedMessage {
        text: text.into(),
        images: vec![],
    }
}

fn app_with_queued_message() -> App {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;
    app.queue_and_notify(queued_msg("queued"));
    app
}

fn palette_open(app: &mut App) -> bool {
    app.command_palette.is_active(&app.input_box.buffer)
}

fn type_and_submit(app: &mut App, text: &str) -> Vec<Action> {
    for c in text.chars() {
        app.update(Msg::Key(key(KeyCode::Char(c))));
    }
    app.update(Msg::Key(key(KeyCode::Enter)))
}

pub(crate) fn cancel_app(app: &mut App) {
    app.last_esc = Some(Instant::now());
    app.update(Msg::Key(key(KeyCode::Esc)));
}

pub(crate) fn error_app(app: &mut App) {
    app.update(agent_msg(agent_error(AGENT_ERROR_MSG)));
}

/// Splits the line the way the palette does, so a test can write what the
/// user types.
fn cmd(cmdline: &str) -> ParsedCommand {
    let (name, args) = cmdline
        .split_once(char::is_whitespace)
        .unwrap_or((cmdline, ""));
    ParsedCommand {
        name: name.to_string(),
        args: args.trim().to_string(),
        bang: false,
    }
}

fn type_slash(app: &mut App) {
    app.update(Msg::Key(key(KeyCode::Char('/'))));
}

#[test]
fn late_lua_command_owes_one_frame_for_an_unmatched_query() {
    let mut app = app_without_splash();
    let (writer, reader) = maki_lua::test_support::lua_command_writer_pair();
    app.command_palette = CommandPalette::new(Arc::from([]), McpSnapshotReader::empty(), reader);
    app.input_box.buffer.set_value(RUNNING_PLUGIN_COMMAND);
    assert!(!palette_open(&mut app));

    assert_owes_one_frame(&mut app, || {
        writer.publish(vec![LuaCommandInfo {
            name: RUNNING_PLUGIN_COMMAND.into(),
            description: String::new().into(),
            plugin: RUNNING_PLUGIN.into(),
            reach: only(Permission::Run),
            max_args: 0,
        }]);
    });
    assert!(palette_open(&mut app));
}

#[test]
fn typing_filters_palette() {
    let mut app = test_app();
    type_slash(&mut app);
    app.update(Msg::Key(key(KeyCode::Char('n'))));
    assert!(palette_open(&mut app));

    app.update(Msg::Key(key(KeyCode::Char('z'))));
    assert!(!palette_open(&mut app));
}

#[test]
fn enter_executes_new_command() {
    let mut app = test_app();
    type_slash(&mut app);
    app.update(Msg::Key(key(KeyCode::Char('n'))));
    let actions = app.update(Msg::Key(key(KeyCode::Enter)));
    assert!(matches!(&actions[0], Action::NewSession(_)));
    assert!(!palette_open(&mut app));
}

#[test]
fn ctrl_c_closes_palette() {
    let mut app = test_app();
    type_slash(&mut app);
    assert!(palette_open(&mut app));

    app.update(Msg::Key(kb::QUIT.to_key_event()));
    assert!(!palette_open(&mut app));
}

/// The event exists so plugins can drop what belonged to the session that
/// ended. Naming its replacement makes every such handler a no-op.
#[test]
fn session_reset_names_the_session_that_ended() {
    let mut app = test_app();
    let probe = probe_events(&mut app);
    let ended = app.state.session.id.to_string();

    app.reset_session();

    let (event, data) = probe.try_recv_autocmd().expect("SessionReset fired");
    assert_eq!(event, "SessionReset");
    assert_eq!(data["session_id"], serde_json::json!(ended));
    let (ended_id, reason) = probe.try_recv_end_session().expect("SessionEnd queued");
    assert_eq!(ended_id.to_string(), ended);
    assert_eq!(reason, SessionEndReason::Reset);
    assert_ne!(
        app.state.session.id.to_string(),
        ended,
        "reset must have installed a different session, or this proves nothing"
    );
}

#[test]
fn reset_session_clears_plan() {
    let mut app = test_app();
    app.state.token_usage.input = 500;
    app.state.subsidised_list_cost = Some(STORED_COST);
    app.chats[0].context_size = 1000;
    app.state.mode = Mode::Build;
    app.state.plan = restored_plan("plan.md");
    app.queue_and_notify(queued_msg("q"));
    app.queue.set_focus_at(0, &app.view);
    app.help_modal.toggle();
    let (_tx, rx) = unbounded_channel::<BtwEvent>();
    app.btw_modal.open("q", rx);
    let actions = app.reset_session();
    assert!(matches!(&actions[0], Action::NewSession(_)));
    assert_eq!(app.status, Status::Idle);
    assert_eq!(app.state.token_usage.input, 0);
    assert_eq!(app.state.subsidised_list_cost, None);
    assert_eq!(app.chats[0].context_size, 0);
    assert_eq!(app.state.mode, Mode::Build);
    assert_eq!(app.state.plan, PlanState::None);
    assert!(app.queue.is_empty());
    assert!(app.recoverable_queue.is_empty());
    assert_eq!(app.chats.len(), 1);
    assert_eq!(app.chats[0].name, "Main");
    assert_eq!(app.active_chat, 0);
    assert!(app.chat_index.is_empty());
    assert!(app.queue.focus(&app.view).is_none());
    assert!(!app.help_modal.is_open());
    assert!(!app.btw_modal.is_open());
}

/// A new session inheriting the plan path, the draft or the queue of the one it
/// started from would take over work it never did, and the checkpoint here is
/// what puts all of that in the old session's meta. The whole meta is asserted,
/// so a field that starts riding along cannot slip by.
#[test]
fn blank_session_carries_the_settings_that_outlive_a_turn() {
    let mut app = test_app();
    app.state.thinking = ThinkingConfig::Effort(Effort::High);
    app.state.fast = true;
    app.state.workflow = true;
    app.state.mode = Mode::Plan;
    app.state.plan = restored_plan("plan.md");
    app.state.context_size = MEASURED_CONTEXT;
    app.state.context_window = Some(CAPPED_CONTEXT);
    app.input_box.set_input("half a thought");
    app.queue_and_notify(queued_msg("q"));
    app.permissions.load_session_rules(vec![session_rule()]);
    app.permissions.set_session_yolo(Some(true));
    app.checkpoint();

    let session = app.blank_session().session;

    assert_eq!(
        session.meta,
        SessionMeta {
            mode: Some(StoredMode::Plan),
            thinking: Some(StoredThinking::Effort {
                level: Effort::High
            }),
            fast: true,
            workflow: true,
            yolo: Some(true),
            ..Default::default()
        }
    );
    assert!(session.messages().is_empty());
    assert_eq!(session.model, app.state.model.spec());
    assert_eq!(session.cwd, app.state.session.cwd);
}

/// `maki.session.new` lays its document over this same blank session, so a
/// plugin's "new session" starts where `Ctrl-N` would. A blank one keeps the
/// tab's yolo like `Ctrl-N` does, and a conversation never brings it along.
#[test_case(Vec::new(), Some(true) ; "blank_keeps_yolo")]
#[test_case(vec![Message::user(DOCUMENT_TEXT.into())], None ; "conversation_drops_yolo")]
fn a_plugin_made_session_starts_from_the_focused_tab(messages: Vec<Message>, yolo: Option<bool>) {
    let mut app = test_app();
    app.state.fast = true;
    app.state.workflow = true;
    app.permissions.set_session_yolo(Some(true));
    let transcript = Transcript {
        messages,
        ..Default::default()
    };

    let session = app.session_from(transcript).unwrap().session;

    assert_eq!(session.cwd, app.state.session.cwd);
    assert_eq!(session.model, app.state.model.spec());
    assert!(session.meta.fast);
    assert!(session.meta.workflow);
    assert_eq!(session.meta.yolo, yolo);
}

/// Without `prompt` or `focus`, `maki.session.new` only stores, and a bad
/// document has to fail before anything reaches the disk.
#[test_case(None ; "a_valid_document_is_stored")]
#[test_case(Some(UNKNOWN_THINKING) ; "an_invalid_document_answers_its_error_and_stores_nothing")]
fn a_plugin_made_session_is_stored_only_when_valid(thinking: Option<&str>) {
    let (_tmp, dir, _writer, app) = tempdir_app();
    let transcript = Transcript {
        thinking: thinking.map(str::to_owned),
        messages: vec![Message::user(DOCUMENT_TEXT.into())],
        ..Default::default()
    };

    let stored = app
        .session_from(transcript)
        .map(|open| open.store(&dir).unwrap());

    let listed: Vec<MakiId> = AppSession::list_all(&dir)
        .unwrap()
        .into_iter()
        .map(|summary| summary.id)
        .collect();
    match (thinking, stored) {
        (None, Ok(id)) => assert_eq!(listed, [id]),
        (Some(bad), Err(e)) => {
            let expected = TranscriptError::from(ThinkingParseError::Unknown(bad.into()));
            assert_eq!(e, expected.to_string());
            assert!(listed.is_empty());
        }
        (_, stored) => panic!("unexpected outcome {stored:?}"),
    }
}

/// A history that repairs down to nothing would be a dead entry in the
/// picker, so it is refused at the write rather than stored empty.
#[test]
fn a_plugin_made_session_without_messages_is_not_stored() {
    let (_tmp, dir, _writer, app) = tempdir_app();
    let emptied = Message {
        content: Vec::new(),
        ..Message::user(DOCUMENT_TEXT.into())
    };
    let transcript = Transcript {
        messages: vec![emptied],
        ..Default::default()
    };

    let error = app
        .session_from(transcript)
        .unwrap()
        .store(&dir)
        .unwrap_err();

    assert_eq!(error.to_string(), NOTHING_TO_STORE);
    assert!(AppSession::list_all(&dir).unwrap().is_empty());
}

/// `maki.session.export` answers an open tab from memory, so a turn that has
/// not reached disk and a setting changed since the last checkpoint both
/// travel.
#[test_case(true ; "from_the_agents_mirror")]
#[test_case(false ; "from_a_tab_whose_agent_never_started")]
fn a_tab_exports_its_unsaved_messages_and_live_settings(agent_started: bool) {
    let mut app = test_app();
    let unsaved = vec![Message::user(DOCUMENT_TEXT.into())];
    if agent_started {
        let mirror = HistorySnapshot::new(unsaved.clone());
        app.shared_history = Some(Arc::new(ArcSwap::from_pointee(mirror)));
    } else {
        app.state.session_mut().push_message(unsaved[0].clone());
    }
    app.state.fast = true;
    app.state.mode = Mode::Plan;

    let export = app.export();

    assert_eq!(*export.messages, unsaved);
    assert!(export.header.fast);
    assert_eq!(export.header.mode, Some(StoredMode::Plan));
}

/// A setting written into the meta but never read back still opens the tab
/// wrong, so only the round trip through a whole `App` proves `Ctrl-N` works.
/// Yolo rides in the permission manager rather than in `SessionState`, which
/// is how it stayed unchecked while the rest was covered.
#[test]
fn a_spawned_tab_opens_on_the_settings_it_was_started_with() {
    let mut app = test_app();
    set_opus_model(&mut app);
    app.state.thinking = ThinkingConfig::Effort(Effort::High);
    app.state.fast = true;
    app.state.workflow = true;
    app.state.mode = Mode::Plan;
    app.permissions.toggle_yolo();

    let spawned = spawned_app(app.blank_session(), test_permissions(false));

    assert_eq!(spawned.state.thinking, app.state.thinking);
    assert_eq!(spawned.state.fast, app.state.fast);
    assert_eq!(spawned.state.workflow, app.state.workflow);
    assert_eq!(spawned.state.mode, app.state.mode);
    assert!(
        spawned.permissions.is_yolo(),
        "the toggle is the user's, so it opens the next tab too"
    );
    assert!(
        spawned.state.plan.path().is_some(),
        "a plan-mode tab owes itself a plan file"
    );
}

/// `--yolo` seeds the prototype every tab forks from, and `/yolo` off only ever
/// reaches the fork the tab holds. A new tab that trusts its fork reopens
/// auto-approving everything, so the meta `blank_session` just wrote is the one
/// place that answer survives.
#[test]
fn a_spawned_tab_honours_the_yolo_turned_off_under_the_flag() {
    let prototype = test_permissions(true);
    let app = spawned_app(
        tmp_tab(AppSession::new(TEST_MODEL_SPEC, TEST_CWD)),
        Arc::new(prototype.fork()),
    );
    assert!(app.permissions.is_yolo(), "--yolo seeds the first tab");

    app.permissions.toggle_yolo();
    let session = app.blank_session();
    assert_eq!(session.session.meta.yolo, Some(false));

    let spawned = spawned_app(session, Arc::new(prototype.fork()));

    assert!(
        !spawned.permissions.is_yolo(),
        "forking the prototype must not bring the flag back"
    );
}

#[test]
fn reset_session_assigns_new_plan_path_in_plan_mode() {
    let mut app = test_app();
    app.state.mode = Mode::Plan;
    app.state.plan = PlanState::Drafting(PathBuf::from("old-plan.md"));
    app.reset_session();
    assert_eq!(app.state.mode, Mode::Plan);
    assert!(app.state.plan.path().is_some());
    assert_ne!(app.state.plan.path(), Some(Path::new("old-plan.md")));
}

/// The model often writes the plan and keeps polishing it, so the end of one
/// turn shows nothing while more work may be queued. Once the agent is done
/// the plan is shown. A turn that leaves it alone shows nothing, so answering
/// a question does not pop a closed form back, and a changed plan is shown
/// again.
#[test]
fn a_plan_is_shown_once_per_revision_when_the_agent_is_done() {
    let mut app = test_app();
    let probe = probe_events(&mut app);
    let _dir = draft_plan(&mut app, PLAN_V1);
    let path = app.state.plan.path().unwrap().display().to_string();
    app.status = Status::Streaming;
    app.run_id = 1;

    end_turn(&mut app);
    assert!(!app.plan_form.is_visible(), "more work may be queued");

    app.on_queue_drained();
    assert!(app.plan_form.is_visible());
    assert_eq!(plan_ready_paths(&probe), [path.as_str()]);
    app.update(Msg::Key(key(KeyCode::Esc)));

    drain_turn(&mut app);
    assert!(!app.plan_form.is_visible());
    assert!(plan_ready_paths(&probe).is_empty());

    rewrite_plan(&app, PLAN_V2);
    drain_turn(&mut app);
    assert!(app.plan_form.is_visible());
    assert_eq!(plan_ready_paths(&probe), [path.as_str()]);
    assert_eq!(plan_cards(&app), [PLAN_V1, PLAN_V2]);
}

/// After an error the user has that to deal with first, and build mode has
/// no plan to review.
#[test_case(|app: &mut App| app.state.mode = Mode::Build ; "in_build_mode")]
#[test_case(|app: &mut App| app.status = Status::error(TURN_FAILED.into()) ; "after_an_error")]
fn no_plan_is_offered(setup: fn(&mut App)) {
    let mut app = test_app();
    let probe = probe_events(&mut app);
    let _dir = draft_plan(&mut app, PLAN_V1);
    setup(&mut app);

    app.on_queue_drained();

    assert!(!app.plan_form.is_visible());
    assert!(!app.state.plan.is_ready());
    assert!(plan_ready_paths(&probe).is_empty());
}

/// With nothing layering the plan form there is nothing to ask, so a stock
/// install opens it in the same frame the plan lands.
#[test_case(false ; "no_host_at_all")]
#[test_case(true ; "a_host_with_no_layer")]
fn an_unlayered_plan_form_opens_without_asking(hosted: bool) {
    let mut app = test_app();
    let _probe = hosted.then(|| {
        let (handle, probe) = probed_event_handle();
        app.lua_event_handle = handle;
        probe
    });
    let _dir = draft_plan(&mut app, PLAN_V1);
    app.offer_plan_revision();

    assert!(app.plan_form.is_visible());
    assert!(app.plan_answers.form.is_none(), "nothing to wait for");
}

/// With a layer on the slot the form waits for the chain instead of flashing
/// open in front of whatever the plugin is about to draw. That goes for a
/// form still up for an older revision too.
#[test]
fn a_layered_plan_form_waits_for_the_slots() {
    let mut app = test_app();
    let (handle, _probe) = maki_lua::test_support::probed_event_handle_layering_plan_form();
    app.lua_event_handle = handle;
    let _dir = draft_plan(&mut app, PLAN_V1);
    app.plan_form.on_plan_ready();

    app.offer_plan_revision();

    assert!(!app.plan_form.is_visible(), "the chains answer first");
    assert!(app.plan_answers.form.is_some());
}

fn plugin_row(id: &str) -> maki_lua::PlanFormRow {
    maki_lua::PlanFormRow {
        id: id.to_owned(),
        label: PLUGIN_ROW_LABEL.to_owned(),
        desc: String::new(),
        action: None,
        plugin: Some(Arc::from(PLUGIN_ROW_OWNER)),
    }
}

fn plan_menu(rows: Vec<maki_lua::PlanFormRow>) -> maki_lua::PlanMenu {
    maki_lua::PlanMenu {
        generation: PLAN_MENU_GENERATION,
        rows,
    }
}

/// Arms the form's answer slot with a wait that has not run out yet.
fn awaiting_plan_form(app: &mut App) -> oneshot::Sender<Option<maki_lua::PlanMenu>> {
    let (tx, rx) = oneshot::channel();
    app.plan_answers.form = Some((Instant::now() + WAIT_AHEAD, rx));
    tx
}

/// The chain's answer: a list of rows opens the form with it, and `None` is
/// a layer having taken the surface over.
#[test_case(Some(vec![]), true ; "an_empty_menu_falls_back_to_the_builtin")]
#[test_case(Some(vec![PLUGIN_ROW_ID]), true ; "a_layer_shaped_the_menu")]
#[test_case(None, false ; "a_layer_took_the_surface")]
fn the_plan_form_slot_answer_drives_the_form(answer: Option<Vec<&str>>, visible: bool) {
    let mut app = test_app();
    let tx = awaiting_plan_form(&mut app);

    let menu = answer.map(|ids| plan_menu(ids.into_iter().map(plugin_row).collect()));
    tx.send(menu).unwrap();
    assert_eq!(app.tick_plan_form(), Dirty::from(visible));

    assert_eq!(app.plan_form.is_visible(), visible);
    assert!(
        app.plan_answers.form.is_none(),
        "the answer is consumed once"
    );
}

/// A layer that took the surface over for this draft must not leave the last
/// draft's rows behind, or the plan-toggle key shows a menu whose handlers
/// answer for a plan that is no longer on screen.
#[test]
fn a_layer_taking_the_surface_drops_the_previous_menu() {
    let mut app = test_app();
    app.plan_form
        .open_with(plan_menu(vec![plugin_row(PLUGIN_ROW_ID)]));
    let tx = awaiting_plan_form(&mut app);

    tx.send(None).unwrap();
    assert_eq!(app.tick_plan_form(), Dirty::YES);

    assert_eq!(app.plan_form.menu(), &builtin_menu());
}

/// A host that dropped the reply cannot be drawing the plan either, so the
/// built-in form is what is left.
#[test]
fn a_dropped_plan_form_answer_opens_the_builtin() {
    let mut app = test_app();
    let tx = awaiting_plan_form(&mut app);
    drop(tx);

    assert_eq!(app.tick_plan_form(), Dirty::YES);
    assert!(app.plan_form.is_visible());
    assert!(app.plan_answers.form.is_none());
}

/// An unanswered chain leaves the form closed while there is still time on
/// the clock, and the plan-toggle key reopens the built-in in the meantime.
#[test]
fn a_silent_plan_form_slot_leaves_the_form_closed() {
    let mut app = test_app();
    let _tx = awaiting_plan_form(&mut app);

    assert_eq!(app.tick_plan_form(), Dirty::NO);

    assert!(!app.plan_form.is_visible());
    assert!(app.plan_answers.form.is_some(), "still waiting");
}

/// The host bounds the chains, but not the queue in front of them, where a
/// `/reload` or a long tool call can leave the draft with no surface at all.
#[test]
fn a_plan_form_answer_that_never_comes_falls_back_to_the_builtin() {
    let mut app = test_app();
    let (_tx, rx) = oneshot::channel::<Option<maki_lua::PlanMenu>>();
    app.plan_answers.form = Some((Instant::now() - WAIT_AHEAD, rx));

    assert_eq!(app.tick_plan_form(), Dirty::YES);

    assert!(app.plan_form.is_visible());
    assert_eq!(app.plan_form.menu(), &builtin_menu());
    assert_eq!(app.status_bar.flash_text(), Some(FLASH_PLAN_FORM_SLOW));
}

/// Arms the pick slot with a wait that has not run out yet, as a live pick
/// of a plugin row that kept {then}.
fn awaiting_plan_action(
    app: &mut App,
    then: Option<maki_lua::PlanRowAction>,
) -> oneshot::Sender<PlanActionOutcome> {
    let (tx, rx) = oneshot::channel();
    let pick = app.plan_answers.abandon();
    app.plan_answers.action = Some(PlanAction {
        pick,
        then,
        deadline: Instant::now() + WAIT_AHEAD,
        answer: rx,
    });
    tx
}

/// Handler-then-action: the built-in outcome the row kept runs once the
/// handler answers, and the actions it produces are picked up by the event
/// loop instead of being lost with the tick that made them.
#[test]
fn a_plugin_row_handler_that_agrees_runs_the_builtin_action() {
    let mut app = test_app();
    let _dir = draft_plan(&mut app, PLAN_V1);
    app.state.plan.offer(PLAN_V1);
    let tx = awaiting_plan_action(&mut app, Some(maki_lua::PlanRowAction::Implement));

    tx.send(PlanActionOutcome::Proceed).unwrap();
    assert_eq!(app.tick(), Dirty::YES);

    assert_eq!(app.state.mode, Mode::Build, "implementing is build mode");
    assert!(
        !app.pending_actions.is_empty(),
        "the implement prompt has to reach the event loop"
    );
}

/// A handler that says no keeps the built-in outcome from running, which is
/// what lets a plugin gate a built-in row on a check of its own. A veto says
/// nothing to the user.
#[test]
fn a_plugin_row_handler_that_declines_drops_the_builtin_action() {
    let mut app = test_app();
    app.state.mode = Mode::Plan;
    app.state.plan = restored_plan(PLAN_DRAFT_PATH);
    let tx = awaiting_plan_action(&mut app, Some(maki_lua::PlanRowAction::Implement));

    tx.send(PlanActionOutcome::Vetoed).unwrap();
    assert_eq!(app.tick(), Dirty::YES);

    assert_eq!(app.state.mode, Mode::Plan);
    assert!(app.pending_actions.is_empty());
    assert_eq!(
        app.status_bar.flash_text(),
        None,
        "a veto is not a failure to report"
    );
}

/// A handler that failed is not one that declined: the user pressed a key,
/// the menu vanished, and neither outcome happened.
#[test]
fn a_plugin_row_handler_that_failed_is_flashed() {
    let mut app = test_app();
    app.state.mode = Mode::Plan;
    app.state.plan = restored_plan(PLAN_DRAFT_PATH);
    let tx = awaiting_plan_action(&mut app, Some(maki_lua::PlanRowAction::Implement));

    tx.send(PlanActionOutcome::Failed).unwrap();
    assert_eq!(app.tick(), Dirty::YES);

    assert_eq!(app.state.mode, Mode::Plan);
    assert_eq!(
        app.status_bar.flash_text(),
        Some(FLASH_PLAN_ACTION_FAILED),
        "a failed pick must not look like a veto"
    );
}

/// The user pressed a key and the menu vanished, so a pick the host never
/// took has to say so.
#[test]
fn a_pick_the_host_never_took_is_flashed() {
    let mut app = test_app();
    let tx = awaiting_plan_action(&mut app, None);
    drop(tx);

    assert_eq!(app.tick(), Dirty::YES);

    assert!(app.plan_answers.action.is_none());
    assert_eq!(
        app.status_bar.flash_text(),
        Some(FLASH_PLAN_ACTION_LOST),
        "a dropped pick must not be silent"
    );
}

/// A handler parked past the window the UI gives it reads like one that
/// never reached the host, since the form is gone either way.
#[test]
fn a_parked_plan_row_handler_gives_up_and_flashes() {
    let mut app = test_app();
    let (_tx, rx) = oneshot::channel();
    let pick = app.plan_answers.abandon();
    app.plan_answers.action = Some(PlanAction {
        pick,
        then: Some(maki_lua::PlanRowAction::Implement),
        deadline: Instant::now() - WAIT_AHEAD,
        answer: rx,
    });

    assert_eq!(app.tick(), Dirty::YES);

    assert!(app.plan_answers.action.is_none());
    assert!(
        app.pending_actions.is_empty(),
        "the outcome the row kept does not run in the handler's place"
    );
    assert_eq!(
        app.status_bar.flash_text(),
        Some(FLASH_PLAN_ACTION_LOST),
        "a pick that ran out of time must not be silent"
    );
}

/// A pick of a plugin row that kept the implement outcome, stamped with
/// {pick} so a test can re-arm the same one the user made.
fn plan_pick_action(pick: u64, answer: oneshot::Receiver<PlanActionOutcome>) -> PlanAction {
    PlanAction {
        pick,
        then: Some(maki_lua::PlanRowAction::Implement),
        deadline: Instant::now() + WAIT_AHEAD,
        answer,
    }
}

/// The handler answers long after the key press, and the user may have picked
/// something else by then. Without this, a built-in row picked while a
/// handler is parked implements the plan once immediately and once more when
/// the handler comes back.
#[test]
fn a_stale_pick_answer_cannot_fire_a_second_implement() {
    let mut app = test_app();
    let _dir = draft_plan(&mut app, PLAN_V1);
    app.state.plan.offer(PLAN_V1);
    let (tx, rx) = oneshot::channel();
    let (_parked_tx, parked) = oneshot::channel();
    let pick = app.plan_answers.abandon();
    app.plan_answers.action = Some(plan_pick_action(pick, parked));

    // The user reopens the form and picks a built-in row while the handler is
    // still parked.
    app.plan_form.open_with(builtin_menu());
    let immediate = app.handle_plan_form_action(PlanFormAction::Implement);
    assert!(!immediate.is_empty(), "the built-in row runs straight away");

    // Re-armed the way a path that only cleared the form would leave it: the
    // pick the answer carries is the half that retires it.
    app.plan_answers.action = Some(plan_pick_action(pick, rx));
    tx.send(PlanActionOutcome::Proceed).unwrap();
    let _ = app.tick();

    assert!(
        app.pending_actions.is_empty(),
        "the stale answer must not implement the plan a second time"
    );
    assert!(
        app.plan_answers.action.is_none(),
        "and is consumed for good"
    );
}

/// A row handler that starts its own run has taken the session over, so the
/// Implement its row kept must not start a second run when the handler says
/// yes. A menu the chain is still building is for the plan the run leaves
/// alone, so it still shows once the run ends.
#[test]
fn a_new_run_drops_the_picked_row_outcome_but_not_the_menu() {
    let mut app = test_app();
    let _dir = draft_plan(&mut app, PLAN_V1);
    app.state.plan.offer(PLAN_V1);
    let outcome_tx = awaiting_plan_action(&mut app, Some(maki_lua::PlanRowAction::Implement));
    let menu_tx = awaiting_plan_form(&mut app);

    let SubmitOutcome::Started(_) = app.submit_prompt(queued_msg("go")) else {
        panic!("a raw prompt must start a run");
    };
    let _ = outcome_tx.send(PlanActionOutcome::Proceed);
    let _ = menu_tx.send(Some(plan_menu(vec![])));
    let _ = app.tick();
    app.status = Status::Idle;

    assert_eq!(app.state.mode, Mode::Plan, "implemented a second time");
    assert!(app.plan_form_active());
    assert_eq!(app.status_bar.flash_text(), None);
}

/// A `/new` while a handler is parked: the draft the row was picked from is
/// gone and the session it would implement in is not the one the user picked
/// in, so the answer submits nothing.
#[test]
fn a_pick_answered_after_a_session_reset_submits_nothing() {
    let mut app = test_app();
    app.state.mode = Mode::Plan;
    app.state.plan = restored_plan(PLAN_DRAFT_PATH);
    let (tx, rx) = oneshot::channel();
    let (_parked_tx, parked) = oneshot::channel();
    let pick = app.plan_answers.abandon();
    app.plan_answers.action = Some(plan_pick_action(pick, parked));
    let before = app.state.session.id;

    app.reset_session();
    assert_ne!(app.state.session.id, before, "a reset is a new session");
    assert!(
        app.plan_answers.action.is_none(),
        "the reset retires the pick in flight"
    );

    // Re-armed the way a reset path that only cleared the form would leave
    // it: the pick the answer carries is the other half of the invariant.
    app.plan_answers.action = Some(plan_pick_action(pick, rx));
    tx.send(PlanActionOutcome::Proceed).unwrap();
    let _ = app.tick();

    assert!(
        app.pending_actions.is_empty(),
        "an unrequested implement must not reach the event loop"
    );
    assert_eq!(
        app.state.mode,
        Mode::Plan,
        "and the fresh session stays in plan mode"
    );
}

/// The same hole through a tab switch, which swaps the session in place. The
/// menu answer goes with the pick: re-opening the abandoned draft's menu on
/// the loaded session would hand it rows whose handlers answer for a plan it
/// never had.
#[test]
fn a_pick_answered_after_another_session_loaded_submits_nothing() {
    let mut app = test_app();
    app.state.mode = Mode::Plan;
    app.state.plan = restored_plan(PLAN_DRAFT_PATH);
    let (tx, rx) = oneshot::channel();
    let (_parked_tx, parked) = oneshot::channel();
    let pick = app.plan_answers.abandon();
    app.plan_answers.action = Some(plan_pick_action(pick, parked));
    let _menu_tx = awaiting_plan_form(&mut app);

    // The session the user switched to is planning too, with a draft of its
    // own, so an implement that leaked into it would be plain to see.
    let tmp = TempDir::new().unwrap();
    let other_draft = tmp.path().join(OTHER_PLAN_DRAFT_NAME);
    fs::write(&other_draft, OTHER_PLAN_TEXT).unwrap();
    let mut loaded = AppSession::new(TEST_MODEL_SPEC, TEST_CWD);
    loaded.push_message(Message::user("hello".into()));
    loaded.meta.mode = Some(StoredMode::Plan);
    loaded.meta.plan_path = Some(other_draft.display().to_string());
    loaded.meta.plan_written = true;
    let model = app.state.model.clone();
    app.apply_loaded_session(OpenSession::claimed(loaded, &app.storage), &model);
    assert!(
        app.plan_answers.form.is_none(),
        "the abandoned draft's menu answer does not follow the user"
    );

    app.plan_answers.action = Some(plan_pick_action(pick, rx));
    tx.send(PlanActionOutcome::Proceed).unwrap();
    let _ = app.tick();

    assert!(
        app.pending_actions.is_empty(),
        "nothing is submitted against the session that was loaded"
    );
    assert_eq!(
        app.state.mode,
        Mode::Plan,
        "the loaded session keeps planning"
    );
    assert_eq!(
        app.state.plan,
        restored_plan(other_draft),
        "and keeps the draft it was loaded with"
    );
}

/// The host gives both `ui.plan_form*` chains one budget, and this wait sits
/// strictly outside it. A layer that answers on the last second it was
/// allowed still gets its menu drawn, instead of a discarded menu and a
/// "slow host" flash for a host that did nothing wrong.
#[test]
fn the_plan_form_fallback_outlasts_the_host_budget() {
    let mut app = test_app();
    let (_tx, rx) = oneshot::channel::<Option<maki_lua::PlanMenu>>();
    // Armed one whole host budget ago, so the chains have just run out of
    // their own time and the answer is still on its way.
    let armed = Instant::now() - PLAN_FORM_SLOT_DEADLINE;
    app.plan_answers.form = Some((armed + PLAN_FORM_ANSWER_WAIT, rx));

    assert_eq!(app.tick_plan_form(), Dirty::NO);

    assert!(app.plan_answers.form.is_some(), "still waiting on the host");
    assert!(!app.plan_form.is_visible());
    assert_eq!(
        app.status_bar.flash_text(),
        None,
        "a host inside its budget is not a slow host"
    );
}

/// The same for a picked row: the host gives the handler its own budget, and
/// this wait sits strictly outside it. A handler that answers on the last
/// second it was allowed still gets the outcome its row kept, instead of a
/// lost-pick flash for a handler that behaved.
#[test]
fn the_plan_action_fallback_outlasts_the_handler_budget() {
    let mut app = test_app();
    let (_tx, rx) = oneshot::channel();
    let pick = app.plan_answers.abandon();
    // Armed one whole handler budget ago, so the handler has just run out of
    // its own time and the answer is still on its way.
    let armed = Instant::now() - PLAN_ROW_HANDLER_DEADLINE;
    app.plan_answers.action = Some(PlanAction {
        pick,
        then: Some(maki_lua::PlanRowAction::Implement),
        deadline: armed + PLAN_ACTION_ANSWER_WAIT,
        answer: rx,
    });

    assert_eq!(app.tick_plan_action(), Dirty::NO);

    assert!(
        app.plan_answers.action.is_some(),
        "still waiting on the handler"
    );
    assert_eq!(
        app.status_bar.flash_text(),
        None,
        "a handler inside its budget has not lost the pick"
    );
}

/// A draft landing while a pick is in flight retires it, handler and built-in
/// outcome both, because the menu the row came from answered for the draft
/// before this one. Every other way a pick is lost says so, and this one was
/// the user's own key press.
#[test]
fn a_new_draft_flashes_the_pick_it_retires() {
    let mut app = test_app();
    let _dir = draft_plan(&mut app, PLAN_V1);
    let (tx, rx) = oneshot::channel();
    let (_parked_tx, parked) = oneshot::channel();
    let pick = app.plan_answers.abandon();
    app.plan_answers.action = Some(plan_pick_action(pick, parked));

    app.offer_plan_revision();

    assert!(
        app.plan_answers.action.is_none(),
        "the new draft retires the pick"
    );
    assert_eq!(
        app.status_bar.flash_text(),
        Some(FLASH_PLAN_ACTION_LOST),
        "the outcome the row promised cannot go quietly"
    );

    // The handler was still running and answers anyway, carrying the pick the
    // draft retired.
    app.plan_answers.action = Some(plan_pick_action(pick, rx));
    tx.send(PlanActionOutcome::Proceed).unwrap();
    let _ = app.tick();

    assert!(
        app.pending_actions.is_empty(),
        "the answer of a retired pick implements nothing"
    );
    assert_eq!(app.state.mode, Mode::Plan, "and the session keeps planning");
}

/// The mode a row handler sets is the one the next prompt runs in. Without
/// one the prompt rewrites the plan.
#[test_case(Some(Mode::Build), false ; "build_mode_set_first")]
#[test_case(None, true               ; "only_prompted")]
fn prompt_after_a_plan_runs_in_the_mode_that_was_set(set: Option<Mode>, plans: bool) {
    let mut app = test_app();
    app.state.mode = Mode::Plan;
    app.state.plan = restored_plan(PLAN_DRAFT_PATH);

    if let Some(mode) = set {
        app.set_mode(mode);
    }

    let actions = app.handle_submit(Submission {
        text: "Implement the plan".to_owned(),
        images: vec![],
    });
    let Some(Action::SendMessage(input)) = actions.into_iter().next() else {
        panic!("submitting must start a turn");
    };
    assert_eq!(matches!(input.mode, AgentMode::Plan(_)), plans);
}

#[test]
fn load_session_clears_plan() {
    let (_tmp, _dir, _writer, mut app) = tempdir_app();
    app.state
        .session_mut()
        .push_message(Message::user("test".into()));
    app.state.mode = Mode::Build;
    app.state.plan = restored_plan("old-plan.md");
    let other = AppSession::new(TEST_MODEL_SPEC, TEST_CWD);
    app.apply_loaded_session(OpenSession::claimed(other, &app.storage), &test_model());
    assert_eq!(app.state.mode, Mode::Build);
    assert_eq!(app.state.plan.path(), None);
}

#[test]
fn tab_in_palette_completes_command() {
    let mut app = test_app();
    type_slash(&mut app);
    assert!(palette_open(&mut app));

    app.update(Msg::Key(key(KeyCode::Tab)));
    let val = app.input_box.buffer.value();
    assert!(val.starts_with('/'));
}

#[test]
fn chat_navigation_actions() {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;
    app.update(subagent_msg(
        AgentEvent::TextDelta { text: "sub".into() },
        TASK_ID,
        Some("research"),
    ));
    assert_eq!(app.chats.len(), 2);
    assert_eq!(app.active_chat, 0);

    app.run_builtin(BuiltinAction::NextChat);
    assert_eq!(app.active_chat, 1);

    app.run_builtin(BuiltinAction::NextChat);
    assert_eq!(app.active_chat, 1);

    app.run_builtin(BuiltinAction::PrevChat);
    assert_eq!(app.active_chat, 0);

    app.run_builtin(BuiltinAction::PrevChat);
    assert_eq!(app.active_chat, 0);
}

#[test]
fn subagents_get_descriptive_names() {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;
    app.update(subagent_msg(
        AgentEvent::TextDelta { text: "a".into() },
        TASK_ID,
        Some("first"),
    ));
    app.update(subagent_msg(
        AgentEvent::TextDelta { text: "b".into() },
        "task2",
        Some("second"),
    ));
    assert_eq!(app.chats.len(), 3);
    assert_eq!(app.chats[1].name, "first");
    assert_eq!(app.chats[2].name, "second");
}

#[test]
fn subagent_prompt_shown_once_and_not_duplicated() {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;
    app.update(subagent_msg_with_prompt(
        AgentEvent::TextDelta { text: "a".into() },
        TASK_ID,
        Some("research"),
        Some("Find all TODO comments"),
    ));
    assert_eq!(app.chats[1].message_count(), 1);
    assert_eq!(app.chats[1].last_message_text(), "Find all TODO comments");

    app.update(subagent_msg(
        AgentEvent::TextDelta { text: "b".into() },
        TASK_ID,
        Some("research"),
    ));
    app.chats[1].flush();
    assert_eq!(app.chats[1].message_count(), 2);
    assert_eq!(app.chats[1].last_message_text(), "ab");
}

#[test]
fn turn_complete_tracks_usage_and_context_per_chat() {
    let mut app = app_with_subagent();

    let main_usage = TokenUsage {
        input: 100,
        output: 50,
        ..Default::default()
    };
    app.update(agent_msg(turn_complete(main_usage, "test", None)));

    let sub_usage = TokenUsage {
        input: 200,
        output: 75,
        ..Default::default()
    };
    app.update(subagent_msg(
        turn_complete(sub_usage, "test", None),
        TASK_ID,
        None,
    ));

    assert_eq!(app.state.token_usage.input, 300);
    assert_eq!(app.state.token_usage.output, 125);
    assert_eq!(
        app.chats[0].context_size,
        main_usage.context_tokens() as u32
    );
    assert_eq!(app.chats[1].context_size, sub_usage.context_tokens() as u32);
}

const SUBAGENT_NAME: &str = "research";
const SUB_TOKENS: TokenUsage = TokenUsage {
    input: 1_000,
    output: 200,
    cache_creation: 300,
    cache_read: 400,
    cost: None,
};
const SUB_COST: Option<f64> = Some(0.007);
const MAIN_TOKENS: TokenUsage = TokenUsage {
    input: 500,
    output: 100,
    cache_creation: 0,
    cache_read: 0,
    cost: None,
};
const MAIN_COST: Option<f64> = Some(0.002);
const MAIN_MODEL: &str = "main-model";

fn main_turn() -> Msg {
    agent_msg(turn_complete(MAIN_TOKENS, MAIN_MODEL, MAIN_COST))
}

fn sub_turn_complete() -> Msg {
    subagent_msg(
        turn_complete(SUB_TOKENS, "child-model", SUB_COST),
        TASK_ID,
        Some(SUBAGENT_NAME),
    )
}

/// Built with the header's own formatter: these tests pin which tool gets the
/// usage, not how it is spelled (maki-providers covers the spelling).
fn sub_usage_text() -> String {
    SUB_TOKENS.format_total_cost(SUB_COST)
}

/// Each turn bills at the rates of the model that ran it, subagent tiers
/// included, so the session total is the sum of what the turns recorded.
#[test]
fn session_cost_sums_what_each_model_recorded() {
    let mut app = streaming_app();
    app.update(main_turn());
    app.update(agent_msg(tool_start(TASK_ID, "task")));
    app.update(sub_turn_complete());

    let expected = MAIN_COST.unwrap() + SUB_COST.unwrap();
    assert_eq!(app.state.cost, Some(expected));
    let stored: f64 = app
        .state
        .session
        .usage_by_spec()
        .values()
        .filter_map(|u| u.cost)
        .sum();
    assert_eq!(stored, expected);
}

const RESTORED_COST: f64 = 0.42;
const RESTORED_TASK_COST: f64 = 0.17;
/// Counters big enough that re-pricing them could never land on
/// [`RESTORED_COST`], so a total derived from them stands out.
const RESTORED_TOKENS: TokenUsage = TokenUsage {
    input: 1_000_000,
    output: 0,
    cache_creation: 0,
    cache_read: 0,
    cost: None,
};
const RESTORED_MODEL: &str = "model-that-ran-before";
const SIGMA_MISSING: &str = "the status bar must draw the session total";
const COST_WAS_NOT_BILLED: &str = "the turn must bill something for the reset to prove anything";

/// A new session opens on a clean bill. The total is never re-derived from the
/// counters, so anything left behind here follows the user forever.
#[test]
fn reset_session_clears_the_bill_and_the_model_breakdown() {
    let mut app = streaming_app();
    app.update(main_turn());
    assert_eq!(app.state.cost, MAIN_COST, "{COST_WAS_NOT_BILLED}");

    app.reset_session();

    assert_eq!(app.state.cost, None);
    assert!(app.state.session.usage_by_spec().is_empty());
}

/// `None` is what hides the cost, so an unpriced turn must leave the total
/// alone. `Some(0.0)` would advertise a free session.
#[test_case(None, None ; "unpriced_turns_only")]
#[test_case(MAIN_COST, MAIN_COST ; "priced_turn_after_an_unpriced_one")]
fn session_cost_counts_only_priced_turns(second: Option<f64>, expected: Option<f64>) {
    let mut app = streaming_app();
    // How an unpriced session opens; `session_state` covers the seeding.
    app.state.cost = None;
    app.update(agent_msg(turn_complete(MAIN_TOKENS, MAIN_MODEL, None)));

    app.update(agent_msg(turn_complete(MAIN_TOKENS, MAIN_MODEL, second)));

    assert_eq!(app.state.cost, expected);
}

/// The restored bill is a running total later turns add to, so a resumed
/// session shows what it paid back then plus what it pays now, never its
/// counters re-priced at today's rates.
#[test]
fn resumed_session_keeps_adding_to_the_restored_bill() {
    let mut app = test_app();
    let mut stored = AppSession::new("test-model", "/tmp");
    stored.token_usage = RESTORED_TOKENS;
    stored.add_model_usage(
        RESTORED_MODEL,
        "anthropic",
        RESTORED_TOKENS.billed(Some(RESTORED_COST)),
    );

    app.apply_loaded_session(OpenSession::claimed(stored, &app.storage), &test_model());
    assert_eq!(app.state.cost, Some(RESTORED_COST));
    assert_eq!(app.chats[0].cost, Some(RESTORED_COST));

    app.status = Status::Streaming;
    app.run_id = 1;
    app.update(main_turn());

    assert_eq!(app.state.cost, Some(RESTORED_COST + MAIN_COST.unwrap()));
}

/// The stored bill counts the subagents too, whose chats show their own. A rewind
/// spends nothing, so it moves neither.
#[test]
fn a_restored_main_chat_shows_only_what_it_spent_itself() {
    let mut app = test_app();
    let mut stored = AppSession::new("test-model", "/tmp");
    seed_rewind_session(&mut stored);
    let spent = RESTORED_TOKENS.billed(Some(RESTORED_COST));
    stored.add_model_usage(RESTORED_MODEL, "anthropic", spent);
    let task = StoredSubagent {
        cost: Some(RESTORED_TASK_COST),
        ..stored_task(RECEIPT_TURN_ID, None, None)
    };
    stored.set_subagents(vec![task]);
    app.apply_loaded_session(OpenSession::claimed(stored, &app.storage), &test_model());

    let own = Some(RESTORED_COST - RESTORED_TASK_COST);
    assert_eq!(app.state.cost, Some(RESTORED_COST));
    assert_eq!(app.chats[0].cost, own);

    rewind_confirmed(&mut app, rewind_to_second_turn());
    assert_eq!(app.chats[0].cost, own);
}

/// The sigma the status bar draws once subagents split the bill is the session
/// total itself, so it cannot drift from what `/usage` sums.
#[test]
fn status_bar_sigma_draws_the_session_cost() {
    let mut app = app_with_subagent();
    app.update(main_turn());
    app.update(sub_turn_complete());

    let total = app.state.cost.expect("both turns were priced");
    let sigma = format!("\u{03a3}${total:.3}");
    assert!(
        rendered(&mut app).contains(&sigma),
        "{SIGMA_MISSING}: {sigma}"
    );
}

#[test]
fn subagent_turn_complete_updates_matching_parent_header_with_running_cost() {
    let mut app = streaming_app();
    app.update(agent_msg(tool_start(TASK_ID, "task")));
    app.update(agent_msg(tool_start("task2", "task")));

    app.update(sub_turn_complete());
    app.update(sub_turn_complete());

    // A stale first turn would show a single turn's cost.
    let expected = SUB_TOKENS.format_total_cost(SUB_COST.map(|cost| cost * 2.0));
    assert_eq!(
        app.chats[0].tool_turn_usage(TASK_ID),
        Some(expected.as_str())
    );
    assert_eq!(app.chats[0].tool_turn_usage("task2"), None);
}

#[test_case(false ; "plain_tool_takes_the_parent_turn")]
#[test_case(true  ; "subagent_stamp_is_not_overwritten")]
fn parent_turn_flush_stamps_the_last_unstamped_tool(subagent_ran: bool) {
    let mut app = streaming_app();
    app.update(main_turn());
    app.update(agent_msg(tool_start(TASK_ID, "task")));
    if subagent_ran {
        app.update(sub_turn_complete());
    }

    app.update(agent_msg(tool_results_submitted()));

    let expected = if subagent_ran {
        sub_usage_text()
    } else {
        MAIN_TOKENS.format(MAIN_COST)
    };
    assert_eq!(
        app.chats[0].tool_turn_usage(TASK_ID),
        Some(expected.as_str())
    );
}

#[test]
fn tool_inside_subagent_chat_gets_its_turn_usage() {
    const TOOL_ID: &str = "sub_bash";
    let mut app = streaming_app();
    app.update(agent_msg(tool_start(TASK_ID, "task")));
    app.update(subagent_msg(
        tool_start(TOOL_ID, "bash"),
        TASK_ID,
        Some(SUBAGENT_NAME),
    ));
    app.update(sub_turn_complete());

    app.update(subagent_msg(
        tool_results_submitted(),
        TASK_ID,
        Some(SUBAGENT_NAME),
    ));

    assert_eq!(
        app.chats[1].tool_turn_usage(TOOL_ID),
        Some(SUB_TOKENS.format(SUB_COST).as_str())
    );
}

#[test]
fn turn_complete_accumulates_usage_by_spec() {
    let mut app = app_with_subagent();

    app.update(agent_msg(turn_complete(
        TokenUsage {
            input: 100,
            output: 50,
            cache_read: 10,
            ..Default::default()
        },
        "main-model",
        None,
    )));
    app.update(subagent_msg(
        turn_complete(
            TokenUsage {
                input: 200,
                output: 75,
                ..Default::default()
            },
            "sub-model",
            None,
        ),
        TASK_ID,
        None,
    ));

    let by_model = app.state.session.usage_by_spec();
    assert_eq!(by_model.len(), 2);
    let main = &by_model["main-model"];
    assert_eq!(main.input, 100);
    assert_eq!(main.output, 50);
    assert_eq!(main.cache_read, 10);
    let sub = &by_model["sub-model"];
    assert_eq!(sub.input, 200);
    assert_eq!(sub.output, 75);
}

const MONITOR_TURN: StoredTokenUsage = StoredTokenUsage {
    input: 300,
    output: 40,
    cache_creation: 0,
    cache_read: 0,
    cost: Some(0.011),
    subsidised_list_cost: None,
};
pub(crate) const MONITOR_PLUGIN: &str = "ci";
pub(crate) const MONITOR_ID: &str = "session-01";
const MONITOR_NAME: &str = "ci-monitor";
const MONITOR_PROMPT: &str = "Check CI now.";
const SECOND_PROMPT: &str = "Check again.";

/// The run whose agent the calls that move in these tests belong to.
const MOVED_RUN: u64 = 1;

/// What work off the turn says on the session's stream: stamped with the
/// plugin behind it, under a run that may be over.
fn task_event(app: &mut App, info: SubagentInfo, plugin: &str, event: AgentEvent, run_id: u64) {
    app.update(Msg::Agent(Box::new(Envelope {
        event,
        subagent: Some(SubagentInfo {
            plugin: Some(Arc::from(plugin)),
            ..info
        }),
        run_id,
    })));
}

/// What the relay of a plugin session sends: every event names the task and
/// its first prompt, and none is bound to a run of the tab's agent.
pub(crate) fn plugin_event(app: &mut App, event: AgentEvent) {
    let mut info = subagent_info(MONITOR_ID, MONITOR_NAME);
    info.prompt = Some(MONITOR_PROMPT.into());
    task_event(app, info, MONITOR_PLUGIN, event, 0);
}

/// A plugin opened its session, which has yet to say a thing.
pub(crate) fn open_plugin_task(app: &mut App, id: &str, name: &str) {
    let info = subagent_info(id, name);
    task_event(app, info, MONITOR_PLUGIN, AgentEvent::SubagentOpened, 0);
}

pub(crate) fn app_with_plugin_task() -> App {
    let mut app = test_app();
    plugin_event(&mut app, AgentEvent::TextDelta { text: "x".into() });
    app
}

pub(crate) fn monitor_turn() -> AgentEvent {
    turn_complete(
        TokenUsage::from(MONITOR_TURN),
        TEST_MODEL_SPEC,
        MONITOR_TURN.cost,
    )
}

fn monitor_history(messages: Vec<Message>) -> AgentEvent {
    AgentEvent::SubagentHistory {
        tool_use_id: MONITOR_ID.into(),
        messages,
    }
}

fn next_prompt() -> AgentEvent {
    AgentEvent::QueueItemConsumed {
        text: SECOND_PROMPT.into(),
        images: vec![],
    }
}

fn agent_error(message: impl Into<String>) -> AgentEvent {
    AgentEvent::Error {
        message: message.into(),
        auth: false,
        totals: RunTotals::default(),
    }
}

/// A plugin task is a chat like a tool task, but routed by id: `chat_index`
/// is the running turn's map, and the main chat is idle here.
#[test]
fn plugin_task_opens_a_chat_by_id_with_its_first_prompt() {
    let app = app_with_plugin_task();

    assert_eq!(app.chats.len(), 2);
    assert!(app.chat_index.is_empty());
    let chat = &app.chats[1];
    assert_eq!(chat.plugin.as_deref(), Some(MONITOR_PLUGIN));
    assert_eq!(chat.task_status(), TaskStatus::Working);
    assert_eq!(chat.message_count(), 1);
    assert_eq!(chat.last_message_text(), MONITOR_PROMPT);
    let tasks = serde_json::to_value(app.tasks()).unwrap();
    assert_eq!(tasks[1]["plugin"], MONITOR_PLUGIN);
    assert_eq!(tasks[0].get("plugin"), None);
}

/// `Done` and `Error` end the prompt, not the session: the task goes idle
/// with nothing said in the main chat, and the next prompt shows as a user
/// bubble and brings the spinner back.
#[test_case(done(),        DisplayRole::Assistant ; "done")]
#[test_case(agent_error(AGENT_ERROR_MSG), DisplayRole::Error     ; "error")]
fn plugin_task_idles_between_prompts(ending: AgentEvent, shown_as: DisplayRole) {
    let mut app = app_with_plugin_task();

    plugin_event(&mut app, ending);
    assert_eq!(app.chats[1].task_status(), TaskStatus::Idle);
    assert_eq!(app.chats[1].last_message_role(), Some(&shown_as));
    assert_eq!(app.chats[0].last_message_role(), None);

    plugin_event(&mut app, next_prompt());
    assert_eq!(app.chats[1].task_status(), TaskStatus::Working);
    assert_eq!(app.chats[1].last_message_text(), SECOND_PROMPT);
}

/// A plugin task's run can end mid-tool with no `ToolDone` to follow: its
/// Lua task got cancelled, or the plugin closed the session. No turn-end
/// sweep reaches a plugin chat, so the ending itself has to settle the tool,
/// or it spins forever in an idle or done transcript.
#[test_case(done()                   ; "run_end")]
#[test_case(agent_error(AGENT_ERROR_MSG)            ; "run_error")]
#[test_case(AgentEvent::StreamClosed ; "session_closed")]
fn plugin_task_ending_settles_its_tools_in_progress(ending: AgentEvent) {
    let mut app = app_with_plugin_task();
    plugin_event(&mut app, tool_start("tool-1", "bash"));
    assert_eq!(app.chats[1].in_progress_count(), 1);

    plugin_event(&mut app, ending);

    assert_eq!(app.chats[1].in_progress_count(), 0);
}

/// The main chat's turn end and Esc sweep the tool tasks of that turn, and
/// leave a plugin task alone: it answers to its plugin, not to the turn.
/// The cleared `chat_index` must not bring it back as a second chat either.
#[test_case(end_turn   ; "turn_end")]
#[test_case(cancel_app ; "main_esc")]
fn plugin_task_outlives_the_main_chats_turn(sweep: fn(&mut App)) {
    let mut app = app_with_subagent();
    plugin_event(&mut app, AgentEvent::TextDelta { text: "x".into() });
    assert_eq!(app.chats.len(), 3);

    sweep(&mut app);

    assert!(app.chats[1].is_finished());
    assert_eq!(app.chats[2].task_status(), TaskStatus::Working);
    plugin_event(&mut app, AgentEvent::TextDelta { text: "y".into() });
    assert_eq!(app.chats.len(), 3);
}

/// Esc in the task's tab is the one way to stop it from the UI. It closes the
/// session rather than a run, so it works while idle too, and the
/// `StreamClosed` of the closing session cannot walk the cancel back.
#[test]
fn esc_in_a_plugin_task_tab_stops_its_session() {
    let mut app = app_with_plugin_task();
    plugin_event(&mut app, done());
    app.run_builtin(BuiltinAction::NextChat);
    app.last_esc = Some(Instant::now());

    let actions = app.update(Msg::Key(key(KeyCode::Esc)));

    assert!(matches!(
        actions.as_slice(),
        [Action::CancelPluginTask { id, .. }] if id == MONITOR_ID
    ));
    assert_eq!(app.chats[1].task_status(), TaskStatus::Cancelled);
    assert_eq!(app.chats[1].last_message_text(), CANCELLED_TEXT);
    assert_eq!(app.chats[0].last_message_role(), None);

    plugin_event(&mut app, AgentEvent::StreamClosed);
    assert_eq!(app.chats[1].task_status(), TaskStatus::Cancelled);
}

/// The transcript lands after every prompt, so a monitor that dies with the
/// process leaves what it did, and the close is its own event.
#[test]
fn plugin_task_stores_its_transcript_per_prompt_and_finishes_on_close() {
    let mut app = app_with_plugin_task();
    plugin_event(&mut app, monitor_history(vec![Message::user("ok".into())]));
    assert_eq!(app.chats[1].task_status(), TaskStatus::Working);
    assert_eq!(app.state.session.subagent_messages()[MONITOR_ID].len(), 1);

    plugin_event(&mut app, AgentEvent::StreamClosed);
    assert_eq!(app.chats[1].task_status(), TaskStatus::Done);
    assert_eq!(app.chats[1].last_message_text(), DONE_TEXT);
}

/// What a finished plugin task shows after a reload: who spent it, and how
/// much. Restored as finished, since no plugin session survives a restart.
#[test]
fn plugin_task_restores_with_its_owner_and_cost() {
    let mut app = app_with_plugin_task();
    plugin_event(&mut app, monitor_turn());
    assert_eq!(app.chats[1].cost, MONITOR_TURN.cost);
    assert_eq!(app.state.cost, MONITOR_TURN.cost);
    plugin_event(&mut app, monitor_history(vec![]));
    plugin_event(&mut app, AgentEvent::StreamClosed);

    reload(&mut app);

    let chat = &app.chats[1];
    assert_eq!(chat.plugin.as_deref(), Some(MONITOR_PLUGIN));
    assert_eq!(chat.cost, MONITOR_TURN.cost);
    assert_eq!(chat.task_status(), TaskStatus::Done);
    assert!(app.chat_index.is_empty());
}

/// The picker's clock and price tag. The main chat reports none of them, and
/// a reload keeps all of them, the clock as the checkpoint last saw it.
#[test]
fn tasks_report_running_time_and_cost() {
    let mut app = app_with_plugin_task();
    plugin_event(&mut app, monitor_turn());
    let tasks = serde_json::to_value(app.tasks()).unwrap();
    for key in [STARTED_AT_KEY, ENDED_AT_KEY, COST_KEY] {
        assert_eq!(tasks[0].get(key), None);
    }
    assert!(tasks[1][STARTED_AT_KEY].is_u64());
    assert_eq!(tasks[1].get(ENDED_AT_KEY), None);
    assert_eq!(tasks[1][COST_KEY].as_f64(), MONITOR_TURN.cost);

    plugin_event(&mut app, monitor_history(vec![]));
    plugin_event(&mut app, AgentEvent::StreamClosed);
    let tasks = serde_json::to_value(app.tasks()).unwrap();
    let started = tasks[1][STARTED_AT_KEY].as_u64().unwrap();
    let ended = tasks[1][ENDED_AT_KEY].as_u64().unwrap();
    assert!(ended >= started);

    reload(&mut app);
    let tasks = serde_json::to_value(app.tasks()).unwrap();
    assert_eq!(tasks[1][STARTED_AT_KEY].as_u64(), Some(started));
    assert_eq!(tasks[1][ENDED_AT_KEY].as_u64(), Some(ended));
    assert_eq!(tasks[1][COST_KEY].as_f64(), MONITOR_TURN.cost);
}

/// A reload of a task the file left running, killed mid-run, has a start
/// and no end: the duration would otherwise count to the reload.
#[test]
fn a_restored_task_killed_mid_run_shows_no_end_time() {
    let mut app = app_with_plugin_task();
    plugin_event(&mut app, monitor_turn());
    plugin_event(&mut app, monitor_history(vec![]));

    reload(&mut app);

    let tasks = serde_json::to_value(app.tasks()).unwrap();
    assert!(tasks[1][STARTED_AT_KEY].is_u64());
    assert_eq!(tasks[1].get(ENDED_AT_KEY), None);
}

/// Every row says who runs it the same way: a subagent names `task` whether
/// it moved or not, a moved command its tool, and the main chat nothing.
#[test]
fn tasks_name_the_tool_behind_their_call() {
    let (mut app, _buf) = app_with_moved_call();
    app.update(agent_msg(tool_start(TASK_ID, TASK_TOOL)));
    start_subagent(&mut app, TASK_ID, RESEARCH_NAME);

    let tasks = serde_json::to_value(app.tasks()).unwrap();
    let tool = |i: usize| tasks[i][TOOL_KEY].as_str();

    assert_eq!(tool(0), None);
    assert_eq!(tool(1), Some(SLOW_TOOL));
    assert_eq!(tool(2), Some(TASK_TOOL));
}

#[derive(Default)]
struct WarnCounter(AtomicUsize);

impl Subscriber for WarnCounter {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() == Level::WARN
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, _: &Event<'_>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

/// A resumed session asks Lua to restore every tool of every chat, and all the
/// replies come back on one channel. Each must land only in the chat that asked,
/// or every other chat logs a warning for it.
#[test]
fn restore_snapshots_reach_only_their_owning_chat() {
    const MAIN_TOOL: &str = "main_t1";
    const SUBAGENT_TOOL: &str = "sub_t1";
    const PLUGIN_TOOL: &str = "plugin_t1";
    let mut app = app_with_subagent();
    app.update(agent_msg(tool_start(MAIN_TOOL, "bash")));
    app.update(subagent_msg(
        tool_start(SUBAGENT_TOOL, "bash"),
        TASK_ID,
        None,
    ));
    plugin_event(&mut app, tool_start(PLUGIN_TOOL, "bash"));
    let owners = [MAIN_TOOL, SUBAGENT_TOOL, PLUGIN_TOOL];
    assert_eq!(app.chats.len(), owners.len());
    let runs: Vec<u64> = app.chats.iter().map(Chat::restore_run).collect();

    let restored = |id: &str| format!("restored {id}");
    let warnings = Arc::new(WarnCounter::default());
    tracing::subscriber::with_default(Arc::clone(&warnings), || {
        for (id, run) in iter::zip(owners, runs) {
            let event = AgentEvent::ToolHeaderSnapshot {
                id: id.into(),
                snapshot: BufferSnapshot::plain_text(restored(id)),
                theme_gen: Some(theme::generation()),
            };
            app.update(agent_msg_with_run_id(event, run));
        }
    });

    assert_eq!(warnings.0.load(Ordering::Relaxed), 0);
    for (chat, id) in app.chats.iter().zip(owners) {
        assert_eq!(chat.last_message_text(), restored(id));
    }
}

/// Some providers number their calls, so a subagent and the session before this
/// one can have a call of the same id. Only the row that asked is drawn again.
#[test]
fn a_restored_row_leaves_its_namesakes_alone() {
    const NAMESAKE: &str = "call_0";
    const VIEW: &str = "unfolded";
    let mut app = app_with_subagent();
    let subagent = app.chat_of_task(TASK_ID).unwrap();
    app.update(agent_msg(tool_start(NAMESAKE, "bash")));
    app.update(subagent_msg(tool_start(NAMESAKE, "bash"), TASK_ID, None));
    let runs = [MAIN_CHAT, subagent].map(|idx| app.chats[idx].restore_run());
    let view_for = |run| {
        let event = AgentEvent::ToolSnapshot {
            id: NAMESAKE.into(),
            snapshot: BufferSnapshot::plain_text(VIEW.into()),
            theme_gen: None,
        };
        agent_msg_with_run_id(event, run)
    };
    let shown = |app: &App, idx: usize| {
        let row = app.chats[idx].tool_message(NAMESAKE).unwrap();
        row.render_snapshot.map(|body| body.text())
    };

    app.update(view_for(runs[1]));
    assert_eq!(shown(&app, MAIN_CHAT), None);
    assert_eq!(shown(&app, subagent).as_deref(), Some(VIEW));

    let namesake = crate::chat::history_to_display(
        &[tool_use_msg(NAMESAKE)],
        &HashMap::new(),
        &app.ui_config.tool_output_lines,
        app.ui_config.clock_format,
    );
    app.reset_session();
    app.chats[MAIN_CHAT].load_messages(namesake);
    app.update(view_for(runs[0]));
    assert_eq!(shown(&app, MAIN_CHAT), None);
}

/// A rewind rebuilds the main chat, not the monitor a plugin runs beside it.
/// The live task keeps its tab, its cost and its status, and a transcript
/// no tool use in the history anchors is not pruned as an orphan.
#[test]
fn rewind_leaves_a_live_plugin_task_alone() {
    let mut app = build_rewind_app();
    plugin_event(&mut app, monitor_turn());
    plugin_event(&mut app, monitor_history(vec![]));
    plugin_event(&mut app, done());

    rewind_confirmed(&mut app, rewind_to_second_turn());

    assert_eq!(app.chats.len(), 2);
    let chat = &app.chats[1];
    assert_eq!(chat.task_status(), TaskStatus::Idle);
    assert_eq!(chat.cost, MONITOR_TURN.cost);
    assert!(
        app.state
            .session
            .subagent_messages()
            .contains_key(MONITOR_ID)
    );
    app.checkpoint();
    assert_eq!(app.state.session.subagents()[0].cost, MONITOR_TURN.cost);
    plugin_event(&mut app, next_prompt());
    assert_eq!(app.chats.len(), 2);
    assert_eq!(app.chats[1].task_status(), TaskStatus::Working);
}

/// `/new` swaps the session under the tab, and the Lua host ends every
/// plugin session of the old one. A task still shown as live belongs to
/// that old session and goes with it.
#[test]
fn new_session_drops_the_old_sessions_plugin_task() {
    let mut app = app_with_plugin_task();
    app.reset_session();
    assert_eq!(app.chats.len(), 1);
}

#[test]
fn cancel_resets_all_chats_and_indices() {
    let mut app = app_with_subagent();
    app.update(subagent_msg(tool_start("sub_t1", "bash"), TASK_ID, None));
    let buf = Arc::new(maki_agent::SharedBuf::new());
    app.update(subagent_msg(
        AgentEvent::LiveToolBuf {
            id: "sub_t1".into(),
            body: buf,
        },
        "task1",
        None,
    ));

    let actions = app.handle_cancel();
    assert!(matches!(actions.as_slice(), [Action::CancelAgent { .. }]));
    assert_eq!(app.chats[0].in_progress_count(), 0);
    assert_eq!(app.chats[1].in_progress_count(), 0);
    assert!(app.chats[1].is_finished());
    assert!(app.chat_index.is_empty());
    assert_eq!(app.cadence(), Cadence::IDLE);
}

/// What a subagent's own session sends when it closes, which the `task` tool
/// does before it reports success or failure.
pub(crate) fn close_subagent_transcript(app: &mut App, id: &str) {
    app.update(agent_msg(AgentEvent::SubagentHistory {
        tool_use_id: id.into(),
        messages: vec![],
    }));
    // Every event of a subagent names the one control it has.
    let mut info = subagent_info(id, RESEARCH_NAME);
    let control = app.tab_of_call(None, id).map(|idx| &app.chats[idx].control);
    if let Some(Some(control)) = control {
        info.control = Arc::clone(control);
    }
    app.update(Msg::Agent(Box::new(Envelope {
        event: AgentEvent::StreamClosed,
        subagent: Some(info),
        run_id: 1,
    })));
}

pub(crate) fn finish_subagent(app: &mut App, id: &str, is_error: bool) {
    app.update(agent_msg(AgentEvent::ToolDone(Box::new(ToolDoneEvent {
        call: None,
        id: id.into(),
        tool: "task".into(),
        output: Arc::new(ToolOutput::Plain("result".into())),
        is_error,
        annotation: None,
        written_path: None,
        backgrounded: false,
    }))));
}

fn finish_subagent_task(app: &mut App, is_error: bool) {
    finish_subagent(app, TASK_ID, is_error);
}

#[test]
fn subagent_done_only_in_subagent_chat() {
    let mut app = app_with_subagent();
    finish_subagent_task(&mut app, false);
    assert_ne!(app.chats[0].last_message_role(), Some(&DisplayRole::Done));
}

#[test_case(|app: &mut App| finish_subagent_task(app, false), DONE_TEXT,      &DisplayRole::Done  ; "task_success")]
#[test_case(|app: &mut App| finish_subagent_task(app, true),  ERROR_TEXT,     &DisplayRole::Error ; "task_failure")]
#[test_case(cancel_app as fn(&mut App),                       CANCELLED_TEXT, &DisplayRole::Error ; "cancel")]
#[test_case(error_app  as fn(&mut App),                       ERROR_TEXT,     &DisplayRole::Error ; "main_error")]
fn subagent_terminal_marker(
    terminate: fn(&mut App),
    expected_text: &str,
    expected_role: &DisplayRole,
) {
    let mut app = app_with_subagent();
    terminate(&mut app);
    assert_eq!(app.chats[1].last_message_text(), expected_text);
    assert_eq!(app.chats[1].last_message_role(), Some(expected_role));
}

#[test_case(error_app  as fn(&mut App) ; "error")]
#[test_case(cancel_app as fn(&mut App) ; "cancel")]
fn subagent_already_done_not_double_marked(terminate: fn(&mut App)) {
    let mut app = app_with_subagent();
    finish_subagent_task(&mut app, false);
    let count_before = app.chats[1].message_count();
    terminate(&mut app);
    assert_eq!(app.chats[1].message_count(), count_before);
    assert_eq!(app.chats[1].last_message_text(), DONE_TEXT);
}

fn report_failure(app: &mut App, reason: &str) {
    let control = app.chats[1].control.clone().unwrap();
    let reply = format!("{reason}\npartial answer");
    control.report(Err(reply), Some(reason.into()));
}

/// No `ToolDone` ever reaches the tab of a batch child, so the close is its
/// only chance to say why it failed. A plugin task may fail with no failed
/// prompt before it, say on a missing summary, so its close must say it too.
#[test_case(app_with_subagent, |app| close_subagent_transcript(app, TASK_ID) ; "tool_task")]
#[test_case(app_with_plugin_task, |app| plugin_event(app, AgentEvent::StreamClosed) ; "plugin_task")]
fn reported_error_ends_the_tab(start: fn() -> App, close: fn(&mut App)) {
    let mut app = start();
    report_failure(&mut app, FAILED_REASON);
    close(&mut app);
    assert_eq!(app.chats[1].last_message_text(), FAILED_REASON);
    assert_eq!(app.chats[1].finish_outcome(), Some(TaskOutcome::Error));
}

/// A huge error is cut in its bubble, and must still be known as the same one.
#[test_case(PROMPT_ERROR.into() ; "short")]
#[test_case(PROMPT_ERROR.repeat(ERROR_BUBBLE_MAX_CHARS) ; "cut")]
fn an_error_the_prompt_already_showed_is_not_repeated(prompt_error: String) {
    let mut app = app_with_plugin_task();
    plugin_event(
        &mut app,
        AgentEvent::Error {
            message: prompt_error.clone(),
            auth: false,
            totals: RunTotals::default(),
        },
    );
    let shown = app.chats[1].message_count();
    report_failure(&mut app, &format!("{FAILED_LEAD}{prompt_error}"));
    plugin_event(&mut app, AgentEvent::StreamClosed);
    assert_eq!(app.chats[1].message_count(), shown);
    assert!(app.chats[1].last_message_text().starts_with(FAILED_LEAD));
}

/// A tab that never held the subagent's control has the end the host tells.
#[test]
fn an_error_the_host_reports_ends_the_tab() {
    let mut app = app_with_subagent();
    app.chats[1].control = None;
    let ended = SubagentEnd {
        status: SubagentStatus::Error,
        summary: Some(FAILED_REASON.into()),
        ended_at: None,
    };
    app.end_subagent(1, Some(&ended));
    assert_eq!(app.chats[1].last_message_text(), FAILED_REASON);
    assert_eq!(app.chats[1].finish_outcome(), Some(TaskOutcome::Error));
}

/// It was over before the tab heard of it, so there was no control left to read. The
/// host stored why it failed, without the partial answer that comes with its end.
#[test]
fn a_subagent_that_failed_at_once_says_why() {
    let mut app = app_with_subagent();
    let reply = format!("{FAILED_REASON}\npartial answer");
    let info = subagent_info(TASK_ID, RESEARCH_NAME);
    let report = Err(reply.clone());
    info.control.report(report, Some(FAILED_REASON.into()));
    app.store_alone(&AgentEvent::StreamClosed, Some(&info));
    app.chats[1].control = None;

    let ended = SubagentEnd {
        status: SubagentStatus::Error,
        summary: Some(reply),
        ended_at: None,
    };
    app.end_subagent(1, Some(&ended));

    assert_eq!(app.chats[1].last_message_text(), FAILED_REASON);
    assert_eq!(app.chats[1].finish_outcome(), Some(TaskOutcome::Error));
}

#[test]
fn reload_keeps_why_a_task_failed() {
    let mut app = app_with_subagent();
    report_failure(&mut app, FAILED_REASON);
    close_subagent_transcript(&mut app, TASK_ID);
    reload(&mut app);
    assert_eq!(app.chats[1].last_message_text(), FAILED_REASON);
    assert_eq!(app.chats[1].finish_outcome(), Some(TaskOutcome::Error));
}

#[test_case(false, DONE_TEXT,  &DisplayRole::Done  ; "batch_subagent_success")]
#[test_case(true,  ERROR_TEXT, &DisplayRole::Error ; "batch_subagent_failure")]
fn batch_subagent_done_marker(is_error: bool, expected_text: &str, expected_role: &DisplayRole) {
    let mut app = app_with_subagent_id("batch1__0");
    finish_subagent(&mut app, "batch1__0", is_error);
    assert_eq!(app.chats[1].last_message_text(), expected_text);
    assert_eq!(app.chats[1].last_message_role(), Some(expected_role));
}

pub(crate) fn streaming_app() -> App {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;
    app
}

/// The call `id` of the turn opens a subagent, which says its first word.
pub(crate) fn start_subagent(app: &mut App, id: &str, name: &str) {
    if !app.chats[MAIN_CHAT].has_tool(id) {
        app.update(agent_msg(tool_start(id, TASK_TOOL)));
    }
    app.update(subagent_msg(
        AgentEvent::TextDelta { text: "x".into() },
        id,
        Some(name),
    ));
}

pub(crate) fn app_with_subagent_id(id: &str) -> App {
    let mut app = streaming_app();
    start_subagent(&mut app, id, RESEARCH_NAME);
    app
}

fn app_with_subagent() -> App {
    app_with_subagent_id(TASK_ID)
}

/// The shape the picker filters on: the main chat first without a status, then
/// every status a subagent can report, spelled the way Lua reads it.
#[test]
fn tasks_report_main_chat_then_subagent_outcomes() {
    let mut app = app_with_subagent_id("task1");
    for (id, name) in [("task2", "build"), ("task3", "deploy")] {
        start_subagent(&mut app, id, name);
    }
    finish_subagent(&mut app, "task1", false);
    finish_subagent(&mut app, "task2", true);

    let mut tasks = serde_json::to_value(app.tasks()).unwrap();
    for task in tasks.as_array_mut().unwrap() {
        let task = task.as_object_mut().unwrap();
        task.remove(STARTED_AT_KEY);
        task.remove(ENDED_AT_KEY);
    }
    assert_eq!(
        tasks,
        serde_json::json!([
            { "session": app.state.session.id, "id": "main", "name": "Main", "focused": true },
            { "session": app.state.session.id, "id": "task1", "name": "research", "status": "done", "tool": TASK_TOOL, "focused": false },
            { "session": app.state.session.id, "id": "task2", "name": "build", "status": "error", "tool": TASK_TOOL, "focused": false },
            { "session": app.state.session.id, "id": "task3", "name": "deploy", "status": "working", "tool": TASK_TOOL, "focused": false },
        ])
    );
}

/// Escaping out of a subagent takes the single-chat cancel path instead of the
/// sweep over the whole turn, and that path has to land the task in
/// `cancelled` too, or it spins forever.
#[test]
fn cancelling_from_inside_a_subagent_reports_cancelled() {
    let mut app = app_with_subagent();
    app.focus_task(TASK_ID).unwrap();
    cancel_app(&mut app);
    assert_eq!(
        serde_json::to_value(app.tasks()).unwrap()[1]["status"],
        serde_json::json!("cancelled")
    );
}

const OVERLAY_BLOCKED_KEYS: &[KeyEvent] = &[
    kb::SCROLL_HALF_UP.to_key_event(),
    kb::SCROLL_HALF_DOWN.to_key_event(),
    kb::SCROLL_PAGE_UP.to_key_event(),
    kb::SCROLL_PAGE_DOWN.to_key_event(),
    kb::HELP.to_key_event(),
];

fn open_help(app: &mut App) {
    app.help_modal.toggle();
}

fn open_search(app: &mut App) {
    app.search_modal.open(ScrollPos::default(), true);
}

fn focus_queue(app: &mut App) {
    app.status = Status::Streaming;
    app.run_id = 1;
    app.queue_and_notify(queued_msg("q"));
    app.queue.set_focus_at(0, &app.view);
}

#[test_case(open_help as fn(&mut App) ; "help_modal")]
#[test_case(open_search               ; "search_modal")]
#[test_case(focus_queue               ; "queue_focus")]
fn overlay_blocks_ctrl_shortcuts(setup: fn(&mut App)) {
    let mut app = app_with_subagent();
    setup(&mut app);
    let before = app.active_chat;
    let scroll_before = app.chats[app.active_chat].scroll_pos();

    for k in OVERLAY_BLOCKED_KEYS {
        app.update(Msg::Key(*k));
    }

    assert_eq!(
        app.active_chat, before,
        "active_chat changed through overlay"
    );
    assert_eq!(
        app.chats[app.active_chat].scroll_pos(),
        scroll_before,
        "scroll changed through overlay"
    );
}

#[test]
fn page_keys_scroll_the_transcript_by_one_page() {
    let area = Rect::new(0, 0, 80, 20);
    let mut app = app_with_transcript(area);
    let start = app.active_chat().win_view();
    assert!(
        start.scroll_top > 0,
        "the transcript must overflow the viewport for this to prove anything"
    );

    app.update(Msg::Key(kb::SCROLL_PAGE_UP.to_key_event()));
    let up = app.active_chat().win_view();
    assert_eq!(
        start.scroll_top - up.scroll_top,
        u32::from(start.height),
        "page up moves the viewport up by one page"
    );
    assert!(!up.auto_scroll, "page up unpins the transcript");

    app.update(Msg::Key(kb::SCROLL_PAGE_DOWN.to_key_event()));
    let backend = ratatui::backend::TestBackend::new(area.width, area.bottom());
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| app.active_chat().view(frame, area, false, true, &[]))
        .unwrap();
    let down = app.active_chat().win_view();
    assert_eq!(
        down.scroll_top, start.scroll_top,
        "page down lands back on the bottom"
    );
    assert!(
        down.auto_scroll,
        "landing on the bottom re-pins the transcript"
    );
}

const COMPACT_GUIDANCE: &str = "keep the failing test names";
const COMPACT_WITH_GUIDANCE: &str = "/compact keep the failing test names";

#[test_case("/compact", None ; "no_guidance")]
#[test_case(COMPACT_WITH_GUIDANCE, Some(COMPACT_GUIDANCE) ; "guidance_forwarded")]
fn compact_command_sets_streaming(cmdline: &str, expected: Option<&str>) {
    let mut app = test_app();
    let actions = app.execute_command(cmd(cmdline), 0);
    assert!(
        matches!(&actions[0], Action::Compact(instructions) if instructions.as_deref() == expected)
    );
    assert_eq!(app.status, Status::Streaming);
}

#[test_case("/compact" ; "bare")]
#[test_case(COMPACT_WITH_GUIDANCE ; "guidance_shown_in_panel")]
fn compact_during_streaming_queues_item(cmdline: &str) {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;

    let actions = app.execute_command(cmd(cmdline), 0);
    assert!(actions.is_empty());
    assert_eq!(app.queue.len(), 1);
    assert_eq!(app.queue.panel_entries(&app.view)[0].text, cmdline);
}

#[test]
fn cancel_clears_main_auth_park() {
    let mut app = streaming_app();
    login_lapses(&mut app, None);
    assert!(app.awaiting_input());
    cancel_app(&mut app);
    assert!(!app.awaiting_input());
}

#[test]
fn scroll_disables_auto_scroll() {
    let mut app = test_app();
    set_zone(&mut app, SelectionZone::Messages, Rect::new(0, 0, 80, 20));
    app.active_chat().enable_auto_scroll();

    app.update(Msg::Scroll {
        column: 10,
        row: 10,
        delta: 3,
    });
    assert!(!app.chats[0].auto_scroll());
}

#[test]
fn scroll_outside_msg_area_ignored() {
    let mut app = test_app();
    set_zone(&mut app, SelectionZone::Messages, Rect::new(0, 0, 80, 20));
    app.active_chat().enable_auto_scroll();

    app.update(Msg::Scroll {
        column: 10,
        row: 25,
        delta: 3,
    });
    assert!(app.chats[0].auto_scroll());
}

#[test]
fn scroll_shortcuts_toggle_auto_scroll() {
    let mut app = test_app();
    app.active_chat().enable_auto_scroll();
    app.update(Msg::Key(kb::SCROLL_TOP.to_key_event()));
    assert!(!app.chats[0].auto_scroll());
    app.update(Msg::Key(kb::SCROLL_BOTTOM.to_key_event()));
    assert!(app.chats[0].auto_scroll());
}

/// A selection names a place in the transcript, so the transcript has to
/// exist before a drag can land anywhere.
fn app_with_transcript(zone: Rect) -> App {
    let mut app = test_app();
    for i in 0..50 {
        app.active_chat()
            .push(DisplayMessage::new(DisplayRole::User, format!("line {i}")));
    }
    set_zone(&mut app, SelectionZone::Messages, zone);
    let backend = ratatui::backend::TestBackend::new(zone.width, zone.bottom());
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| app.active_chat().view(frame, zone, false, true, &[]))
        .unwrap();
    app
}

fn drag_end(app: &App) -> (RowPos, u16) {
    let (_, end) = app.selection_state.as_ref().unwrap().sel().normalized();
    (app.chats[app.active_chat].project_row(end), end.col)
}

#[test_case((20, 10), RowPos::At(10), 20, false ; "inside_the_area")]
#[test_case((100, 50), RowPos::At(19), 79, true ; "clamped_to_the_bottom_right")]
fn mouse_drag_follows_the_pointer(drag: (u16, u16), row: RowPos, col: u16, edge_scrolling: bool) {
    let mut app = app_with_transcript(Rect::new(0, 0, 80, 20));

    app.update(mouse_event(MouseEventKind::Down(MouseButton::Left), 5, 5));
    app.update(mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        drag.0,
        drag.1,
    ));

    assert_eq!(drag_end(&app), (row, col));
    assert_eq!(
        app.selection_state.as_ref().unwrap().is_edge_scrolling(),
        edge_scrolling,
        "only a drag outside the area edge scrolls"
    );
}

#[test_case(Rect::new(0, 2, 80, 20), (10, 12), (10, 1),  Some(EDGE_SCROLL_LINES)  ; "top_edge")]
#[test_case(Rect::new(0, 2, 80, 20), (10, 10), (10, 22), Some(-EDGE_SCROLL_LINES) ; "bottom_edge")]
#[test_case(Rect::new(0, 2, 80, 20), (10, 10), (20, 15), None                     ; "middle_no_scroll")]
fn edge_scroll_direction(zone: Rect, down: (u16, u16), drag: (u16, u16), expected: Option<i32>) {
    let mut app = test_app();
    set_zone(&mut app, SelectionZone::Messages, zone);
    app.active_chat().scroll_to_top();

    app.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        down.0,
        down.1,
    ));
    app.update(mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        drag.0,
        drag.1,
    ));

    let state = app.selection_state.as_ref().unwrap();
    let edge_dir = match state {
        SelectionState::Dragging { edge_scroll, .. } => edge_scroll.as_ref().map(|es| es.dir),
        _ => None,
    };
    assert_eq!(edge_dir, expected);
}

#[test]
fn mouse_up_clears_edge_scroll() {
    let mut app = app_with_transcript(Rect::new(0, 2, 80, 20));

    app.update(mouse_event(MouseEventKind::Down(MouseButton::Left), 10, 10));
    app.update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 10, 1));
    assert!(app.selection_state.as_ref().unwrap().is_edge_scrolling());

    app.update(mouse_event(MouseEventKind::Up(MouseButton::Left), 10, 1));
    let state = app.selection_state.as_ref().unwrap();
    assert!(state.is_pending_copy());
}

const SCROLLBAR_AREA: Rect = Rect::new(79, 0, 1, 20);
const SCROLLBAR_MAX_SCROLL: u32 = 100;

fn app_on_scrollbar(thumb: RangeInclusive<u16>) -> App {
    let mut app = app_with_transcript(Rect::new(0, 0, 80, 20));
    app.active_chat().enable_auto_scroll();
    app.scroll_targets = vec![scrollbar_test::target(
        ScrollOwner::Messages,
        SCROLLBAR_AREA,
        SCROLLBAR_MAX_SCROLL,
        thumb,
    )];
    app
}

fn press_scrollbar(app: &mut App, row: u16) {
    app.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        SCROLLBAR_AREA.x,
        row,
    ));
}

#[test]
fn a_click_beside_the_thumb_selects_text() {
    let mut app = app_on_scrollbar(18..=19);
    press_scrollbar(&mut app, SCROLLBAR_AREA.y);
    assert!(app.scrollbar_drag.is_none());
    assert!(
        app.selection_state.is_some(),
        "the track is invisible, so it takes no click"
    );
}

#[test]
fn a_modal_hides_the_thumb_from_the_mouse() {
    let mut app = app_on_scrollbar(18..=19);
    app.usage_modal.toggle();
    press_scrollbar(&mut app, SCROLLBAR_AREA.y);
    assert!(app.scrollbar_drag.is_none());
    assert!(app.active_chat().auto_scroll());
}

#[test]
fn pressing_the_thumb_does_not_jump() {
    let mut app = app_on_scrollbar(8..=10);
    press_scrollbar(&mut app, 9);
    assert!(app.scrollbar_drag.is_some());
    assert!(app.active_chat().auto_scroll());
    assert!(app.selection_state.is_none());
}

#[test]
fn dragging_the_thumb_scrolls_and_release_ends_the_drag() {
    let mut app = app_on_scrollbar(8..=10);
    press_scrollbar(&mut app, 9);
    app.update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 0, 0));
    assert!(!app.active_chat().auto_scroll());

    app.update(mouse_event(MouseEventKind::Up(MouseButton::Left), 0, 0));
    assert!(app.scrollbar_drag.is_none());
}

#[test]
fn scrollbar_drag_does_not_start_a_selection() {
    let mut app = app_on_scrollbar(8..=10);
    press_scrollbar(&mut app, 9);
    app.update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 10, 0));
    assert!(app.selection_state.is_none());
}

#[test]
fn a_thumb_press_after_a_lost_release_ends_the_selection() {
    let mut app = app_on_scrollbar(8..=10);
    app.update(mouse_event(MouseEventKind::Down(MouseButton::Left), 5, 5));
    press_scrollbar(&mut app, 9);
    assert!(app.selection_state.is_none());
}

#[test]
fn a_press_after_a_lost_scrollbar_release_selects_text() {
    let mut app = app_on_scrollbar(8..=10);
    press_scrollbar(&mut app, 9);

    app.update(mouse_event(MouseEventKind::Down(MouseButton::Left), 5, 5));
    app.update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 20, 10));
    assert_eq!(drag_end(&app), (RowPos::At(10), 20));
}

#[test]
fn double_esc_cancels_flushes_and_fails_tools() {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;
    app.update(agent_msg(AgentEvent::TextDelta {
        text: "partial".into(),
    }));
    app.update(agent_msg(tool_start("t1", "bash")));

    let actions = app.update(Msg::Key(key(KeyCode::Esc)));
    assert!(actions.is_empty());

    app.last_esc = Some(Instant::now());
    let actions = app.update(Msg::Key(key(KeyCode::Esc)));
    assert!(matches!(&actions[0], Action::CancelAgent { .. }));
    assert_eq!(app.status, Status::Idle);
    assert_eq!(app.chats[0].in_progress_count(), 0);
}

#[test]
fn double_esc_idle_opens_rewind_picker() {
    let mut app = test_app();
    type_and_submit(&mut app, "hello");
    app.status = Status::Idle;
    app.run_id = 1;
    app.state
        .session_mut()
        .push_message(Message::user("hello".into()));

    app.last_esc = Some(Instant::now());
    app.update(Msg::Key(key(KeyCode::Esc)));
    assert!(app.rewind_picker.is_open());
}

#[test]
fn double_esc_idle_no_user_turns_flashes_error() {
    let mut app = test_app();
    app.last_esc = Some(Instant::now());
    app.update(Msg::Key(key(KeyCode::Esc)));
    assert!(!app.rewind_picker.is_open());
}

/// The whole point of issue 778: a settled session paints nothing at all. Any
/// poller that starts reporting a change on every tick trips this.
#[test]
fn settled_app_owes_no_frame_and_does_not_animate() {
    let mut app = app_without_splash();

    assert_eq!(app.cadence(), Cadence::IDLE);
    assert_eq!(app.tick(), Dirty::NO, "{QUIET}");
}

/// Nothing wakes the loop when a background thread drops an answer into a
/// shared slot, so `tick` has to go and look. The tick that first sees it is
/// also the only one allowed to claim a frame: `tick` runs on every turn of the
/// loop, so a poller that keeps saying yes never lets it sleep again.
#[track_caller]
fn assert_owes_one_frame(app: &mut App, arrival: impl FnOnce()) {
    assert_eq!(app.tick(), Dirty::NO, "{QUIET}");
    arrival();
    assert_eq!(app.tick(), Dirty::YES, "{OWED}");
    assert_eq!(app.tick(), Dirty::NO, "{QUIET}");
}

/// Providers publish their model list into a shared slot that wakes nothing,
/// so an open picker keeps showing the stale list until the user happens to
/// press a key.
#[test]
fn model_list_arriving_in_the_background_owes_a_frame() {
    let (mut app, models) = app_with_model_slot();
    app.execute_command(cmd("/model"), 0);
    assert!(app.model_picker.is_open());

    assert_owes_one_frame(&mut app, || {
        models.store(Some(Arc::new(ModelList {
            specs: vec![LATE_MODEL_SPEC.into()],
            providers: HashMap::new(),
            loading: false,
        })));
    });
}

/// Tool output streams into a subagent's chat while the parent chat is the one
/// on screen. Draining only the active chat would lose it, and the task picker
/// and a later switch would show nothing.
#[test]
fn tick_drains_live_bufs_of_background_chats() {
    let mut app = test_app();
    app.run_id = 1;
    app.update(agent_msg(tool_start(TASK_ID, "task")));
    app.update(subagent_msg(tool_start(SUB_TOOL_ID, "bash"), TASK_ID, None));
    let buf = Arc::new(maki_agent::SharedBuf::new());
    app.update(subagent_msg(
        AgentEvent::LiveToolBuf {
            id: SUB_TOOL_ID.into(),
            body: Arc::clone(&buf),
        },
        TASK_ID,
        None,
    ));
    assert_eq!(app.active_chat, 0, "the subagent's chat is the hidden one");

    assert_owes_one_frame(&mut app, || {
        buf.append(maki_agent::SnapshotLine::plain(TOOL_OUTPUT_LINE.into()));
    });
}

/// A plugin publishes hints from the Lua thread, and the loop never hears back
/// from that thread. The footer they draw in is on screen the whole time, so a
/// publish nobody polled for shows up on some later, unrelated keypress, or
/// never.
#[test]
fn status_hints_published_by_a_plugin_reach_the_screen() {
    let (mut app, plugin) = app_with_hints();
    plugin.publish(vec![hint_for(None)], Vec::new());

    assert!(
        !rendered(&mut app).contains(HINT_TEXT),
        "a hint no poller has seen must not be on screen"
    );
    assert_eq!(app.tick(), Dirty::YES, "{OWED}");
    assert!(rendered(&mut app).contains(HINT_TEXT));

    plugin.publish(Vec::new(), Vec::new());
    assert_eq!(app.tick(), Dirty::YES, "{OWED}");
    assert!(!rendered(&mut app).contains(HINT_TEXT));
}

fn hint_for(session: Option<MakiId>) -> HintEntry {
    HintEntry {
        plugin: Arc::from(HINT_PLUGIN),
        session,
        spans: vec![(HINT_TEXT.into(), HINT_STYLE.into())],
    }
}

#[test_case(true ; "own_session")]
#[test_case(false ; "other_session")]
fn session_hint_shows_only_in_its_tab(own: bool) {
    let (mut app, plugin) = app_with_hints();
    let owner = if own {
        app.state.session.id
    } else {
        MakiId::generate()
    };
    plugin.publish(vec![hint_for(Some(owner))], Vec::new());

    let _ = app.tick();

    assert_eq!(rendered(&mut app).contains(HINT_TEXT), own);
}

const SEGMENT_TEXT: &str = "2 running";

fn segment_for(session: Option<MakiId>) -> SegmentEntry {
    SegmentEntry {
        plugin: Arc::from(HINT_PLUGIN),
        id: "jobs".into(),
        session,
        text: SEGMENT_TEXT.into(),
        style: "status_dim".into(),
    }
}

#[test_case(true ; "own_session")]
#[test_case(false ; "other_session")]
fn session_segment_shows_only_in_its_tab(own: bool) {
    let (mut app, plugin) = app_with_hints();
    let owner = if own {
        app.state.session.id
    } else {
        MakiId::generate()
    };
    plugin.publish(Vec::new(), vec![segment_for(Some(owner))]);

    let _ = app.tick();

    assert_eq!(rendered(&mut app).contains(SEGMENT_TEXT), own);
}

const RENDERED_WIDTH: u16 = 80;
const RENDERED_HEIGHT: u16 = 24;
const CHIP_PLUGIN_NAME: &str = "chips";
const CHIP_PLUGIN: &str = r#"
maki.ui.input_rules({
  ns = "skill",
  pattern = [[\$skill:([\w-]+)]],
  mark = { conceal = "[$1]", atomic = true },
})
"#;
const CHIP_PROMPT: &str = "use $skill:go now";
const CHIP_SOURCE: &str = "$skill:go";
const CHIP_DRAWN: &str = "use [go] now";
const CHIP_TAIL: &str = " now";

/// The rule goes from the Lua thread to the screen with no frame asked for,
/// so only `tick` can pick it up, and the same goes for its removal.
#[test]
fn a_plugin_rule_draws_a_chip_until_the_plugin_unloads() {
    let host = new_host();
    host.load_source(CHIP_PLUGIN_NAME, CHIP_PLUGIN).unwrap();
    let mut app = test_app();
    app.input_rules_reader = host.input_rules_reader();
    assert_eq!(app.tick(), Dirty::YES, "{OWED}");

    type_keys(&mut app, CHIP_PROMPT);
    assert!(rendered(&mut app).contains(CHIP_DRAWN));

    for _ in 0..=CHIP_TAIL.len() {
        app.update(Msg::Key(key(KeyCode::Left)));
    }
    let chip_start = CHIP_PROMPT.find(CHIP_SOURCE).unwrap();
    assert_eq!(app.input_box.buffer.cursor_byte(), chip_start);
    app.update(Msg::Key(key(KeyCode::Right)));
    assert_eq!(
        app.input_box.buffer.cursor_byte(),
        chip_start + CHIP_SOURCE.len()
    );

    host.unload(CHIP_PLUGIN_NAME).unwrap();
    assert_eq!(app.tick(), Dirty::YES, "{OWED}");
    assert!(rendered(&mut app).contains(CHIP_SOURCE));
}

const PREVIEW_PLUGIN_NAME: &str = "preview";
const PREVIEW_PLUGIN: &str = r#"
maki.ui.input_rules({
  ns = "md",
  treesitter = {
    lang = "markdown",
    query = {
      markdown = [[
        (atx_heading (atx_h1_marker) @hidden) @heading
        (fenced_code_block (fenced_code_block_delimiter) @fence)
        (fenced_code_block
          (info_string (language) @injection.language)
          (code_fence_content) @injection.content)
      ]],
      markdown_inline = [[
        (strong_emphasis (emphasis_delimiter) @hidden) @strong
        (emphasis (emphasis_delimiter) @hidden) @em
        (code_span (code_span_delimiter) @hidden) @code
      ]],
    },
    captures = {
      hidden = { conceal = "", reveal = "cursor" },
      heading = { hl = { underline = true } },
      strong = { hl = { bold = true } },
      em = { hl = { italic = true } },
      code = { hl = { reversed = true } },
      fence = { hl = { dim = true } },
    },
  },
})
"#;
const PREVIEW_PROMPT: &str =
    "# Title\nsay **hi** to *you* and `snippet`\n```rust\nfn main() {}\n```";
const PREVIEW_RAW: &str = "say **hi** to *you* and `snippet`";
const PREVIEW_DRAWN: &str = "say hi to you and snippet";

/// The style of the first cell of {needle} on the screen.
fn style_of(buffer: &Buffer, needle: &str) -> Style {
    let area = buffer.area;
    let (col, row) = (0..area.height)
        .find_map(|row| {
            let line: String = (0..area.width)
                .map(|col| buffer[(col, row)].symbol())
                .collect();
            let at = line.find(needle)?;
            Some((line[..at].chars().count() as u16, row))
        })
        .unwrap_or_else(|| panic!("{needle:?} is not on the screen"));
    buffer[(col, row)].style()
}

/// Bold, italic, a heading, a code span and fenced code, all from one Lua
/// rule. The tick after the paste can only hand the parse to the worker,
/// which runs when the test says so. A raw frame after that tick shows the
/// UI thread never parsed, and the size of the paste does not change that.
#[test]
fn a_markdown_preview_plugin_draws_the_prompt_once_parsed() {
    crate::highlight::warmup();
    decor_worker::manual();
    let host = new_host();
    host.load_source(PREVIEW_PLUGIN_NAME, PREVIEW_PLUGIN)
        .unwrap();
    let mut app = test_app();
    app.input_rules_reader = host.input_rules_reader();
    let _ = app.tick();
    while decor_worker::run_queued() > 0 {
        let _ = app.tick();
    }

    app.update(Msg::Paste(PREVIEW_PROMPT.into()));
    let _ = app.tick();
    assert!(rendered(&mut app).contains(PREVIEW_RAW));
    assert_eq!(decor_worker::run_queued(), 1);
    assert_eq!(app.tick(), Dirty::YES, "{OWED}");

    let screen = rendered_buffer(&mut app);
    let text = buffer_text(&screen);
    assert!(text.contains(PREVIEW_DRAWN), "{text}");
    assert!(!text.contains("# Title"), "{text}");
    let modifiers = |needle| style_of(&screen, needle).add_modifier;
    assert!(modifiers("Title").contains(Modifier::UNDERLINED));
    assert!(modifiers("hi to").contains(Modifier::BOLD));
    assert!(modifiers("you and").contains(Modifier::ITALIC));
    assert!(modifiers("snippet").contains(Modifier::REVERSED));
    assert!(modifiers("```rust").contains(Modifier::DIM));
    assert_ne!(style_of(&screen, "fn main").fg, style_of(&screen, "say").fg);
}

fn rendered_buffer(app: &mut App) -> Buffer {
    draw_sized(app, RENDERED_WIDTH, RENDERED_HEIGHT).1
}

fn rendered(app: &mut App) -> String {
    buffer_text(&rendered_buffer(app))
}

/// The event loop shows the terminal cursor on whatever `view` reports, and
/// an IME anchors its preedit text there.
#[test]
fn view_reports_the_input_caret_until_an_overlay_takes_the_keyboard() {
    let mut app = test_app();
    assert!(draw_to_buffer(&mut app).0.is_some(), "{CURSOR_ON_INPUT}");

    app.update(Msg::Key(kb::HELP.to_key_event()));
    assert_eq!(
        draw_to_buffer(&mut app).0,
        None,
        "{OVERLAY_TAKES_THE_CURSOR}"
    );
}

/// Only the chat input stopped painting its caret, so the terminal cursor
/// shows for it and stays parked under anything else that has the keyboard.
#[test]
fn only_the_chat_input_shows_the_terminal_cursor() {
    let mut app = test_app();
    assert!(app.shows_terminal_cursor());
    app.update(Msg::Key(kb::HELP.to_key_event()));
    assert!(!app.shows_terminal_cursor());
}

const CARET_FLOAT_MARK: &str = "xqcaret";
const CARET_FLOAT_HEIGHT: u16 = 3;
const CARET_FLOAT_WIDTH: u16 = 12;
const CARET_FLOAT_DRAWN: &str = "the caret anchored float has to be on screen";
const CARET_EXPECTED: &str = "the input box draws a caret with nothing in its way";

fn open_float(app: &mut App, line: SnapshotLine, config: FloatConfig, focus: bool) {
    let buf = Arc::new(SharedBuf::new());
    buf.append(line);
    let (event_tx, _event_rx) = unbounded_channel::<WinEvent>();
    let (_cmd_tx, cmd_rx) = unbounded_channel::<WinCommand>();
    app.float_mgr.open(buf, config, focus, event_tx, cmd_rx);
}

/// A borderless float for the input caret, holding one line nothing else on
/// screen says, so a test can find the row it was placed on.
fn open_caret_float(app: &mut App) {
    let config = FloatConfig {
        width: Dimension::Abs(CARET_FLOAT_WIDTH),
        height: Dimension::Abs(CARET_FLOAT_HEIGHT),
        anchor: maki_lua::Anchor::InputCaret,
        border: Border::None,
        ..FloatConfig::default()
    };
    open_float(
        app,
        SnapshotLine::plain(CARET_FLOAT_MARK.into()),
        config,
        true,
    );
}

fn draw_sized(app: &mut App, width: u16, height: u16) -> (Option<Position>, Buffer) {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut cursor = None;
    terminal.draw(|frame| cursor = app.view(frame)).unwrap();
    (cursor, terminal.backend().buffer().clone())
}

fn draw_to_buffer(app: &mut App) -> (Option<Position>, Buffer) {
    draw_sized(app, TEST_AREA.width, TEST_AREA.height)
}

/// Paints a frame and reports the terminal cursor plus the row the
/// caret-anchored float landed on.
fn draw_caret_float(app: &mut App) -> (Option<Position>, u16) {
    let (cursor, buffer) = draw_to_buffer(app);
    let row = (0..buffer.area.height)
        .find(|&y| {
            (0..buffer.area.width)
                .filter_map(|x| buffer.cell(Position::new(x, y)))
                .map(ratatui::buffer::Cell::symbol)
                .collect::<String>()
                .contains(CARET_FLOAT_MARK)
        })
        .expect(CARET_FLOAT_DRAWN);
    (cursor, row)
}

/// A focused float reads keys, and the help modal is the other overlay that
/// takes the keyboard. Neither owns the caret: reporting none drops the window
/// in the middle of the screen.
#[test]
fn a_caret_anchored_float_stays_on_the_caret_when_an_overlay_takes_the_keyboard() {
    let mut app = test_app();
    let caret = draw_to_buffer(&mut app).0.expect(CARET_EXPECTED);

    open_caret_float(&mut app);
    let (cursor, row) = draw_caret_float(&mut app);
    assert_eq!(cursor, None, "{OVERLAY_TAKES_THE_CURSOR}");
    assert_eq!(
        row,
        caret.y - CARET_FLOAT_HEIGHT,
        "the float sits on the roomier side of the caret, not in the centre"
    );

    app.update(Msg::Key(kb::HELP.to_key_event()));
    assert_eq!(
        draw_caret_float(&mut app).1,
        row,
        "a modal opening must not move it either"
    );
}

/// The one case with no caret at all: the input box is not drawn, so the
/// centred default is what is left.
#[test]
fn a_caret_anchored_float_falls_back_when_the_input_box_is_off_screen() {
    let mut app = test_app();
    open_caret_float(&mut app);
    open_split_window(&mut app, Split::Below);

    let (cursor, row) = draw_caret_float(&mut app);
    assert_eq!(cursor, None, "{OVERLAY_TAKES_THE_CURSOR}");
    assert_eq!(row, (TEST_AREA.height - CARET_FLOAT_HEIGHT) / 2);
}

const IME_TEXT: &str = "a漢b";
/// Matches no theme, so no key previews one: a preview calls `theme::set`, which is
/// process-global.
const IME_UNMATCHED_THEME_TEXT: &str = "漢b";
const IME_FLOAT_PREFIX: &str = "a漢";
const IME_CARET_STYLE_REVERSED: Style = Style::new().add_modifier(Modifier::REVERSED);
const IME_PICKER_SYMBOL: &str = "b";
const IME_PROMPT_TEXT: &str = "xyz";
const IME_PROMPT_SYMBOL: &str = "z";
const IME_FLOAT_SYMBOL: &str = "f";
const IME_POPUP_TEXT: &str = "popup";
const IME_LOGIN_QUERY: &str = "custom";
const IME_PROMPT_ID: &str = "perm-ime";
const IME_TOOL: &str = "bash";
const IME_MODAL_TEXT: &str = "q";
const IME_NARROW_WIDTH: u16 = 40;
const IME_NARROW_PROMPT_WIDTH: u16 = 60;
const IME_SPACED_WORD: &str = "word ";
const IME_WIDE_CHAR: &str = "漢";
const IME_REASON_WORDS: usize = 40;
const IME_SPACE: &str = " ";
const IME_DENY_KEY: char = 'n';
const IME_WRAP_BOUNDARY_WIDTH: u16 = 60;
const IME_BOUNDARY_HEAD: &str = "xxxxx";
const IME_BOUNDARY_TAIL: char = 'y';
const IME_BOUNDARY_TAIL_LEN: usize = 30;
const IME_PICKER_NEVER_SHOWED: &str = "the file picker never became visible";
const IME_SCOPE: &str = "execute";
const IME_SCOPE_WORD: &str = "wrapping ";
const IME_WRAPPED_SCOPE_WORDS: usize = 30;
const IME_FIELD_DRAWN: &str = "an open text field has to report where it painted its caret";
const IME_CELL_IS_CARET: &str = "the reported cell has to hold the caret the field painted";
const IME_FIELD_OVERFLOWS: &str = "a field wider than its row reports no caret";
const IME_KEYS_OWNER: &str = "the cursor parks on the field the keys reach";
const IME_FLOAT_WIDTH: u16 = 20;
const IME_FLOAT_HEIGHT: u16 = 3;

fn type_text(app: &mut App, text: &str) {
    for c in text.chars() {
        app.update(Msg::Key(key(KeyCode::Char(c))));
    }
}

fn press(app: &mut App, code: KeyCode) {
    app.update(Msg::Key(key(code)));
}

fn type_ime_text(app: &mut App) {
    type_text(app, IME_TEXT);
    press(app, KeyCode::Left);
}

fn picker_cursor() -> Style {
    crate::theme::current().cursor
}

fn open_search_field(app: &mut App) -> Style {
    open_search(app);
    type_ime_text(app);
    picker_cursor()
}

fn open_painted_file_picker(app: &mut App) {
    open_file_picker(app);
    let deadline = Instant::now() + WALK_TIMEOUT;
    while !app.file_picker.is_visible() {
        assert!(Instant::now() < deadline, "{IME_PICKER_NEVER_SHOWED}");
        let _ = app.tick();
        std::thread::yield_now();
    }
}

fn open_file_picker_field(app: &mut App) -> Style {
    open_painted_file_picker(app);
    type_ime_text(app);
    picker_cursor()
}

fn open_model_picker(app: &mut App) {
    app.run_builtin(BuiltinAction::ModelPicker);
}

fn open_list_picker_field(app: &mut App) -> Style {
    open_model_picker(app);
    type_ime_text(app);
    picker_cursor()
}

fn open_rewind_field(app: &mut App) -> Style {
    open_rewind(app);
    type_ime_text(app);
    picker_cursor()
}

/// Types [`IME_UNMATCHED_THEME_TEXT`], so no key previews a theme.
fn open_theme_field(app: &mut App) -> Style {
    open_theme(app);
    type_text(app, IME_UNMATCHED_THEME_TEXT);
    press(app, KeyCode::Left);
    picker_cursor()
}

fn open_mcp_field(app: &mut App) -> Style {
    open_mcp(app);
    type_ime_text(app);
    picker_cursor()
}

fn open_login_list_field(app: &mut App) -> Style {
    open_login_provider_list(app);
    type_ime_text(app);
    picker_cursor()
}

fn open_login_name_step(app: &mut App) {
    open_login_provider_list(app);
    type_text(app, IME_LOGIN_QUERY);
    press(app, KeyCode::Enter);
}

fn open_login_text_field(app: &mut App) -> Style {
    open_login_name_step(app);
    type_ime_text(app);
    picker_cursor()
}

fn open_deny_prompt(app: &mut App, scope: &str) {
    app.permission_prompt.push(
        asker(IME_PROMPT_ID),
        ToolKey::native(IME_TOOL),
        vec![scope.into()],
        ProjectAnswers::Saved,
        None,
    );
    press(app, KeyCode::Char(IME_DENY_KEY));
}

fn open_deny_field_with(app: &mut App, scope: &str, text: &str) -> Style {
    open_deny_prompt(app, scope);
    type_text(app, text);
    press(app, KeyCode::Left);
    IME_CARET_STYLE_REVERSED
}

fn open_deny_field(app: &mut App) -> Style {
    open_deny_field_with(app, IME_SCOPE, IME_TEXT)
}

fn open_deny_field_under_a_wrapped_scope(app: &mut App) -> Style {
    let scope = IME_SCOPE_WORD.repeat(IME_WRAPPED_SCOPE_WORDS);
    open_deny_field_with(app, &scope, IME_TEXT)
}

fn paints_style(cell: &Cell, style: Style) -> bool {
    style.fg.is_none_or(|fg| cell.fg == fg)
        && style.bg.is_none_or(|bg| cell.bg == bg)
        && cell.modifier.contains(style.add_modifier)
}

/// The preedit lands on the terminal cursor, so the reported cell has to be the
/// one the field painted its caret in, past a wide char, and not a guess at it.
#[test_case(open_search_field as fn(&mut App) -> Style ; "search")]
#[test_case(open_file_picker_field as fn(&mut App) -> Style ; "file_picker")]
#[test_case(open_list_picker_field as fn(&mut App) -> Style ; "list_picker")]
#[test_case(open_rewind_field as fn(&mut App) -> Style ; "rewind_picker")]
#[test_case(open_theme_field as fn(&mut App) -> Style ; "theme_picker")]
#[test_case(open_mcp_field as fn(&mut App) -> Style ; "mcp_picker")]
#[test_case(open_login_list_field as fn(&mut App) -> Style ; "login_list_step")]
#[test_case(open_login_text_field as fn(&mut App) -> Style ; "login_text_step")]
#[test_case(open_deny_field as fn(&mut App) -> Style ; "permission_deny_field")]
#[test_case(open_deny_field_under_a_wrapped_scope as fn(&mut App) -> Style ; "permission_deny_field_under_a_wrapped_line")]
fn an_overlay_text_field_parks_the_cursor_on_its_caret(open: fn(&mut App) -> Style) {
    let mut app = test_app();
    let caret_style = open(&mut app);

    let (cursor, buffer) = draw_to_buffer(&mut app);
    let cell = buffer
        .cell(cursor.expect(IME_FIELD_DRAWN))
        .expect(IME_FIELD_DRAWN);
    assert_eq!(cell.symbol(), IME_PICKER_SYMBOL, "{IME_CELL_IS_CARET}");
    assert!(paints_style(cell, caret_style), "{IME_CELL_IS_CARET}");
}

const ZONE_FIELD_UNSELECTABLE: &str = "a picker's field has to sit in a selectable overlay zone";

/// The mouse selects a picker's text through the overlay zone, which is the
/// rect the picker hands back from its `view`.
#[test_case(open_search_field as fn(&mut App) -> Style ; "search")]
#[test_case(open_file_picker_field as fn(&mut App) -> Style ; "file_picker")]
#[test_case(open_list_picker_field as fn(&mut App) -> Style ; "list_picker")]
#[test_case(open_rewind_field as fn(&mut App) -> Style ; "rewind_picker")]
#[test_case(open_theme_field as fn(&mut App) -> Style ; "theme_picker")]
#[test_case(open_mcp_field as fn(&mut App) -> Style ; "mcp_picker")]
#[test_case(open_login_list_field as fn(&mut App) -> Style ; "login_list_step")]
fn an_open_pickers_field_sits_in_its_overlay_zone(open: fn(&mut App) -> Style) {
    let mut app = test_app();
    open(&mut app);

    let caret = draw_to_buffer(&mut app).0.expect(IME_FIELD_DRAWN);

    let zone = app.zone_at(caret.y, caret.x).map(|zone| zone.zone);
    assert_eq!(
        zone,
        Some(SelectionZone::Overlay),
        "{ZONE_FIELD_UNSELECTABLE}"
    );
}

const ZONE_FOLLOWS_THE_TOP_PICKER: &str =
    "the overlay zone follows the picker painted on top, not the one holding the keys";

/// The search holds the keys over the model picker, which is painted over it.
#[test]
fn the_overlay_zone_follows_the_picker_painted_on_top() {
    let zone_at_the_model_field = |with_search: bool| {
        let mut app = test_app();
        open_list_picker_field(&mut app);
        let field = draw_to_buffer(&mut app).0.expect(IME_FIELD_DRAWN);
        if with_search {
            open_search(&mut app);
            draw_to_buffer(&mut app);
        }
        app.zone_at(field.y, field.x)
            .map(|zone| (zone.zone, zone.area))
    };

    let alone = zone_at_the_model_field(false);
    assert_eq!(
        alone.map(|(zone, _)| zone),
        Some(SelectionZone::Overlay),
        "{ZONE_FIELD_UNSELECTABLE}"
    );
    assert_eq!(
        zone_at_the_model_field(true),
        alone,
        "{ZONE_FOLLOWS_THE_TOP_PICKER}"
    );
}

#[test]
fn a_login_field_pushed_out_of_its_modal_reports_no_caret() {
    let mut app = test_app();
    open_login_text_field(&mut app);

    assert_eq!(
        draw_sized(&mut app, IME_NARROW_WIDTH, TEST_AREA.height).0,
        None,
        "{IME_FIELD_OVERFLOWS}"
    );
}

#[test]
fn an_empty_deny_field_parks_the_cursor_on_the_head_of_its_guidance_in_a_narrow_terminal() {
    let mut app = test_app();
    open_deny_field_with(&mut app, IME_SCOPE, "");

    let (cursor, buffer) = draw_sized(&mut app, IME_NARROW_PROMPT_WIDTH, TEST_AREA.height);
    let cell = buffer
        .cell(cursor.expect(IME_FIELD_DRAWN))
        .expect(IME_FIELD_DRAWN);
    assert_eq!(
        cell.symbol(),
        &DEFAULT_DENY_GUIDANCE[..1],
        "{IME_CELL_IS_CARET}"
    );
    assert!(
        paints_style(cell, IME_CARET_STYLE_REVERSED),
        "{IME_CELL_IS_CARET}"
    );
}

/// The caret is placeable while it is on the field's first row, wherever the
/// rest of the reason wraps to.
#[test_case(IME_SPACED_WORD, true => Some("w".to_string()) ; "spaced_reason_with_the_caret_on_the_first_row")]
#[test_case(IME_SPACED_WORD, false => None ; "spaced_reason_with_the_caret_at_the_wrapped_end")]
#[test_case(IME_WIDE_CHAR, true => None ; "space_free_reason_wider_than_the_row")]
fn a_long_deny_reason_parks_the_cursor_only_on_its_first_row(
    word: &str,
    home: bool,
) -> Option<String> {
    let mut app = test_app();
    open_deny_prompt(&mut app, IME_SCOPE);
    type_text(&mut app, &word.repeat(IME_REASON_WORDS));
    if home {
        press(&mut app, KeyCode::Home);
    }

    let (cursor, buffer) = draw_to_buffer(&mut app);
    cursor.map(|pos| {
        buffer
            .cell(pos)
            .expect(IME_FIELD_DRAWN)
            .symbol()
            .to_string()
    })
}

/// ratatui drops a space that falls on a soft wrap, so there is no cell to
/// park on.
#[test]
fn a_caret_on_a_space_dropped_at_the_soft_wrap_reports_no_caret() {
    let mut app = test_app();
    open_login_name_step(&mut app);
    type_text(&mut app, IME_BOUNDARY_HEAD);
    type_text(&mut app, IME_SPACE);
    type_text(
        &mut app,
        &IME_BOUNDARY_TAIL.to_string().repeat(IME_BOUNDARY_TAIL_LEN),
    );
    press(&mut app, KeyCode::Home);
    for _ in IME_BOUNDARY_HEAD.chars() {
        press(&mut app, KeyCode::Right);
    }

    assert_eq!(
        draw_sized(&mut app, IME_WRAP_BOUNDARY_WIDTH, TEST_AREA.height).0,
        None,
        "{IME_FIELD_OVERFLOWS}"
    );
}

fn open_cursor_float(app: &mut App) {
    let line = SnapshotLine {
        spans: [
            (IME_FLOAT_PREFIX, SpanStyle::Default),
            (IME_FLOAT_SYMBOL, SpanStyle::Named(CURSOR_STYLE_NAME.into())),
        ]
        .map(|(text, style)| SnapshotSpan {
            text: text.into(),
            style,
        })
        .into(),
        layout: None,
    };
    let config = FloatConfig {
        width: Dimension::Abs(IME_FLOAT_WIDTH),
        height: Dimension::Abs(IME_FLOAT_HEIGHT),
        border: Border::None,
        ..FloatConfig::default()
    };
    open_float(app, line, config, true);
}

/// Keys go to the first open picker in `KeyboardOwner` order, whichever one is
/// painted on top.
#[test]
fn with_two_pickers_open_the_cursor_parks_on_the_first_ones_field() {
    let caret_with = |open: fn(&mut App)| {
        let mut app = test_app();
        open(&mut app);
        draw_to_buffer(&mut app).0.expect(IME_FIELD_DRAWN)
    };
    let search_alone = caret_with(|app| _ = open_search_field(app));
    let model_alone = caret_with(|app| _ = open_list_picker_field(app));
    let both = caret_with(|app| {
        open_list_picker_field(app);
        open_search_field(app);
    });

    assert_ne!(search_alone, model_alone, "{IME_KEYS_OWNER}");
    assert_eq!(both, search_alone, "{IME_KEYS_OWNER}");
}

fn open_typed_deny_prompt(app: &mut App) {
    open_deny_field_with(app, IME_SCOPE, IME_PROMPT_TEXT);
}

fn open_unfocused_popup(app: &mut App) {
    let config = FloatConfig {
        width: Dimension::Abs(IME_FLOAT_WIDTH),
        height: Dimension::Abs(IME_FLOAT_HEIGHT),
        border: Border::None,
        ..FloatConfig::default()
    };
    open_float(
        app,
        SnapshotLine::plain(IME_POPUP_TEXT.into()),
        config,
        false,
    );
}

fn open_usage(app: &mut App) {
    app.usage_modal.toggle();
}

fn open_btw(app: &mut App) {
    let (_tx, rx) = unbounded_channel::<BtwEvent>();
    app.btw_modal.open(IME_MODAL_TEXT, rx);
}

pub(crate) fn open_pack_review(app: &mut App) {
    app.pack_review
        .open(IME_MODAL_TEXT.into(), PackPlan::default());
}

/// The first holder of the keyboard, in `KeyboardOwner` order, has the cursor,
/// whatever the paint order is. The symbol under the cursor names whose caret
/// it is.
#[test_case(open_cursor_float as fn(&mut App), IME_FLOAT_SYMBOL ; "focused_float")]
#[test_case(|app: &mut App| { open_list_picker_field(app); open_unfocused_popup(app); }, IME_PICKER_SYMBOL ; "unfocused_popup_leaves_the_picker")]
#[test_case(|app: &mut App| { open_list_picker_field(app); open_cursor_float(app); }, IME_FLOAT_SYMBOL ; "focused_float_beats_a_picker")]
#[test_case(|app: &mut App| { open_list_picker_field(app); open_typed_deny_prompt(app); }, IME_PROMPT_SYMBOL ; "deny_field_beats_a_picker")]
#[test_case(|app: &mut App| { open_search_field(app); focus_queue(app); }, IME_PICKER_SYMBOL ; "search_beats_the_queue")]
fn the_cursor_parks_on_the_field_the_keys_reach(setup: fn(&mut App), expected: &str) {
    let mut app = test_app();
    setup(&mut app);

    let (cursor, buffer) = draw_to_buffer(&mut app);
    let cell = buffer
        .cell(cursor.expect(IME_FIELD_DRAWN))
        .expect(IME_FIELD_DRAWN);
    assert_eq!(cell.symbol(), expected, "{IME_KEYS_OWNER}");
}

/// An owner with no field of its own leaves no caret, not even the one of the
/// picker it keeps the keys from. The file picker counts here until its first
/// walk shows it.
#[test_case(KeyboardOwner::Alert ; "alert")]
#[test_case(KeyboardOwner::Permission ; "permission_without_the_deny_field")]
#[test_case(KeyboardOwner::PackReview ; "pack_review")]
#[test_case(KeyboardOwner::PlanForm ; "plan_form")]
#[test_case(KeyboardOwner::Help ; "help")]
#[test_case(KeyboardOwner::Usage ; "usage")]
#[test_case(KeyboardOwner::Btw ; "btw")]
#[test_case(KeyboardOwner::FilePicker ; "unpainted_file_picker")]
#[test_case(KeyboardOwner::Queue ; "queue")]
fn an_owner_without_a_field_over_a_picker_reports_no_caret(owner: KeyboardOwner) {
    let mut app = test_app();
    open_list_picker_field(&mut app);
    open_owner(&mut app, owner);

    assert_eq!(
        draw_to_buffer(&mut app).0,
        None,
        "{IME_KEYS_OWNER}: {owner:?}"
    );
}

/// The focused queue answers the keys, so the input box under it is not
/// where anyone types: no caret is reported for it.
#[test]
fn a_focused_queue_takes_the_caret_from_the_input_box() {
    let mut app = test_app();
    focus_queue(&mut app);

    assert_eq!(draw_to_buffer(&mut app).0, None, "{IME_KEYS_OWNER}");

    app.queue.unfocus();
    assert!(draw_to_buffer(&mut app).0.is_some(), "{CARET_EXPECTED}");
}

/// A plugin slices `text` with the Lua string library, which counts bytes, so
/// every offset in the snapshot has to be a byte offset.
#[test]
fn input_snapshot_offsets_are_byte_offsets() {
    let mut app = test_app();
    app.input_box.set_input("日本");
    app.input_box.buffer.move_to_end();

    let st = app.input_snapshot();
    let text = st["text"].as_str().unwrap();
    let cursor = st["cursor"].as_u64().unwrap() as usize;
    assert_eq!(cursor, 6);
    assert_eq!(&text[..cursor], "日本", "the offset has to slice the value");
}

/// The line and column the cursor sits on are a slice of `text` and `cursor`,
/// so Lua takes them for itself. A field is forever once it ships, and these
/// two would have to be kept in step with a buffer that already answers.
#[test]
fn input_snapshot_carries_nothing_a_slice_would_give() {
    const DRAFT: &str = "first\nsecond";
    let mut app = test_app();
    app.input_box.set_input(DRAFT);
    app.input_box.buffer.move_to_end();

    assert_eq!(
        app.input_snapshot(),
        serde_json::json!({
            "session_id": app.state.session.id.to_string(),
            "text": DRAFT,
            "cursor": DRAFT.len(),
            "anchor": null,
            "version": app.input_box.buffer.version(),
        })
    );
}

/// The edit a plugin plans right after reading, both guards naming the value
/// it read. Tests spoil one guard at a time from here.
fn planned_edit(app: &App, start: usize, stop: usize, text: &str) -> InputEdit {
    edit_planned_on(&app.input_snapshot(), start, stop, text)
}

/// Plans against {st}, an input snapshot as a handler is handed it.
fn edit_planned_on(st: &serde_json::Value, start: usize, stop: usize, text: &str) -> InputEdit {
    InputEdit {
        edits: vec![TextEdit {
            start,
            stop,
            text: text.into(),
        }],
        version: st["version"].as_u64().unwrap(),
        session_id: st["session_id"].as_str().unwrap().into(),
        caller: trusted().owned_by(Arc::from(EDIT_PLUGIN)),
        cursor: None,
        anchor: None,
        strict: false,
        marks: None,
    }
}

/// Every plugin write is answered against the terminal the box would be
/// drawn in, so a test that does not care about the size passes the one the
/// rest of the file paints with.
fn apply_edit(app: &mut App, edit: InputEdit) -> Result<serde_json::Value, String> {
    app.apply_input_edit(edit, TEST_AREA)
}

/// Typing elsewhere is the common race, and refusing it would make a plugin
/// lose to every keystroke. The plugin cannot work out the new version or
/// cursor from the text it read, so the answer hands both back.
#[test]
fn a_stale_input_edit_lands_past_typing_elsewhere() {
    const FIXED: &str = "please fix src/main.rs";
    let mut app = test_app();
    app.input_box.set_input("fix @src");
    let planned = planned_edit(&app, 4, 8, "src/main.rs");

    app.input_box.buffer.set_cursor(0, 0);
    app.input_box.buffer.insert_text("please ");

    let answer = apply_edit(&mut app, planned).unwrap();
    assert_eq!(app.input_box.buffer.value(), FIXED);
    assert_eq!(
        answer,
        serde_json::json!({
            "version": app.input_box.buffer.version(),
            "cursor": FIXED.len(),
        })
    );
}

/// Reading again and retrying is what the docs tell a plugin to do after any
/// refusal, so the retry has to land. For `strict` that is also the proof it
/// still takes the current version.
#[test_case(false, |input| { input.buffer.set_cursor(0, 0); input.buffer.push_char('x') }, EDIT_CONFLICT_ERR ; "typed_where_the_edit_lands")]
#[test_case(false, |input| { input.history_up(); },                                         INPUT_REPLACED_ERR ; "history_recall")]
#[test_case(true,  |input| { input.buffer.move_to_end(); input.buffer.push_char('!') },    STALE_VERSION_ERR  ; "strict_after_typing_elsewhere")]
fn a_refused_input_edit_lands_once_read_again(strict: bool, user: fn(&mut InputBox), err: &str) {
    // Recalling this logs a diff far from the edit, since it shares its start
    // with the prompt. The offsets still point into another prompt.
    const RECALLED: &str = "hello world, again";
    let mut app = test_app();
    app.input_box.set_input(RECALLED);
    let _ = app.input_box.submit();
    app.input_box.set_input("hello world");
    let plan = |app: &App| InputEdit {
        strict,
        ..planned_edit(app, 0, 0, "> ")
    };
    let planned = plan(&app);

    user(&mut app.input_box);
    let seen = app.input_box.buffer.value().to_owned();

    let refused = apply_edit(&mut app, planned).unwrap_err();
    assert!(refused.starts_with(err), "{refused}");
    assert_eq!(app.input_box.buffer.value(), seen);

    let retry = plan(&app);
    apply_edit(&mut app, retry).unwrap();
    assert_eq!(app.input_box.buffer.value(), format!("> {seen}"));
}

/// Focus can move between the read and the write, and the version cannot tell
/// the tabs apart: both buffers count from zero, so a tab typed in about as
/// much agrees on a version while holding someone else's text.
#[test]
fn an_input_edit_naming_another_session_is_refused() {
    let mut app = test_app();
    app.input_box.set_input("hello");

    let stale = InputEdit {
        session_id: OTHER_SESSION_ID.into(),
        ..planned_edit(&app, 0, 5, "bye")
    };
    let err = apply_edit(&mut app, stale).unwrap_err();
    assert!(err.contains(OTHER_SESSION_ID), "the error names it: {err}");
    assert_eq!(app.input_box.buffer.value(), "hello");

    let planned = planned_edit(&app, 0, 5, "bye");
    assert!(apply_edit(&mut app, planned).is_ok());
    assert_eq!(app.input_box.buffer.value(), "bye");
}

/// A prompt, a form or a `below` split takes the input box off screen, and a
/// write there is sent once the panel gives the input back.
#[test]
fn an_input_edit_is_refused_while_the_input_is_off_screen() {
    let mut app = test_app();
    app.input_box.set_input("hello");
    open_split_window(&mut app, Split::Below);

    let planned = planned_edit(&app, 0, 5, "bye");
    let err = apply_edit(&mut app, planned).unwrap_err();
    assert_eq!(err, INPUT_NOT_LIVE_ERR);
    assert_eq!(app.input_box.buffer.value(), "hello");

    app.float_mgr.close_all();
    let planned = planned_edit(&app, 0, 5, "bye");
    assert!(apply_edit(&mut app, planned).is_ok());
    assert_eq!(app.input_box.buffer.value(), "bye");
}

/// A batch of wakes is handled between two frames, so a prompt and a plugin's
/// edit can arrive in the same one. Asking the frame that was painted before
/// either of them would let the write land in a box the user has already lost
/// sight of.
#[test]
fn an_input_edit_meets_a_prompt_opened_since_the_last_frame() {
    let mut app = test_app();
    app.input_box.set_input("hello");
    draw_to_buffer(&mut app);

    open_permission_prompt(&mut app);

    let planned = planned_edit(&app, 0, 5, "bye");
    let err = apply_edit(&mut app, planned).unwrap_err();
    assert_eq!(err, INPUT_NOT_LIVE_ERR);
    assert_eq!(app.input_box.buffer.value(), "hello");
}

/// An overlay leaves the box on screen under it and still takes the user's
/// eyes and keys, so a draft written while one is up is read by nobody.
#[test]
fn an_input_edit_is_refused_while_an_overlay_is_up() {
    let mut app = test_app();
    app.input_box.set_input("hello");

    let tmp = TempDir::new().unwrap();
    app.file_picker.open(&tmp.path().to_string_lossy());
    let planned = planned_edit(&app, 0, 5, "bye");
    let err = apply_edit(&mut app, planned).unwrap_err();
    assert_eq!(err, INPUT_NOT_LIVE_ERR);
    assert_eq!(app.input_box.buffer.value(), "hello");

    app.file_picker.close();
    let planned = planned_edit(&app, 0, 5, "bye");
    assert!(apply_edit(&mut app, planned).is_ok());
    assert_eq!(app.input_box.buffer.value(), "bye");
}

/// The transcript keeps `MIN_CHAT_ROWS` whatever else is on screen, so a
/// short enough terminal leaves the input box no rows and it is never drawn.
#[test]
fn an_input_edit_is_refused_when_the_terminal_cannot_fit_the_input_box() {
    const TOO_SHORT: u16 = MIN_CHAT_ROWS + 1;
    let mut app = test_app();
    app.input_box.set_input("hello");
    let cramped = Rect::new(0, 0, TEST_AREA.width, TOO_SHORT);

    let planned = planned_edit(&app, 0, 5, "bye");
    let err = app.apply_input_edit(planned, cramped).unwrap_err();
    assert_eq!(err, INPUT_NOT_LIVE_ERR);
    assert_eq!(app.input_box.buffer.value(), "hello");

    let planned = planned_edit(&app, 0, 5, "bye");
    assert!(apply_edit(&mut app, planned).is_ok());
    assert_eq!(app.input_box.buffer.value(), "bye");
}

/// `$EDITOR`, a restored draft and a rewind prompt all come back through
/// `set_input`, and none of them is a plugin write: a tab-indented prompt has
/// to reach the model as the user wrote it.
#[test]
fn editor_text_keeps_its_tabs() {
    const EDITED: &str = "fn main() {
	println!();
}";
    let mut app = test_app();
    app.input_box.set_input(EDITED);
    assert_eq!(app.input_snapshot()["text"], serde_json::json!(EDITED));
}

/// When the picker gives up on a directory it cannot list, the flash is the
/// only trace the user gets. Forwarding it moved from `view` into `tick`, and
/// dropping that hop closes the picker with no explanation at all. The loop
/// ends the moment the walker thread answers; the deadline only turns a
/// missing hop into a failure instead of a hang.
#[test]
fn tick_forwards_the_file_picker_flash_to_the_status_bar() {
    let tmp = TempDir::new().unwrap();
    let mut app = test_app();
    app.file_picker
        .open(&tmp.path().join(MISSING_DIR).to_string_lossy());

    let deadline = Instant::now() + WALK_TIMEOUT;
    while app.status_bar.flash_text().is_none() {
        assert!(Instant::now() < deadline, "the picker never flashed");
        let _ = app.tick();
        std::thread::yield_now();
    }

    assert_eq!(app.status_bar.flash_text(), Some(UNREADABLE_DIR_MSG));
    assert!(!app.file_picker.is_open());
}

/// A waiting tool draws a spinner, which changes once per `SPINNER_FRAME`.
/// Claiming `SMOOTH` here paints five identical frames for every visible one,
/// for as long as the tool runs.
#[test]
fn waiting_tool_animates_at_the_spinner_rate() {
    let mut app = app_without_splash();
    app.update(agent_msg(tool_start("t1", "bash")));

    assert_eq!(app.cadence(), Cadence::SPINNER);
}

/// The bar spins for a whole streaming turn, again while a restore is in
/// flight, and once more for a retry countdown. The old `is_animating` only
/// knew about the restore, so the other two froze mid turn.
#[test_case(Status::Streaming, false, false => Cadence::SPINNER ; "streaming_turn")]
#[test_case(Status::Idle, true, false => Cadence::SPINNER ; "restoring_session")]
#[test_case(Status::Idle, false, true => Cadence::SPINNER ; "retry_countdown")]
#[test_case(Status::Idle, false, false => Cadence::IDLE ; "nothing_in_flight")]
fn status_bar_motion_reaches_app_cadence(
    status: Status,
    restoring: bool,
    retrying: bool,
) -> Cadence {
    let mut app = app_without_splash();
    app.status = status;
    app.restoring.store(restoring, Ordering::Relaxed);
    if retrying {
        app.retry_info = Some(RetryInfo {
            attempt: 1,
            message: RETRY_MESSAGE.into(),
            deadline: Instant::now() + RETRY_DELAY,
        });
    }
    app.cadence()
}

/// `App::cadence` asks `overlays()` as a group, so a moving overlay only
/// reaches the loop through that fold.
#[test]
fn open_overlay_motion_reaches_app_cadence() {
    let mut app = app_without_splash();
    assert_eq!(app.cadence(), Cadence::IDLE);

    let (event_tx, _event_rx) = unbounded_channel::<maki_lua::WinEvent>();
    let (_cmd_tx, cmd_rx) = unbounded_channel::<maki_lua::WinCommand>();
    app.float_mgr.open(
        Arc::new(maki_agent::SharedBuf::new()),
        maki_lua::FloatConfig::default(),
        true,
        event_tx,
        cmd_rx,
    );
    assert_eq!(
        app.cadence(),
        Cadence::SPINNER,
        "an open float's spinners only turn if the app keeps painting"
    );

    app.close_all_overlays();
    assert_eq!(app.cadence(), Cadence::IDLE);
}

#[test]
fn edge_scroll_makes_app_animating() {
    let mut app = app_without_splash();
    assert_eq!(app.cadence(), Cadence::IDLE);
    let zone = Rect::new(0, 2, 80, 20);
    set_zone(&mut app, SelectionZone::Messages, zone);
    app.active_chat().scroll_to_top();
    app.update(mouse_event(MouseEventKind::Down(MouseButton::Left), 10, 10));
    app.update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 10, 1));
    assert_eq!(
        app.cadence(),
        Cadence::SMOOTH,
        "an edge-scrolling drag advances on a timer, with no events to wake us"
    );
}

#[test]
fn empty_click_clears_selection() {
    let mut app = test_app();
    set_zone(&mut app, SelectionZone::Messages, Rect::new(0, 0, 80, 20));

    app.update(mouse_event(MouseEventKind::Down(MouseButton::Left), 5, 5));
    app.update(mouse_event(MouseEventKind::Up(MouseButton::Left), 5, 5));
    assert!(app.selection_state.is_none());
}

fn make_pending_copy(app: &mut App) {
    set_zone(app, SelectionZone::Messages, Rect::new(0, 0, 80, 20));
    app.update(mouse_event(MouseEventKind::Down(MouseButton::Left), 5, 5));
    app.update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 10, 10));
    app.update(mouse_event(MouseEventKind::Up(MouseButton::Left), 10, 10));
}

const DRAG_ROW: u16 = 5;
const DRAG_COL: u16 = 5;
const SCROLL_LINES: i32 = 3;
const DRAG_ZONE_AREA: Rect = Rect {
    x: 0,
    y: 0,
    width: 80,
    height: 10,
};
const OTHER_ZONE_AREA: Rect = Rect {
    x: 0,
    y: DRAG_ZONE_AREA.height,
    width: 80,
    height: 10,
};

fn send_key(app: &mut App) {
    app.update(Msg::Key(key(KeyCode::Char('a'))));
}

fn send_scroll_outside_drag_zone(app: &mut App) {
    app.update(Msg::Scroll {
        column: DRAG_COL,
        row: OTHER_ZONE_AREA.y + 1,
        delta: SCROLL_LINES,
    });
}

#[test_case(send_key as fn(&mut App) ; "key")]
#[test_case(send_scroll_outside_drag_zone as fn(&mut App) ; "scroll_outside_drag_zone")]
fn interrupt_clears_dragging_but_preserves_pending_copy(interrupt: fn(&mut App)) {
    let mut app = test_app();
    set_zone(&mut app, SelectionZone::Messages, DRAG_ZONE_AREA);
    set_zone(&mut app, SelectionZone::Input, OTHER_ZONE_AREA);
    app.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        DRAG_COL,
        DRAG_ROW,
    ));
    interrupt(&mut app);
    assert!(app.selection_state.is_none(), "clears dragging");

    make_pending_copy(&mut app);
    interrupt(&mut app);
    assert!(
        app.selection_state.as_ref().unwrap().is_pending_copy(),
        "preserves pending copy"
    );
}

#[test]
fn scroll_preserves_dragging_and_updates_cursor() {
    let area = Rect::new(0, 0, 80, 20);
    let mut app = app_with_transcript(area);

    let bottom = app.active_chat().scroll_pos();
    assert!(
        bottom > ScrollPos::default(),
        "the transcript must overflow the viewport for this to prove anything"
    );

    app.update(Msg::Scroll {
        column: DRAG_COL,
        row: DRAG_ROW,
        delta: SCROLL_LINES,
    });
    let scroll_before = app.active_chat().scroll_pos();
    assert!(
        scroll_before < bottom,
        "scroll up should move the viewport away from the bottom"
    );
    let anchor_before = app.doc_pos(SelectionZone::Messages, area, DRAG_ROW, DRAG_COL);

    app.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        DRAG_COL,
        DRAG_ROW,
    ));

    app.update(Msg::Scroll {
        column: DRAG_COL,
        row: DRAG_ROW,
        delta: -SCROLL_LINES,
    });

    assert!(
        matches!(
            app.selection_state.as_ref().unwrap(),
            SelectionState::Dragging { .. }
        ),
        "scroll keeps dragging"
    );

    let (start, end) = app.selection_state.as_ref().unwrap().sel().normalized();
    assert_eq!(start, anchor_before, "anchor keeps its document position");
    let chat = &app.chats[app.active_chat];
    assert_eq!(
        chat.project_row(start),
        RowPos::At(DRAG_ROW - SCROLL_LINES as u16),
        "the anchor rides up by the scrolled lines"
    );
    assert_eq!(
        chat.project_row(end),
        RowPos::At(DRAG_ROW),
        "the cursor stays under the pointer"
    );
    assert_eq!(start.col, DRAG_COL, "anchor column is unchanged");
    assert_eq!(end.col, DRAG_COL, "cursor column is unchanged");
}

#[test]
fn new_mouse_down_replaces_pending_copy_with_dragging() {
    let mut app = test_app();
    make_pending_copy(&mut app);

    app.update(mouse_event(MouseEventKind::Down(MouseButton::Left), 15, 15));
    assert!(matches!(
        app.selection_state.as_ref().unwrap(),
        SelectionState::Dragging { .. }
    ));
}

#[test]
fn pending_copy_ignores_drag_and_tick() {
    let mut app = test_app();
    make_pending_copy(&mut app);

    app.update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 50, 50));
    assert!(app.selection_state.as_ref().unwrap().is_pending_copy());

    let _ = app.tick_edge_scroll();
    assert!(app.selection_state.as_ref().unwrap().is_pending_copy());
}

#[test]
fn pending_copy_not_animating() {
    let mut app = app_without_splash();
    make_pending_copy(&mut app);
    assert_eq!(app.cadence(), Cadence::IDLE);
}

#[test]
fn edge_scroll_direction_switches_on_drag_reversal() {
    let mut app = test_app();
    let zone = Rect::new(0, 5, 80, 10);
    set_zone(&mut app, SelectionZone::Messages, zone);
    app.active_chat().scroll_to_top();

    app.update(mouse_event(MouseEventKind::Down(MouseButton::Left), 10, 8));
    app.update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 10, 4));

    if let Some(SelectionState::Dragging { edge_scroll, .. }) = &app.selection_state {
        assert!(
            edge_scroll.as_ref().unwrap().dir > 0,
            "scrolling up (positive dir)"
        );
    } else {
        panic!("expected Dragging");
    }

    app.update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 10, 16));
    if let Some(SelectionState::Dragging { edge_scroll, .. }) = &app.selection_state {
        assert!(
            edge_scroll.as_ref().unwrap().dir < 0,
            "scrolling down after reversal"
        );
    } else {
        panic!("expected Dragging");
    }
}

#[test]
fn drag_back_into_area_clears_edge_scroll() {
    let mut app = test_app();
    let zone = Rect::new(0, 5, 80, 10);
    set_zone(&mut app, SelectionZone::Messages, zone);
    app.active_chat().scroll_to_top();

    app.update(mouse_event(MouseEventKind::Down(MouseButton::Left), 10, 8));
    app.update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 10, 4));
    assert!(app.selection_state.as_ref().unwrap().is_edge_scrolling());

    app.update(mouse_event(MouseEventKind::Drag(MouseButton::Left), 10, 10));
    assert!(
        !app.selection_state.as_ref().unwrap().is_edge_scrolling(),
        "dragging back into area must stop edge scroll"
    );
}

#[test]
fn mouse_down_outside_all_zones_ignored() {
    let mut app = test_app();
    set_zone(&mut app, SelectionZone::Messages, Rect::new(0, 0, 40, 10));

    app.update(mouse_event(MouseEventKind::Down(MouseButton::Left), 50, 15));
    assert!(
        app.selection_state.is_none(),
        "click outside zones must not create selection"
    );
}

#[test_case(true  ; "non_empty")]
#[test_case(false ; "empty")]
fn queue_command_sets_focus(has_queue: bool) {
    let mut app = if has_queue {
        app_with_queued_message()
    } else {
        test_app()
    };
    app.execute_command(cmd("/queue"), 0);
    assert_eq!(app.queue.focus(&app.view).is_some(), has_queue);
}

#[test]
fn queue_boundary_clamps() {
    let mut app = app_with_queued_message();
    app.queue_and_notify(queued_msg("second"));
    app.queue.set_focus_at(0, &app.view);
    app.update(Msg::Key(key(KeyCode::Up)));
    assert_eq!(app.queue.focus(&app.view), Some(0), "up at top clamps");
    app.queue.set_focus_at(1, &app.view);
    app.update(Msg::Key(key(KeyCode::Down)));
    assert_eq!(app.queue.focus(&app.view), Some(1), "down at bottom clamps");
}

#[test]
fn queue_enter_removes_selected() {
    let mut app = app_with_queued_message();
    app.queue_and_notify(queued_msg("second"));
    app.queue.set_focus_at(0, &app.view);

    app.update(Msg::Key(key(KeyCode::Enter)));
    assert_eq!(app.queue.len(), 1);
    assert_eq!(app.queue.panel_entries(&app.view)[0].text, "second");
    assert_eq!(app.queue.focus(&app.view), Some(0));
}

#[test]
fn queue_enter_deletes_last_unfocuses() {
    let mut app = app_with_queued_message();
    app.queue.set_focus_at(0, &app.view);

    app.update(Msg::Key(key(KeyCode::Enter)));
    assert!(app.queue.is_empty());
    assert!(app.queue.focus(&app.view).is_none());
}

#[test]
fn queue_esc_unfocuses_without_removing() {
    let mut app = app_with_queued_message();
    app.queue.set_focus_at(0, &app.view);

    app.update(Msg::Key(key(KeyCode::Esc)));
    assert!(app.queue.focus(&app.view).is_none());
    assert_eq!(app.queue.len(), 1);
}

#[test]
fn ctrl_q_pops_front() {
    let mut app = app_with_queued_message();
    app.queue_and_notify(queued_msg("second"));
    app.update(Msg::Key(kb::POP_QUEUE.to_key_event()));
    assert_eq!(app.queue.len(), 1);
    assert_eq!(app.queue.panel_entries(&app.view)[0].text, "second");
    assert!(
        app.queue.focus(&app.view).is_none(),
        "unfocused stays unfocused"
    );

    app.queue_and_notify(queued_msg("third"));
    app.queue.set_focus_at(1, &app.view);
    app.update(Msg::Key(kb::POP_QUEUE.to_key_event()));
    assert_eq!(
        app.queue.focus(&app.view),
        Some(0),
        "focus adjusted when item removed"
    );
}

#[test_case(cancel_app as fn(&mut App) ; "cancel")]
#[test_case(error_app as fn(&mut App)  ; "error")]
fn clears_queue_focus_on_terminate(terminate: fn(&mut App)) {
    let mut app = app_with_queued_message();
    app.queue.set_focus_at(0, &app.view);
    terminate(&mut app);
    assert!(app.queue.focus(&app.view).is_none());
}

#[test]
fn stale_events_ignored_after_run_id_increment() {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;

    cancel_app(&mut app);
    let current_run = app.run_id;
    let actions = type_and_submit(&mut app, "new prompt");
    assert!(matches!(&actions[0], Action::SendMessage(i) if i.message == "new prompt"));
    let active_run = app.run_id;

    app.update(agent_msg_with_run_id(
        AgentEvent::TextDelta {
            text: "stale text".into(),
        },
        current_run,
    ));
    assert_eq!(app.chats[0].last_message_text(), "new prompt");

    app.update(agent_msg_with_run_id(
        AgentEvent::TextDelta {
            text: "new text".into(),
        },
        active_run,
    ));
    app.chats[0].flush();
    assert_eq!(app.chats[0].last_message_text(), "new text");
}

#[test]
fn stale_done_does_not_drain_queue() {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;

    cancel_app(&mut app);
    app.queue_and_notify(queued_msg("next"));

    app.update(agent_msg_with_run_id(done(), 1));
    assert_eq!(app.queue.len(), 1);
    assert_eq!(app.status, Status::Idle);
}

#[test]
fn mouse_down_in_input_creates_input_zone_selection() {
    let mut app = test_app();
    let input = Rect::new(0, 15, 80, 5);
    set_zone(&mut app, SelectionZone::Messages, Rect::new(0, 0, 80, 15));
    set_zone(&mut app, SelectionZone::Input, input);

    app.update(mouse_event(MouseEventKind::Down(MouseButton::Left), 10, 16));
    let state = app.selection_state.as_ref().unwrap();
    assert_eq!(state.sel().zone, SelectionZone::Input);
    assert_eq!(state.sel().area, input);
}

#[test]
fn a_subagents_chat_gets_its_opts() {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;
    let opts = RequestOptions {
        thinking: ThinkingConfig::Effort(Effort::High),
        fast: true,
        ..Default::default()
    };
    let mut info = subagent_info(TASK_ID, "research");
    info.opts = Some(opts);

    app.update(Msg::Agent(Box::new(Envelope {
        event: AgentEvent::TextDelta { text: "hi".into() },
        subagent: Some(info),
        run_id: 1,
    })));

    assert_eq!(app.chats[1].opts, Some(opts));
}

/// The parent's own model too, which the row once left out.
#[test]
fn a_task_row_and_its_tab_name_the_model() {
    let mut app = test_app();
    let model = app.state.model.spec();
    app.status = Status::Streaming;
    app.run_id = 1;
    app.update(agent_msg(tool_start(TASK_ID, "task")));

    app.update(subagent_msg_with_model(
        AgentEvent::TextDelta { text: "hi".into() },
        TASK_ID,
        "research",
        &model,
    ));

    assert_eq!(app.chats.len(), 2);
    assert_eq!(app.chats[1].model_id.as_deref(), Some(model.as_str()));
    assert_eq!(app.chats[0].tool_annotation(TASK_ID), Some(model.as_str()));
}

/// The session file has it beside the call, for a tab that opens the session and for one
/// that draws its chat anew.
#[test_case(App::restore_display ; "opened")]
#[test_case(App::redraw ; "drawn_anew")]
fn a_stored_task_row_names_the_model(draw: fn(&mut App)) {
    let mut app = test_app();
    let messages = vec![tool_use_msg(TASK_ID), tool_result_msg(TASK_ID, "found it")];
    let told = messages.iter().enumerate();
    let told = told.map(|(at, message)| CommittedMessage {
        id: MessageId(at.to_string()),
        message: message.clone().into(),
    });
    app.view.root.transcript = told.collect();
    let task = StoredSubagent {
        model: Some(TEST_MODEL_SPEC.into()),
        ..stored_task(TASK_ID, None, None)
    };
    let session = app.state.session_mut();
    session.replace_messages(messages);
    session.set_subagents(vec![task]);

    draw(&mut app);

    let expected = format!("{TEST_MODEL_SPEC} · 1 line");
    assert_eq!(app.chats[0].tool_annotation(TASK_ID), Some(&*expected));
}

#[test]
fn help_toggles_modal() {
    let mut app = test_app();
    assert!(!app.help_modal.is_open());
    app.update(Msg::Key(kb::HELP.to_key_event()));
    assert!(app.help_modal.is_open());
    app.execute_command(cmd("/help"), 0);
    assert!(!app.help_modal.is_open());
}

#[test]
fn help_modal_consumes_keys_and_esc_closes() {
    let mut app = test_app();
    app.update(Msg::Key(kb::HELP.to_key_event()));

    app.update(Msg::Key(key(KeyCode::Char('h'))));
    app.update(Msg::Key(key(KeyCode::Char('i'))));
    assert_eq!(app.input_box.buffer.value(), "");

    app.update(Msg::Key(key(KeyCode::Esc)));
    assert!(!app.help_modal.is_open());
}

#[test]
fn submit_exit_quits() {
    let mut app = test_app();
    let actions = app.handle_submit(Submission {
        text: "exit".into(),
        images: vec![],
    });
    assert_eq!(app.exit_request, ExitRequest::Success);
    assert!(matches!(actions.as_slice(), [Action::ManualExit]));
}

#[test]
fn a_tab_stays_blank_until_the_user_touches_it() {
    let mut app = test_app();
    app.checkpoint();
    assert!(app.is_blank());

    app.update(Msg::Key(key(KeyCode::Char('x'))));
    app.checkpoint();
    assert!(!app.is_blank());

    app.update(Msg::Key(key(KeyCode::Backspace)));
    app.checkpoint();
    assert!(app.state.session.meta.input_draft.is_none());
    assert!(app.is_blank());

    app.update(Msg::Key(key(KeyCode::Tab)));
    app.checkpoint();
    assert_eq!(app.state.session.meta.mode, Some(StoredMode::Plan));
    assert!(!app.is_blank());

    let mut queued = app_with_queued_message();
    queued.checkpoint();
    let session = &queued.state.session;
    assert!(session.messages().is_empty());
    assert!(session.meta.input_draft.is_none());
    assert_eq!(session.meta.mode, Some(StoredMode::Build));
    assert_eq!(session.meta.queued_messages, vec!["queued".to_string()]);
    assert!(!queued.is_blank());

    let mut chatted = test_app();
    chatted
        .state
        .session_mut()
        .push_message(Message::user("hello".into()));
    assert!(!chatted.is_blank());

    let mut shelled = test_app();
    shelled.checkpoint();
    assert!(shelled.is_blank());
    type_and_submit(&mut shelled, SHELL_LINE);
    assert!(!shelled.is_blank());

    let mut ran = test_app();
    start_shell(&mut ran);
    assert!(!ran.is_blank());
    end_shell(&mut ran);
    assert!(!ran.is_blank());
}

const SHELL_ID: &str = "shell-key";

fn tell_shell(app: &mut App, update: ShellUpdate) {
    let id = ShellId(SHELL_ID.into());
    app.follow(told_alone(SessionEvent::Shell { id, update }), |_| {});
}

fn start_shell(app: &mut App) {
    let started = ShellUpdate::Started {
        command: "true".into(),
        hide_from_model: false,
        after: None,
    };
    tell_shell(app, started);
}

fn end_shell(app: &mut App) {
    let end = ShellEnd {
        status: WireToolStatus::Done,
        message: None,
    };
    tell_shell(app, ShellUpdate::Ended(end));
}

#[test]
fn a_shell_line_stays_with_its_session() {
    let mut app = test_app();
    start_shell(&mut app);
    type_and_submit(&mut app, SHELL_LINE);

    app.reset_session();
    app.redraw();

    assert_eq!(app.chats[0].message_count(), 0);
    assert!(app.is_blank());
}

#[test]
fn checkpoint_persists_observations_without_using_them_as_title() {
    let mut app = test_app();
    let initial_title = app.state.session.title.clone();
    let _history = attach_live_history(
        &mut app,
        vec![
            Message::observation("build failed".into()),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "I will fix it".into(),
                }],
                ..Default::default()
            },
        ],
    );

    app.checkpoint();

    assert_eq!(app.state.session.messages().len(), 2);
    assert!(app.state.session.messages()[0].is_observation());
    assert_eq!(app.state.session.title, initial_title);
}

fn drain_writer(app: App, writer: Arc<StorageWriter>) {
    drop(app);
    let writer = Arc::try_unwrap(writer)
        .ok()
        .expect("app must hold the only other writer reference");
    let unsaved = runtime().block_on(writer.shutdown(WRITER_DRAIN_TIMEOUT));
    assert!(unsaved.is_empty(), "{ALL_LANDED}");
}

#[test]
fn reload_persists_session_with_content_to_disk() {
    let (_tmp, dir, writer, mut app) = tempdir_app();
    app.state
        .session_mut()
        .push_message(Message::user("hello".into()));
    let actions = app.execute_command(cmd("/reload"), 0);
    assert_eq!(app.exit_request, ExitRequest::Reload);
    assert!(matches!(actions.as_slice(), [Action::ManualExit]));
    app.checkpoint();
    let id = app.state.session.id;
    drain_writer(app, writer);

    assert_eq!(AppSession::load(id, &dir).unwrap().messages().len(), 1);
}

#[test]
fn reload_leaves_empty_session_unpersisted_on_disk() {
    let (tmp, _dir, writer, mut app) = tempdir_app();
    app.execute_command(cmd("/reload"), 0);
    drain_writer(app, writer);

    let storage = StateDir::from_path(tmp.path().to_path_buf());
    assert!(AppSession::list_all(&storage).unwrap().is_empty());
}

#[test]
fn restore_resumed_session_flushes_queued_messages_and_round_trips() {
    let mut app = test_app();
    app.state.session_mut().meta.queued_messages = vec!["q1".into(), "q2".into()];

    app.restore_resumed_session();
    assert_eq!(app.queue.text_messages(), ["q1", "q2"]);

    app.checkpoint();
    assert_eq!(app.state.session.meta.queued_messages, ["q1", "q2"]);
}

/// A process start sends nothing by itself, Enter does. A queued image without
/// text is stored empty and leaves no gap behind.
#[test_case(None,          &["q1", "q2"], "q1\n\nq2"           ; "several_prompts")]
#[test_case(Some("draft"), &["q1"],       "draft\n\nq1"        ; "after_the_draft")]
#[test_case(None,          &["", "q1"],   "q1"                 ; "an_image_without_text")]
fn a_process_start_holds_queued_prompts(draft: Option<&str>, queued: &[&str], expected: &str) {
    let mut session = AppSession::new(TEST_MODEL_SPEC, TEST_CWD);
    session.push_message(Message::user(RESUMED_PROMPT.into()));
    session.meta.input_draft = draft.map(Into::into);
    session.meta.queued_messages = queued.iter().map(ToString::to_string).collect();
    let mut tab = tmp_tab(session);

    tab.hold_queued_prompts();
    let mut app = spawned_app(tab, test_permissions(false));
    app.restore_resumed_session();

    assert!(app.queue.is_empty());
    assert_eq!(app.input_box.buffer.value(), format!("{expected}\n\n"));
    let actions = app.update(Msg::Key(key(KeyCode::Enter)));
    let [Action::SendMessage(input)] = actions.as_slice() else {
        panic!("Enter sends the held prompts");
    };
    assert_eq!(input.message, expected);
}

/// A plugin may have queued the prompt, so Enter must not run it as the user's
/// shell line, and it must not clear what is known about the draft.
#[test_case(None,                         SHELL_LINE => Some(StoredWriters::Agent)   ; "a_shell_line")]
#[test_case(None,                         PLAIN_LINE => None                         ; "a_message")]
#[test_case(Some(StoredWriters::Unknown), PLAIN_LINE => Some(StoredWriters::Unknown) ; "a_draft_a_plugin_wrote")]
fn held_prompts_keep_their_writers(
    draft: Option<StoredWriters>,
    queued: &str,
) -> Option<StoredWriters> {
    let mut session = AppSession::new(TEST_MODEL_SPEC, TEST_CWD);
    session.meta.input_draft = draft.map(|_| TYPED_DRAFT.into());
    session.meta.input_draft_writers = draft;
    session.meta.queued_messages = vec![queued.into()];
    let mut tab = tmp_tab(session);
    tab.hold_queued_prompts();
    tab.session.meta.input_draft_writers
}

/// The host marks what it restores, and only the input knows what Enter does.
#[test_case(SHELL_LINE ; "a_shell_line")]
#[test_case(MCP_PROMPT_TURN ; "a_command")]
#[test_case(EXIT_WORD ; "exit")]
#[test_case(" exit\n" ; "exit_between_blanks")]
#[test_case(PLAIN_LINE ; "a_message")]
fn the_host_knows_what_enter_runs(text: &str) {
    assert_eq!(runs_on_enter(text), turn_writers(text).is_some());
}

const LOST_ID: &str = "toolu_lost";
const HOSTS_RUN: &str = "run-of-the-host";
const STORED_RECEIPT_ID: &str = "toolu_stored";
const RECEIPTS_KEPT: &str = "a checkpoint must never erase receipts it cannot read";

/// What the agent hands the app, see `TabSession::apply_to_app`.
fn hold_mailbox(app: &mut App) -> SessionMailbox {
    let mailbox = SessionMailbox::register(app.state.session.id);
    app.mailbox = Some(mailbox.clone());
    mailbox
}

/// The app holds its agent's mailbox, so a receipt outlives every other
/// clone of it. Before any agent hands one over, the stored receipts stay.
#[test_case(true, &[LOST_ID, STORED_RECEIPT_ID] ; "held_mailbox_outlives_its_other_clones")]
#[test_case(false, &[STORED_RECEIPT_ID] ; "no_mailbox_keeps_the_stored_receipts")]
fn checkpoint_keeps_pending_background(held: bool, expected: &[&str]) {
    let mut app = test_app();
    app.state.session_mut().meta.pending_background = vec![STORED_RECEIPT_ID.into()];
    if held {
        hold_mailbox(&mut app).track(LOST_ID);
    }

    app.checkpoint();
    assert_eq!(
        app.state.session.meta.pending_background, expected,
        "{RECEIPTS_KEPT}"
    );
}

const BATCH_CALL: &str = "batch-call";
const NESTED_TASK: &str = "session-nested";
const NESTED_TOOL: &str = "nested-tool";

/// While it runs its output is stored, but not yet the transcript naming it.
fn run_nested_task(app: &mut App, finished: bool) {
    let nested = |event| {
        Msg::Agent(Box::new(Envelope {
            event,
            subagent: Some(SubagentInfo {
                parent_call: Some(BATCH_CALL.into()),
                ..subagent_info(NESTED_TASK, RESEARCH_NAME)
            }),
            run_id: 1,
        }))
    };
    app.status = Status::Streaming;
    app.run_id = 1;
    app.update(nested(tool_start(NESTED_TOOL, "read")));
    app.state.session_mut().insert_tool_output(
        NESTED_TOOL.into(),
        Arc::new(ToolOutput::Plain("out".into())),
    );
    if finished {
        app.update(nested(AgentEvent::SubagentHistory {
            tool_use_id: NESTED_TASK.into(),
            messages: vec![tool_use_msg(NESTED_TOOL)],
        }));
        app.update(nested(AgentEvent::StreamClosed));
    }
}

fn adopt_history(app: &mut App, messages: Vec<Message>) {
    app.shared_history = Some(Arc::new(ArcSwap::from_pointee(HistorySnapshot::new(
        messages,
    ))));
    app.checkpoint();
}

#[test_case(true, false, false ; "a_finished_task_goes_with_its_batch")]
#[test_case(true, true, true ; "a_finished_task_stays_with_its_batch")]
#[test_case(false, false, true ; "a_running_task_outlives_its_batch")]
fn compaction_keeps_nested_task_state_only_while_owned(
    finished: bool,
    keeps_batch: bool,
    kept: bool,
) {
    let mut app = test_app();
    adopt_history(
        &mut app,
        vec![Message::user(String::new()), tool_use_msg(BATCH_CALL)],
    );
    run_nested_task(&mut app, finished);

    let mut compacted = vec![Message::user("summary".into())];
    compacted.extend(keeps_batch.then(|| tool_use_msg(BATCH_CALL)));
    adopt_history(&mut app, compacted);

    let session = &app.state.session;
    assert_eq!(session.tool_outputs().contains_key(NESTED_TOOL), kept);
    assert_eq!(
        session.subagent_messages().contains_key(NESTED_TASK),
        kept && finished
    );
}

/// The tab holds the owner, so a reload that loses it lets the next compaction
/// take a task its `batch` still shows.
#[test]
fn a_reloaded_nested_task_still_knows_its_batch() {
    let mut app = test_app();
    adopt_history(&mut app, vec![tool_use_msg(BATCH_CALL)]);
    run_nested_task(&mut app, true);
    app.checkpoint();

    app.reset_ui_chrome();
    assert!(app.chat_of_task(NESTED_TASK).is_err());
    app.restore_display();
    app.checkpoint();

    let row = &app.state.session.subagents()[0];
    assert_eq!(row.tool_use_id, NESTED_TASK);
    assert_eq!(row.parent_call.as_deref(), Some(BATCH_CALL));
}

#[test_case(2, true ; "keeping_the_batch_keeps_it")]
#[test_case(0, false ; "dropping_the_batch_drops_it")]
fn rewind_takes_a_nested_task_only_with_its_batch(turn_index: usize, kept: bool) {
    let mut app = test_app();
    let messages = vec![
        Message::user("first prompt".into()),
        tool_use_msg(BATCH_CALL),
        Message::user("second prompt".into()),
    ];
    adopt_history(&mut app, messages);
    run_nested_task(&mut app, true);
    app.checkpoint();

    rewind_confirmed(&mut app, entry_at(turn_index));

    let session = &app.state.session;
    assert_eq!(session.subagent_messages().contains_key(NESTED_TASK), kept);
    assert_eq!(session.tool_outputs().contains_key(NESTED_TOOL), kept);
    assert_eq!(app.chat_of_task(NESTED_TASK).is_ok(), kept);
}

/// Its stored transcript used to survive as a plugin's, and brought the tab
/// back.
#[test]
fn rewind_forgets_a_moved_subagent_with_its_receipt() {
    let mut app = build_rewind_app();
    move_receipt_turn_call(&mut app, true);
    app.state
        .session_mut()
        .set_subagent_messages(RECEIPT_TURN_ID.into(), vec![], |_: &Message| Vec::new());

    rewind_confirmed(&mut app, entry_at(0));

    assert!(app.state.session.subagent_messages().is_empty());
    assert!(app.chat_of_task(RECEIPT_TURN_ID).is_err());
}

/// A summary names none of the calls it took, so a rewind that keeps it keeps
/// their tasks, and one to nothing leaves nobody who knows of them. A session a
/// plugin runs beside the chat stays.
#[test_case(1, true ; "to_the_summary")]
#[test_case(0, false ; "to_nothing")]
fn a_rewind_takes_a_summarized_call_only_with_its_summary(turn_index: usize, kept: bool) {
    let mut app = build_rewind_app();
    let mailbox = hold_mailbox(&mut app);
    move_receipt_turn_call(&mut app, true);
    mailbox.track(RECEIPT_TURN_ID);
    open_plugin_task(&mut app, MONITOR_ID, MONITOR_PLUGIN);
    let summary = ["summary", "second prompt"].map(|text| Message::user(text.into()));
    adopt_history(&mut app, summary.to_vec());

    app.rewind_to(entry_at(turn_index));
    app.host_cuts(SMALL_HISTORY);
    // A prompt typed behind the rewind ran before the tab heard of the cut.
    mailbox.track(CUT_TURN_ID);
    let actions = app.rewound(SMALL_HISTORY);

    let stops = |action: &Action| matches!(action, Action::CancelPluginTask { .. });
    assert_eq!(actions.iter().any(stops), !kept);
    assert_eq!(app.chat_of_task(RECEIPT_TURN_ID).is_ok(), kept);
    assert!(app.chat_of_task(MONITOR_ID).is_ok());
    let mut unsettled = mailbox.unsettled();
    assert_eq!(unsettled.pop().as_deref(), Some(CUT_TURN_ID));
    assert_eq!(unsettled.is_empty(), !kept);
    app.checkpoint();
    let mut stored = app.state.session.subagents().iter();
    let is_stored = stored.any(|task| task.tool_use_id == RECEIPT_TURN_ID);
    assert_eq!(is_stored, kept);
}

/// The first Enter names the tasks a rewind stops. The question a compaction puts
/// ahead of its summary is a turn like any other, and nothing is left before it.
#[test]
fn a_rewind_asks_before_it_stops_a_summarized_call() {
    let mut app = build_rewind_app();
    move_receipt_turn_call(&mut app, true);
    open_plugin_task(&mut app, MONITOR_ID, MONITOR_PLUGIN);
    let summary = ["question", "second prompt"].map(|text| Message::user(text.into()));
    adopt_history(&mut app, summary.to_vec());

    app.open_rewind_picker();
    let rewinds = |app: &mut App| {
        let actions = app.update(Msg::Key(key(KeyCode::Enter)));
        actions.iter().any(|it| matches!(it, Action::Rewind(_)))
    };
    app.update(Msg::Key(key(KeyCode::Down)));
    assert!(!rewinds(&mut app));
    assert!(rewinds(&mut app));
}

/// What the tab hears of a call made after it asked for the rewind.
#[derive(Clone, Copy, PartialEq)]
enum CutHeard {
    Told,
    /// A rebuilt catch-up came in place of the cut.
    InAGap,
}

/// The tab's copy of the session ends where it asked, and by the time it hears of
/// the cut its host has nothing older than that. Only the fold names the call.
#[test_case(CutHeard::Told ; "told")]
#[test_case(CutHeard::InAGap ; "in_a_gap")]
fn a_rewind_takes_a_call_made_since_it_was_asked_for(cut: CutHeard) {
    let mut app = test_app();
    let named = |id: &str, message: Message| CommittedMessage {
        id: MessageId(id.into()),
        message: Message {
            message_id: Some(id.into()),
            ..message
        }
        .into(),
    };
    let prompt = |id: &str| named(id, Message::user(id.into()));
    let kept = [FIRST_PROMPT_ID, SECOND_PROMPT_ID].map(prompt);
    let session = app.state.session_mut();
    let stored = kept.iter().map(|told| Message::clone(&told.message));
    session.replace_messages(stored.collect());
    let tell = |app: &mut App, event| app.follow(told_alone(event), |_| {});
    let reset =
        |messages: &[CommittedMessage], keep_through: Option<&str>| SessionEvent::HistoryReset {
            keep_through: keep_through.map(|id| MessageId(id.into())),
            messages: messages.to_vec(),
        };
    tell(&mut app, reset(&kept, None));

    app.rewind_to(entry_at(1));
    let key = CommandKey(REWIND_KEY.into());
    app.pending_rewind.as_mut().unwrap().key = Some(key.clone());
    let call = named(CUT_TURN_ID, tool_use_msg(CUT_TURN_ID));
    tell(&mut app, SessionEvent::MessageCommitted(call));
    app.run_id = 1;
    for event in [tool_start(CUT_TURN_ID, SLOW_TOOL), moved_done(CUT_TURN_ID)] {
        app.update(agent_msg(event));
    }
    assert!(app.chat_of_task(CUT_TURN_ID).is_ok());
    match cut {
        CutHeard::Told => {
            tell(&mut app, reset(&[], Some(FIRST_PROMPT_ID)));
            app.rewound(SMALL_HISTORY);
        }
        CutHeard::InAGap => {
            let mut view = Box::<SessionView>::default();
            let left = told_alone(reset(&kept[..1], None)).event;
            view.apply(&left);
            app.resync(Resync {
                view,
                run: None,
                attached: false,
                missed_end: false,
                rewind_taken: Some(key),
            });
        }
    }

    assert!(app.pending_rewind.is_none());
    assert!(app.chat_of_task(CUT_TURN_ID).is_err());
}

/// The answer to a rewind the tab saw cut long ago got lost, and only then does the tab
/// hear of that. The one it asked for since goes on.
#[test]
fn a_lost_rewind_takes_no_later_one_with_it() {
    let mut app = test_app();
    let messages = [FIRST_PROMPT_ID, SECOND_PROMPT_ID].map(|id| Message::user(id.into()));
    app.state.session_mut().replace_messages(messages.into());
    app.rewind_to(entry_at(1));
    app.pending_rewind.as_mut().unwrap().key = Some(CommandKey(REWIND_KEY.into()));

    app.rewind_lost(&CommandKey(FIRST_PROMPT_ID.into()), String::new());
    assert!(app.pending_rewind.is_some());
    app.rewind_lost(&CommandKey(REWIND_KEY.into()), String::new());
    assert!(app.pending_rewind.is_none());
}

/// The host says which calls owe a result, and whether one is in that starts a run.
pub(crate) fn tell_background(app: &mut App, calls: &[&str], wakes: bool) {
    let owing = |call: &&str| BackgroundTask {
        call: ToolCallId((*call).into()),
        tool: SLOW_TOOL.into(),
        name: SLOW_TOOL.into(),
        status: WireToolStatus::Running,
        started_at: 0,
    };
    let tasks = calls.iter().map(owing).collect();
    let told = told_alone(SessionEvent::Background { tasks, wakes });
    app.follow(told, |_| {});
}

/// The host starts a run nobody sent.
fn host_starts(app: &mut App, cause: RunCause) {
    let run = RunId(HOSTS_RUN.into());
    app.follow(told_alone(SessionEvent::RunStarted { run, cause }), |_| {});
}

fn end_hosts_run(app: &mut App, outcome: RunOutcome) {
    let ended = SessionEvent::RunEnded {
        run: RunId(HOSTS_RUN.into()),
        outcome,
        spent: SessionTotals::default(),
    };
    app.follow(told_alone(ended), |_| {});
}

fn ran_well() -> RunOutcome {
    RunOutcome::Done {
        reason: WireDoneReason::EndTurn,
        num_turns: 1,
    }
}

fn ran_into_an_error() -> RunOutcome {
    RunOutcome::Error(Failure {
        message: AGENT_ERROR_MSG.into(),
        kind: FailureKind::Other,
    })
}

/// The host starts the run of a result.
fn wake(app: &mut App) {
    host_starts(app, RunCause::Wake);
}

fn end_woken_run(app: &mut App) {
    end_hosts_run(app, ran_well());
}

fn told_alone(event: SessionEvent) -> Told {
    let event = Sequenced {
        seq: Seq(0),
        origin: None,
        by: None,
        event,
    };
    Told { event, run: None }
}

fn entry_at(turn_index: usize) -> RewindEntry {
    RewindEntry {
        turn_index,
        prompt_preview: String::new(),
        prompt_text: String::new(),
    }
}

/// A rewind keeps the calls a task at work made, whose transcript is not stored
/// yet, as long as its own call stays.
#[test]
fn a_rewind_spares_a_moved_subagent_at_work() {
    let mut app = build_rewind_app();
    move_receipt_turn_call(&mut app, true);
    app.state.session_mut().insert_tool_output(
        NESTED_TOOL.into(),
        Arc::new(ToolOutput::Plain("out".into())),
    );
    app.update(subagent_msg(
        tool_start(NESTED_TOOL, "read"),
        RECEIPT_TURN_ID,
        Some(RESEARCH_NAME),
    ));

    rewind_confirmed(&mut app, rewind_to_second_turn());

    assert!(app.state.session.tool_outputs().contains_key(NESTED_TOOL));
}

/// A compaction takes the calls of a moved task out of the chat while it runs,
/// and the state of all it did must outlive that, until it ended.
#[test_case(true ; "a_subagent")]
#[test_case(false ; "a_plain_call")]
fn a_compaction_spares_a_moved_call_at_work(subagent: bool) {
    let mut app = build_rewind_app();
    move_receipt_turn_call(&mut app, subagent);
    let output = || Arc::new(ToolOutput::Plain("out".into()));
    let outputs = |app: &App| {
        let outputs = app.state.session.tool_outputs();
        [RECEIPT_TURN_ID, NESTED_TOOL].map(|id| outputs.contains_key(id))
    };
    let session = app.state.session_mut();
    session.insert_tool_output(RECEIPT_TURN_ID.into(), output());
    if subagent {
        session.insert_tool_output(NESTED_TOOL.into(), output());
        app.update(subagent_msg(
            tool_start(NESTED_TOOL, "read"),
            RECEIPT_TURN_ID,
            Some(RESEARCH_NAME),
        ));
    }

    adopt_history(&mut app, vec![Message::user("summary".into())]);
    assert_eq!(outputs(&app), [true, subagent]);

    end_moved_call(&mut app, RECEIPT_TURN_ID, TaskEnd::Finished, Some("done"));
    if subagent {
        app.update(subagent_msg(
            AgentEvent::StreamClosed,
            RECEIPT_TURN_ID,
            None,
        ));
    }
    adopt_history(&mut app, vec![Message::user("summary again".into())]);
    assert_eq!(outputs(&app), [false; 2]);
}

/// What a task leaves as it ends, off the turn it moved out of.
fn end_moved_task(app: &mut App) {
    let of_task = |event| subagent_msg(event, RECEIPT_TURN_ID, None);
    app.update(of_task(AgentEvent::ToolDone(Box::new(ToolDoneEvent {
        call: None,
        id: NESTED_TOOL.into(),
        tool: "read".into(),
        output: Arc::new(ToolOutput::Plain("out".into())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    }))));
    app.update(agent_msg(AgentEvent::SubagentHistory {
        tool_use_id: RECEIPT_TURN_ID.into(),
        messages: vec![tool_use_msg(NESTED_TOOL)],
    }));
    end_moved_call(app, RECEIPT_TURN_ID, TaskEnd::Finished, Some("done"));
    app.update(subagent_msg(
        AgentEvent::StreamClosed,
        RECEIPT_TURN_ID,
        None,
    ));
}

/// What a tab did about its rewind as it meets the summary.
#[derive(Clone, Copy, PartialEq)]
enum Asked {
    Nothing,
    Skipped,
    Confirmed,
}

/// The tab adopts a summary later than the agent wrote it: a frame can block for
/// long, and none comes in while a rewind is on its way. A task that ended
/// meanwhile was at work when the summary took its call.
#[test_case(Asked::Nothing ; "behind_a_blocked_frame")]
#[test_case(Asked::Skipped ; "behind_a_skipped_rewind")]
#[test_case(Asked::Confirmed ; "behind_a_confirmed_rewind")]
fn a_compaction_spares_what_ran_as_the_agent_wrote_it(asked: Asked) {
    let mut app = build_rewind_app();
    move_receipt_turn_call(&mut app, true);
    app.checkpoint();
    if asked != Asked::Nothing {
        app.rewind_to(rewind_to_second_turn());
    }

    let summary = |text: &str| vec![Message::user(text.into())];
    app.update(agent_msg(AgentEvent::HistoryReplaced {
        messages: summary("summary"),
    }));
    end_moved_task(&mut app);
    match asked {
        Asked::Nothing => {}
        Asked::Skipped => app.rewind_skipped(SKIPPED_REWIND.into()),
        Asked::Confirmed => {
            app.host_cuts(SMALL_HISTORY);
            app.rewound(SMALL_HISTORY);
        }
    }
    adopt_history(&mut app, summary("summary"));
    let session = &app.state.session;
    assert_eq!(session.messages().len(), 1);
    assert_eq!(whole_tasks(session), [RECEIPT_TURN_ID]);

    adopt_history(&mut app, summary("summary again"));
    assert!(app.state.session.subagent_messages().is_empty());
}

/// A task goes with the receipt a rewind drops, whatever a summary spared
/// before.
#[test]
fn a_rewind_takes_a_task_a_compaction_would_spare() {
    let mut app = build_rewind_app();
    move_receipt_turn_call(&mut app, true);
    app.rewind_to(entry_at(0));
    app.update(agent_msg(AgentEvent::HistoryReplaced {
        messages: vec![Message::user("summary".into())],
    }));
    end_moved_task(&mut app);

    app.host_cuts(0);
    app.rewound(0);
    adopt_history(&mut app, vec![Message::user("summary".into())]);

    let session = &app.state.session;
    assert!(session.subagent_messages().is_empty());
    assert!(session.tool_outputs().is_empty());
}

const DEEP_CALL: &str = "deep-call";
const DEEP_TASK: &str = "session-deep";
const DEEP_TOOL: &str = "deep-tool";
const MONITOR_TASK: &str = "session-monitor";
const OWNERLESS_TASK: &str = "session-of-an-older-build";

fn stored_task(id: &str, plugin: Option<&str>, parent_call: Option<&str>) -> StoredSubagent {
    StoredSubagent {
        tool_use_id: id.into(),
        name: RESEARCH_NAME.into(),
        model: None,
        thinking: None,
        fast: false,
        plugin: plugin.map(Arc::from),
        parent_call: parent_call.map(str::to_owned),
        cost: None,
        started_at: None,
        ended_at: None,
        error: None,
    }
}

fn store_task(session: &mut AppSession, task: StoredSubagent, call: &str) {
    let id = task.tool_use_id.clone();
    session.insert_tool_output(call.into(), Arc::new(ToolOutput::Plain("out".into())));
    session.set_subagent_messages(id, vec![tool_use_msg(call)], tool_use_ids);
    let mut tasks = session.subagents().to_vec();
    tasks.push(task);
    session.set_subagents(tasks);
}

/// The tasks of `session` that are there in full: listed, with their transcript
/// and the output of the call it names.
pub(crate) fn whole_tasks(session: &AppSession) -> Vec<&str> {
    let tasks = session.subagents().iter().map(|task| &*task.tool_use_id);
    tasks
        .filter(|id| {
            let transcript = session.subagent_messages().get(*id);
            transcript.is_some_and(|said| {
                let mut calls = said.iter().flat_map(tool_use_ids);
                calls.all(|call| session.tool_outputs().contains_key(&call))
            })
        })
        .collect()
}

/// What a session of an older build can hold beside its chat: a finished plugin
/// task, and a nested one from before its owner was stored.
pub(crate) fn store_work_beside(session: &mut AppSession) {
    let monitor = stored_task(MONITOR_TASK, Some(MONITOR_PLUGIN), None);
    store_task(session, monitor, "monitor-tool");
    let ownerless = stored_task(OWNERLESS_TASK, None, None);
    store_task(session, ownerless, "ownerless-tool");
}

pub(crate) const WORK_BESIDE: [&str; 2] = [MONITOR_TASK, OWNERLESS_TASK];

/// A task and the one it ran go with the `batch` above both, and what runs
/// beside the chat stays either way.
#[test_case(false, 4, true ; "a_rewind_behind_the_batch")]
#[test_case(false, 2, false ; "a_rewind_over_the_batch")]
#[test_case(true, 4, true ; "a_fork_behind_the_batch")]
#[test_case(true, 2, false ; "a_fork_over_the_batch")]
fn a_cut_takes_a_task_two_levels_deep_only_with_its_batch(
    forks: bool,
    turn_index: usize,
    kept: bool,
) {
    let mut app = test_app();
    let session = app.state.session_mut();
    session.replace_messages(vec![
        Message::user("first prompt".into()),
        Message {
            role: Role::Assistant,
            ..Message::user("reply".into())
        },
        Message::user("second prompt".into()),
        tool_use_msg(BATCH_CALL),
        Message::user("third prompt".into()),
    ]);
    store_work_beside(session);
    // Its plugin is stored too, as a host does for every subagent.
    let deep = stored_task(DEEP_TASK, Some(SLOW_TOOL), Some(DEEP_CALL));
    store_task(session, deep, DEEP_TOOL);
    let nested = stored_task(NESTED_TASK, Some(SLOW_TOOL), Some(BATCH_CALL));
    store_task(session, nested, DEEP_CALL);
    app.restore_display();

    let cut = match forks {
        true => {
            let actions = app.fork_to(entry_at(turn_index));
            let Ok([Action::OpenFork(open)]) = <[Action; 1]>::try_from(actions) else {
                panic!("a fork opens a session");
            };
            open.session
        }
        false => {
            rewind_confirmed(&mut app, entry_at(turn_index));
            AppSession::clone(&app.state.session)
        }
    };

    let mut whole = whole_tasks(&cut);
    whole.sort_unstable();
    let mut expected = WORK_BESIDE.to_vec();
    if kept {
        expected.extend([DEEP_TASK, NESTED_TASK]);
    }
    expected.sort_unstable();
    assert_eq!(whole, expected);
    assert_eq!(cut.tool_outputs().contains_key(DEEP_TOOL), kept);
}

/// Between a result settling and its run starting, the session must still look
/// busy, or the turn would notify just before the agent works again. Whatever
/// holds the wake back leaves Maki waiting on the user. The host lets what is queued
/// go first by itself.
#[test_case(|_| {}, false ; "wake_starts_a_run")]
#[test_case(|app| app.queue_compact(CompactTrigger::Manual(None)), false ; "queued_input_runs_first")]
#[test_case(|app| app.recoverable_queue = vec![recovered_prompt()], true ; "recovery_text_holds_the_wake")]
#[test_case(|app| app.exit_request = ExitRequest::Error, true ; "failed_exit_holds_the_wake")]
#[test_case(exit_once_done, false ; "exit_on_done_lets_the_wake_go_first")]
#[test_case(open_plan_form, true ; "plan_form_holds_the_wake")]
#[test_case(open_pack_review, true ; "pack_review_holds_the_wake")]
fn a_pending_wake_is_work_only_while_it_may_run(hold: fn(&mut App), holds: bool) {
    let mut app = test_app();
    tell_background(&mut app, &[], true);
    hold(&mut app);

    assert_eq!(app.holds_wakes(), holds);
    assert_eq!(app.is_working(), !holds);
}

/// A result that is in as the user leaves can still start its run.
#[test_case(ExitRequest::Success ; "quit")]
#[test_case(ExitRequest::Reload ; "reload")]
fn a_woken_run_does_not_keep_the_user_from_leaving(exit: ExitRequest) {
    let mut app = test_app();
    app.exit_when_done(None);
    let _ = app.quit_with(exit.clone());

    wake(&mut app);

    assert_eq!(app.exit_request, exit, "{EXIT_KEPT}");
}

/// The host may start the run of a result before it can know that the turn before failed
/// for good. Only a turn that went well waits for that run and exits with how it ends.
#[test_case(done(), ExitRequest::None, ExitRequest::Success ; "a_good_exit_waits")]
#[test_case(agent_error(AGENT_ERROR_MSG), ExitRequest::Error, ExitRequest::Error ; "a_failed_one_stays_failed")]
fn a_woken_run_leaves_a_failed_exit_failed(
    end: AgentEvent,
    meanwhile: ExitRequest,
    after: ExitRequest,
) {
    let mut app = exit_on_done_app(Some(BACKGROUND_WAIT));
    app.update(agent_msg(end));

    wake(&mut app);
    assert_eq!(app.exit_request, meanwhile);

    end_woken_run(&mut app);
    assert_eq!(app.exit_request, after);
}

/// The host may have handed that run to the agent already. The result waits for the next
/// prompt, and nothing starts by itself.
#[test_case(|_| {}, key(KeyCode::Esc) ; "esc")]
#[test_case(|app| drop(type_and_submit(app, HELD_INPUT)), key(KeyCode::Esc) ; "esc_behind_a_prompt")]
#[test_case(|_| {}, kb::QUIT.to_key_event() ; "ctrl_c")]
fn the_run_a_result_is_about_to_start_stops(typed: fn(&mut App), stop: KeyEvent) {
    let mut app = test_app();
    let mailbox = hold_mailbox(&mut app);
    SessionMailbox::notify(mailbox.session_id(), NOTICE_LINE.into(), None, true).unwrap();
    tell_background(&mut app, &[], true);
    typed(&mut app);

    app.last_esc = Some(Instant::now());
    let actions = app.update(Msg::Key(stop));

    assert!(matches!(&actions[..], [Action::CancelAgent { .. }]));
    assert!(!app.is_working());
    assert!(!mailbox.claim_wake());
    assert!(mailbox.has_notices());
    let actions = app.update(Msg::Key(kb::QUIT.to_key_event()));
    assert!(matches!(&actions[..], [Action::ManualExit]));
}

/// It starts no run before the user is done with the text, so Esc has none to stop.
#[test]
fn esc_leaves_a_result_that_is_held_alone() {
    let mut app = test_app();
    app.recoverable_queue = vec![recovered_prompt()];
    tell_background(&mut app, &[], true);

    app.last_esc = Some(Instant::now());
    let actions = app.update(Msg::Key(key(KeyCode::Esc)));

    assert!(actions.is_empty());
    assert!(app.view.wakes);
}

/// A plan that is finished as a result is due, whose run goes first.
fn app_with_a_due_plan() -> (TempDir, App) {
    let mut app = test_app();
    let dir = draft_plan(&mut app, PLAN_V1);
    start_turn(&mut app);
    tell_background(&mut app, &[], true);
    end_turn(&mut app);
    app.on_queue_drained();
    assert!(!app.plan_form.is_visible());
    (dir, app)
}

fn fail_woken_run(app: &mut App) {
    end_hosts_run(app, ran_into_an_error());
    app.drained(None);
}

fn cut_woken_run(app: &mut App) {
    let outcome = RunOutcome::Done {
        reason: WireDoneReason::Cancelled,
        num_turns: 0,
    };
    end_hosts_run(app, outcome);
    app.drained(None);
}

/// That run left the plan as it was, so it is as finished as before, and offered once.
#[test_case(|app| { wake(app); fail_woken_run(app); } ; "it_failed")]
#[test_case(|app| { wake(app); cancel_app(app); cut_woken_run(app); } ; "esc_stopped_it")]
#[test_case(|app| { cancel_app(app); wake(app); cut_woken_run(app); } ; "esc_stopped_it_on_its_way")]
#[test_case(|app| { cancel_app(app); tell_background(app, &[], false); } ; "esc_stopped_it_before_it_started")]
fn a_plan_is_offered_if_the_woken_run_comes_to_nothing(end: fn(&mut App)) {
    let (_dir, mut app) = app_with_a_due_plan();

    end(&mut app);
    assert!(app.plan_form.is_visible());

    app.plan_form.hide();
    app.drained(None);
    assert!(!app.plan_form.is_visible());
    assert_eq!(plan_cards(&app), [PLAN_V1]);
}

/// Nobody knows whether the run was done with what it wrote.
#[test_case(Some(PLAN_V2) ; "changed")]
#[test_case(None ; "gone")]
fn a_plan_the_failed_run_touched_is_not_offered(left: Option<&str>) {
    let (_dir, mut app) = app_with_a_due_plan();
    wake(&mut app);
    match left {
        Some(content) => rewrite_plan(&app, content),
        None => fs::remove_file(app.state.plan.path().unwrap()).unwrap(),
    }

    fail_woken_run(&mut app);

    assert!(!app.plan_form.is_visible());
}

/// The run of a result may write the plan once more.
#[test]
fn the_plan_is_offered_after_the_woken_run() {
    let (_dir, mut app) = app_with_a_due_plan();

    wake(&mut app);
    end_woken_run(&mut app);
    app.on_queue_drained();
    assert!(app.plan_form.is_visible());
}

const EXIT_KEPT: &str = "a result must not make maki forget that the user leaves";

fn exit_once_done(app: &mut App) {
    app.exit_when_done(None);
    app.exit_request = ExitRequest::Success;
}

/// The run of a wake goes out well before it reads the results, as it may wait for an
/// MCP server first. A `/reload` in between must not leave them unread until the user
/// says something, also if the tab has yet to hear of that run. If he stopped the run
/// himself, they do wait for him.
#[test_case(|_, _| {}, 1, true ; "cut_before_the_tab_heard_of_it")]
#[test_case(|app, _| wake(app), 1, true ; "cut_before_it_read_them")]
#[test_case(|_, mailbox| drop(mailbox.drain()), 0, false ; "it_read_them")]
#[test_case(|app, _| { wake(app); cancel_app(app); }, 1, false ; "the_user_stopped_it")]
fn a_reload_starts_the_run_of_a_wake_again(
    meanwhile: fn(&mut App, &SessionMailbox),
    unread: usize,
    starts_run: bool,
) {
    let mut app = test_app();
    let mailbox = hold_mailbox(&mut app);
    SessionMailbox::notify(mailbox.session_id(), NOTICE_LINE.into(), None, true).unwrap();
    assert!(mailbox.claim_wake(), "the host does, as it starts the run");
    meanwhile(&mut app, &mailbox);

    app.leave();

    assert_eq!(mailbox.claim_wake(), starts_run);
    assert_eq!(mailbox.drain().len(), unread);
}

/// Receipts the stored session left unanswered come back as lost notices,
/// once however often it is attached, and the meta keeps them until the transcript
/// has them.
#[test]
fn the_meta_keeps_lost_notices_until_drained() {
    let mut app = test_app();
    let mailbox = hold_mailbox(&mut app);
    let lost = vec![LOST_ID.to_owned()];
    app.state.session_mut().meta.pending_background = lost.clone();

    // As the host does while it attaches the session.
    mailbox.restore_lost(&lost, &[]);
    mailbox.restore_lost(&lost, &[]);
    app.restore_resumed_session();
    app.checkpoint();
    assert_eq!(app.state.session.meta.pending_background, [LOST_ID]);

    let Ok([notice]) = <[Message; 1]>::try_from(mailbox.drain()) else {
        panic!("one notice for one receipt");
    };
    app.checkpoint();
    assert_eq!(app.state.session.meta.pending_background, [LOST_ID]);
    app.update(agent_msg_with_run_id(
        AgentEvent::HistoryAppended {
            message: Box::new(notice),
        },
        app.run_id,
    ));
    app.checkpoint();
    assert!(app.state.session.meta.pending_background.is_empty());
}

#[test]
fn apply_loaded_session_defers_queued_messages_until_attach() {
    let mut app = test_app();
    let mut session = AppSession::new("test-model", "/tmp/test");
    session.meta.queued_messages = vec!["deferred".into()];
    session.push_message(Message::user("hello".into()));

    let model = app.state.model.clone();
    app.apply_loaded_session(OpenSession::claimed(session, &app.storage), &model);

    assert!(app.queue.is_empty());
    assert_eq!(app.state.session.meta.queued_messages, ["deferred"]);
}

#[test]
fn yolo_toggle() {
    let mut app = test_app();
    assert!(!app.permissions.is_yolo());
    app.execute_command(cmd("/yolo"), 0);
    assert!(app.permissions.is_yolo());
    assert_eq!(app.status_bar.flash_text().unwrap(), YOLO_ON_MSG);
    app.execute_command(cmd("/yolo"), 0);
    assert!(!app.permissions.is_yolo());
    assert_eq!(app.status_bar.flash_text().unwrap(), YOLO_OFF_MSG);
}

/// The toggle is session state like mode and thinking, so a checkpoint has to
/// mirror it or a resume silently downgrades the session's permissions.
#[test]
fn checkpoint_mirrors_the_yolo_toggle_into_meta() {
    let mut app = test_app();
    app.checkpoint();
    assert_eq!(app.state.session.meta.yolo, None);

    app.execute_command(cmd("/yolo"), 0);
    app.checkpoint();
    assert_eq!(app.state.session.meta.yolo, Some(true));

    app.execute_command(cmd("/yolo"), 0);
    app.checkpoint();
    assert_eq!(app.state.session.meta.yolo, Some(false));
}

fn session_with_yolo(stored: Option<bool>) -> AppSession {
    let mut session = AppSession::new(TEST_MODEL_SPEC, TEST_CWD);
    session.meta.yolo = stored;
    session.push_message(Message::user(RESUMED_PROMPT.into()));
    session
}

/// The restored permissions, then what the next checkpoint writes back. Both
/// matter: `--yolo` and `always_yolo` are properties of the invocation, so a
/// resume under the flag must neither mark an untouched session nor erase the
/// intent a marked one already carries.
#[test_case(false, None        => (false, None)        ; "no_flag_and_nothing_stored_stays_off")]
#[test_case(true,  None        => (true,  None)        ; "the_flag_applies_without_marking_the_session")]
#[test_case(false, Some(true)  => (true,  Some(true))  ; "stored_on_comes_back_without_the_flag")]
#[test_case(true,  Some(true)  => (true,  Some(true))  ; "the_flag_does_not_wipe_stored_on")]
#[test_case(true,  Some(false) => (false, Some(false)) ; "stored_off_overrides_the_flag")]
fn resume_applies_stored_yolo(seed: bool, stored: Option<bool>) -> (bool, Option<bool>) {
    let mut app = spawned_app(tmp_tab(session_with_yolo(stored)), test_permissions(seed));

    app.restore_resumed_session();
    app.checkpoint();
    (app.permissions.is_yolo(), app.state.session.meta.yolo)
}

/// `focus_session` sends the same key press down this path instead of a fresh
/// runtime whenever the focused tab is blank and idle, so it has to reach the
/// same permissions as `resume_applies_stored_yolo`.
#[test_case(false, None        => (false, None)        ; "no_flag_and_nothing_stored_stays_off")]
#[test_case(true,  None        => (true,  None)        ; "the_flag_applies_without_marking_the_session")]
#[test_case(false, Some(true)  => (true,  Some(true))  ; "stored_on_comes_back_without_the_flag")]
#[test_case(true,  Some(true)  => (true,  Some(true))  ; "the_flag_does_not_wipe_stored_on")]
#[test_case(true,  Some(false) => (false, Some(false)) ; "stored_off_overrides_the_flag")]
fn loading_a_session_applies_stored_yolo(seed: bool, stored: Option<bool>) -> (bool, Option<bool>) {
    let mut app = spawned_app(
        tmp_tab(AppSession::new(TEST_MODEL_SPEC, TEST_CWD)),
        test_permissions(seed),
    );
    let model = app.state.model.clone();

    app.apply_loaded_session(
        OpenSession::claimed(session_with_yolo(stored), &app.storage),
        &model,
    );
    app.checkpoint();
    (app.permissions.is_yolo(), app.state.session.meta.yolo)
}

/// A tab keeps one permission manager for its whole life, so without an
/// explicit reset `/new` would carry the rules the user allowed last time into
/// a session nobody granted them for. The yolo toggle is not one of those. The
/// user set it, like the mode, so it rides along and only the grants go.
#[test_case(false => (true,  Some(true))  ; "a_fresh_session_keeps_the_toggle_on")]
#[test_case(true  => (false, Some(false)) ; "a_fresh_session_keeps_the_toggle_off")]
fn resetting_the_session_drops_what_the_last_one_was_granted(seed: bool) -> (bool, Option<bool>) {
    let mut app = spawned_app(
        tmp_tab(session_with_yolo(Some(!seed))),
        test_permissions(seed),
    );
    app.permissions.load_session_rules(vec![session_rule()]);
    assert_eq!(app.permissions.is_yolo(), !seed);

    app.reset_session();
    app.checkpoint();

    assert!(app.permissions.session_rules_snapshot().is_empty());
    assert!(app.state.session.meta.session_rules.is_empty());
    (app.permissions.is_yolo(), app.state.session.meta.yolo)
}

#[test]
fn usage_command_toggles_modal() {
    let mut app = test_app();
    assert!(!app.usage_modal.is_open());
    app.execute_command(cmd("/usage"), 0);
    assert!(app.usage_modal.is_open());
    app.execute_command(cmd("/usage"), 0);
    assert!(!app.usage_modal.is_open());
}

#[test]
fn cd_command_behavior() {
    let mut app = test_app();
    app.execute_command(cmd("/cd /tmp"), 0);
    let flash = app.status_bar.flash_text().unwrap();
    assert!(flash.starts_with("cd /tmp"), "flash={flash:?}");
    // Use `canonicalize_clean` (resolves symlinks like the OS does) rather
    // than `absolute` which preserves symlinks. On macOS `/tmp` is a symlink
    // to `/private/tmp`; production `cmd_cd` reads back `current_dir()` which
    // returns the resolved form, so the test expectation must match.
    let resolved = maki_storage::paths::canonicalize_clean(Path::new("/tmp"));
    assert_eq!(app.state.session.cwd, resolved.to_string_lossy());

    app.execute_command(cmd("/cd /nonexistent_path_12345"), 0);
    let flash = app.status_bar.flash_text().unwrap();
    assert!(flash.starts_with("cd: "), "error flash={flash:?}");
}

/// Plugins that track the working directory retitle windows and rerun
/// project detection on this event, so it has to fire only on a real move.
#[test]
fn cd_fires_cwd_changed_with_the_new_directory() {
    let mut app = test_app();
    let probe = probe_events(&mut app);

    app.execute_command(cmd("/cd /tmp"), 0);

    let (event, data) = probe.try_recv_autocmd().expect("SessionCwdChanged fired");
    assert_eq!(event, "SessionCwdChanged");
    let resolved = maki_storage::paths::canonicalize_clean(Path::new("/tmp"));
    assert_eq!(data["cwd"], serde_json::json!(resolved.to_string_lossy()));
    assert_eq!(
        data["session_id"],
        serde_json::json!(app.state.session.id.to_string())
    );
}

#[test]
fn failed_cd_fires_no_cwd_changed() {
    let mut app = test_app();
    let probe = probe_events(&mut app);

    app.execute_command(cmd("/cd /nonexistent_path_12345"), 0);

    assert!(
        probe.try_recv_autocmd().is_none(),
        "no event on a failed cd"
    );
}

#[test]
fn cd_swaps_input_history_to_the_new_dir() {
    let (tmp, dir, _writer, mut app) = tempdir_app();
    let target = tmp.path().join(CD_TARGET_DIR);
    fs::create_dir(&target).unwrap();
    let target = maki_storage::paths::canonicalize_clean(&target);
    let mut seeded = InputHistory::load(&dir, &target, app.input_box.history().max_entries());
    seeded.push(CD_TARGET_PROMPT.into());
    seeded.save().unwrap();

    app.execute_command(cmd(&format!("/cd {}", target.display())), 0);

    assert_eq!(app.input_box.history().get(0), Some(CD_TARGET_PROMPT));
}

#[test]
fn typed_slash_command_executes() {
    let mut app = test_app();
    let actions = type_and_submit(&mut app, "/help");
    assert!(actions.is_empty());
    assert!(app.help_modal.is_open());
}

const LUA_COMMAND_RAN: &str = "lua command with args must reach the plugin";
const LUA_COMMAND_NOT_SENT: &str = "lua command with args must not reach the model";

/// The palette hides a lua command once the typed words pass its `max_args`,
/// and a hidden command falls through to `handle_submit`, so a multi word
/// `nargs` command must still be routed to its plugin.
#[test]
fn typed_lua_command_with_args_executes() {
    let dir = StateDir::from_path(env::temp_dir());
    let mut app = build_app_with_lua(
        dir.clone(),
        Arc::new(test_writer(dir)),
        LuaCommandReader::from_commands(vec![LuaCommandInfo {
            name: "/rename".into(),
            description: "Rename the current session".into(),
            plugin: "sessions".into(),
            reach: trusted(),
            max_args: usize::MAX,
        }]),
    );
    let probe = probe_events(&mut app);

    let actions = type_and_submit(&mut app, "/rename my title");

    assert!(actions.is_empty(), "{LUA_COMMAND_NOT_SENT}");
    assert!(probe.try_recv().is_some(), "{LUA_COMMAND_RAN}");
}

const RUN_CMDLINE_REJECTED: &str = "a rejected cmdline must not run anything";

/// The caller holds only `session_write`, all `/new` needs, as with
/// `maki.session.new`.
#[test_case("/new" ; "plain")]
#[test_case("/NEW" ; "uppercase")]
#[test_case("  /new  " ; "surrounding_whitespace")]
#[test_case("new" ; "missing_slash")]
fn run_cmdline_executes_builtin(cmdline: &str) {
    let mut app = test_app();

    let actions = app
        .run_cmdline(cmdline, 0, &only(Permission::SessionWrite))
        .unwrap();

    assert!(matches!(&actions[..], [Action::NewSession(_)]));
}

#[test]
fn run_cmdline_splits_args_off_the_name() {
    let mut app = test_app();

    let actions = app
        .run_cmdline("/btw what is rust?", 0, &trusted())
        .unwrap();

    assert!(matches!(&actions[..], [Action::Btw(q)] if q == "what is rust?"));
}

/// Only the typed path clears the input, so a keybind or autocmd reaching for
/// `run_command` cannot eat a half-written message.
#[test]
fn run_cmdline_keeps_typed_input() {
    let mut app = test_app();
    app.input_box.set_input("half written");

    app.run_cmdline("/usage", 0, &trusted()).unwrap();

    assert_eq!(app.input_box.buffer.value(), "half written");
}

#[test]
fn run_cmdline_unknown_name_errors_without_dispatching() {
    let mut app = test_app();
    let probe = probe_events(&mut app);

    let Err(err) = app.run_cmdline("/nope", 0, &trusted()) else {
        panic!("{RUN_CMDLINE_REJECTED}");
    };

    assert!(err.contains("/nope"), "err={err:?}");
    assert!(probe.try_recv_command().is_none(), "{RUN_CMDLINE_REJECTED}");
}

#[test]
fn run_cmdline_rejects_past_max_depth() {
    let mut app = test_app();

    let Err(err) = app.run_cmdline("/new", crate::app::MAX_COMMAND_DEPTH + 1, &trusted()) else {
        panic!("{RUN_CMDLINE_REJECTED}");
    };

    assert_eq!(err, crate::app::COMMAND_DEPTH_MSG);
    assert!(
        app.run_cmdline("/new", crate::app::MAX_COMMAND_DEPTH, &trusted())
            .is_ok(),
        "the cap itself must still run"
    );
}

fn trusted() -> PluginReach {
    PluginReach::new(PluginPermissions::trusted())
}

fn without(permission: Permission) -> PluginReach {
    let mut permissions = PluginPermissions::trusted();
    permissions.set(permission, false);
    PluginReach::new(permissions)
}

fn only(permission: Permission) -> PluginReach {
    only_these(&[permission])
}

fn only_these(permissions: &[Permission]) -> PluginReach {
    PluginReach::new(PluginPermissions::from_approved(
        permissions
            .iter()
            .map(|permission| permission.manifest_key()),
    ))
}

/// A model turn needs `agent`, a prompt also `session_write`, and another
/// plugin's command needs whatever its handler runs with. Holding exactly
/// those is enough, and lacking any one of them is not.
#[test_case("/btw what is rust?", &[Permission::Agent] ; "btw")]
#[test_case("/compact", &[Permission::Agent, Permission::SessionWrite] ; "compact")]
#[test_case("/user:fix the tests", &[Permission::Agent, Permission::SessionWrite] ; "custom_command")]
#[test_case(RUNNING_PLUGIN_COMMAND, &[Permission::Run] ; "plugin_command")]
fn run_cmdline_needs_what_the_command_reaches(cmdline: &str, needed: &[Permission]) {
    let mut app = test_app();
    app.command_palette = CommandPalette::new(
        Arc::from([CustomCommand {
            name: CUSTOM_COMMAND_NAME.into(),
            description: String::new(),
            content: CUSTOM_COMMAND_CONTENT.into(),
            scope: CommandScope::User,
            accepts_args: true,
            argument_hint: None,
        }]),
        McpSnapshotReader::empty(),
        LuaCommandReader::from_commands(vec![LuaCommandInfo {
            name: RUNNING_PLUGIN_COMMAND.into(),
            description: String::new().into(),
            plugin: RUNNING_PLUGIN.into(),
            reach: only(Permission::Run),
            max_args: 0,
        }]),
    );

    let command = cmdline.split_whitespace().next().unwrap();
    for &permission in needed {
        assert_eq!(
            app.run_cmdline(cmdline, 1, &without(permission)).err(),
            Some(Missing::Permission(permission).refusal(command))
        );
    }
    assert_eq!(app.run_cmdline(cmdline, 1, &only_these(needed)).err(), None);
}

/// Most of these mirror `maki.session.new` or `maki.model.set`, and `/cd` and
/// `/workflow` change where tools run and which exist. Holding the other
/// session permission opens none of them.
#[test_case("/new", Permission::SessionWrite, Permission::SessionSettings ; "new_with_only_settings")]
#[test_case("/fork", Permission::SessionWrite, Permission::SessionSettings ; "fork_with_only_settings")]
#[test_case("/model", Permission::SessionSettings, Permission::SessionWrite ; "model_with_only_write")]
#[test_case("/fast", Permission::SessionSettings, Permission::SessionWrite ; "fast_with_only_write")]
#[test_case("/cd", Permission::SessionSettings, Permission::SessionWrite ; "cd_with_only_write")]
#[test_case("/workflow", Permission::SessionSettings, Permission::SessionWrite ; "workflow_with_only_write")]
fn run_cmdline_refuses_session_commands_without_their_permission(
    cmdline: &str,
    needed: Permission,
    held: Permission,
) {
    let mut app = test_app();
    let refusal = Some(Missing::Permission(needed).refusal(cmdline));

    assert_eq!(app.run_cmdline(cmdline, 1, &without(needed)).err(), refusal);
    assert_eq!(app.run_cmdline(cmdline, 1, &only(held)).err(), refusal);
}

#[test_case("/yolo" ; "yolo")]
#[test_case("/trust" ; "trust")]
#[test_case(PACKUPDATE ; "packupdate")]
#[test_case("/packdel" ; "packdel")]
fn run_cmdline_leaves_user_only_commands_to_the_user(cmdline: &str) {
    let mut app = test_app();

    assert_eq!(
        app.run_cmdline(cmdline, 1, &trusted()).err(),
        Some(format!("{cmdline}{USER_ONLY_SUFFIX}"))
    );
    assert!(!app.permissions.is_yolo());
    assert_eq!(app.exit_request, ExitRequest::None);
}

/// A Lua command reached through an alias carries the hop count onward, or a
/// cycle of Lua aliases would never trip the cap. It goes out spelled as
/// registered, since only that spelling dispatches.
#[test]
fn run_cmdline_forwards_depth_to_lua_command() {
    let dir = StateDir::from_path(env::temp_dir());
    let mut app = build_app_with_lua(
        dir.clone(),
        Arc::new(test_writer(dir)),
        LuaCommandReader::from_commands(vec![LuaCommandInfo {
            name: "/Sessions".into(),
            description: "Browse sessions".into(),
            plugin: "sessions".into(),
            reach: trusted(),
            max_args: 0,
        }]),
    );
    let probe = probe_events(&mut app);

    app.run_cmdline("/sessions", 3, &trusted()).unwrap();

    assert_eq!(
        probe.try_recv_command(),
        Some(("/Sessions".to_string(), String::new(), 3))
    );
}

#[test]
fn slash_noncommand_sends_as_prompt() {
    let mut app = test_app();
    let actions = type_and_submit(&mut app, "/nonexistent");
    assert!(app.status_bar.flash_text().is_none());
    assert!(actions.iter().any(|a| matches!(a, Action::SendMessage(..))));
}

pub(super) fn build_rewind_app() -> App {
    let mut app = test_app();
    seed_rewind_session(app.state.session_mut());
    app
}

fn seed_rewind_session(session: &mut AppSession) {
    session.replace_messages(vec![
        Message::user("first prompt".into()),
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Text {
                    text: "response 1".into(),
                },
                ContentBlock::tool_use("tool-1", "bash", serde_json::json!({})),
            ],
            ..Default::default()
        },
        Message::user("second prompt".into()),
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: "response 2".into(),
            }],
            ..Default::default()
        },
        Message::user("third prompt".into()),
    ]);
    session.insert_tool_output(
        "tool-1".into(),
        Arc::new(ToolOutput::Plain("output".into())),
    );
}

const REWIND_EXPECTED: &str = "a rewind must ask the host to cut at the chosen prompt";
const FIRST_PROMPT_ID: &str = "first-prompt";
const SECOND_PROMPT_ID: &str = "second-prompt";
const REWIND_KEY: &str = "rewind";
const RUN_LEFT_SHOWING: &str = "a rewind must stop showing the run it cut";
const CUT_BEFORE_THE_HOST: &str = "the tab must change nothing until the host cut";
const SKIPPED_REWIND: &str = "the history changed before the rewind landed";
const SKIP_UNSAID: &str = "a skipped rewind must say why";
const LATE_CUT_APPLIED: &str = "a skipped rewind must leave nothing for a later cut to apply";

/// The cut a rewind asks the host for.
fn rewind_cursor(actions: &[Action]) -> &Cursor {
    actions
        .iter()
        .find_map(|action| match action {
            Action::Rewind(cursor) => Some(cursor),
            _ => None,
        })
        .expect(REWIND_EXPECTED)
}

/// The host's name for the message at `index` of a session stored before
/// ids were kept, as the seeded sessions here are.
fn cursor_before(app: &App, index: usize) -> Cursor {
    let session = &app.state.session;
    let id = stored_message_id(session.messages(), session.id, index);
    Cursor {
        message: MessageId(id.expect(REWIND_EXPECTED)),
        side: CursorSide::Before,
    }
}

/// A rewind the host made: asked, then confirmed with what it left.
pub(super) fn rewind_confirmed(app: &mut App, entry: RewindEntry) -> Vec<Action> {
    let mut actions = app.rewind_to(entry);
    let measured = app.state.context_size;
    app.host_cuts(measured);
    actions.extend(app.rewound(measured));
    actions
}

pub(super) fn rewind_to_second_turn() -> RewindEntry {
    rewind_to_prompt("second prompt")
}

fn rewind_to_prompt(text: &str) -> RewindEntry {
    RewindEntry {
        turn_index: 2,
        prompt_preview: "2: second".into(),
        prompt_text: text.into(),
    }
}

/// The tab asks the host to cut and changes nothing until the host says it
/// did. Then it cuts its own copy, shows what the host measured of the
/// rest and puts the prompt back in the box.
#[test]
fn rewind_to_middle_truncates_and_populates_input() {
    let mut app = build_rewind_app();
    app.state.context_size = MEASURED_CONTEXT;
    let old_run_id = app.run_id;
    let expected = cursor_before(&app, 2);

    let actions = app.rewind_to(rewind_to_second_turn());
    assert_eq!(*rewind_cursor(&actions), expected);
    assert_eq!(
        app.state.session.messages().len(),
        5,
        "{CUT_BEFORE_THE_HOST}"
    );
    assert_eq!(app.run_id, old_run_id, "{CUT_BEFORE_THE_HOST}");

    app.host_cuts(SMALL_HISTORY);
    app.rewound(SMALL_HISTORY);

    assert_eq!(app.state.session.messages().len(), 2);
    assert!(app.state.session.tool_outputs().contains_key("tool-1"));
    assert_eq!(app.input_box.buffer.value(), "second prompt");
    assert_eq!(app.run_id, old_run_id + 1, "{RUN_LEFT_SHOWING}");
    assert_eq!(app.state.context_size, SMALL_HISTORY);
    assert_eq!(app.chats[0].context_size, SMALL_HISTORY);
}

/// The host can take a while to cut, and the keys go to what opens meanwhile. A task the
/// rewind keeps would wait for good for an answer to a prompt that is gone.
#[test_case(open_pack_review as fn(&mut App) ; "a_package_review")]
#[test_case(open_permission_prompt ; "a_permission_prompt")]
#[test_case(open_host_form ; "a_question_of_the_model")]
#[test_case(open_question_float ; "a_question_of_a_plugin")]
fn a_rewind_leaves_what_waits_for_an_answer(open: fn(&mut App)) {
    let mut app = build_rewind_app();
    app.rewind_to(rewind_to_second_turn());
    open(&mut app);
    let owner = app.keyboard_owner();
    let attention = app.attention();
    assert!(attention.is_some());

    app.host_cuts(SMALL_HISTORY);
    app.rewound(SMALL_HISTORY);

    assert_eq!(app.attention(), attention);
    assert_eq!(app.keyboard_owner(), owner);
    assert_eq!(app.input_box.buffer.value(), "second prompt");
}

/// It lists turns that are gone.
#[test]
fn a_rewind_closes_a_picker_opened_since() {
    let mut app = build_rewind_app();
    app.rewind_to(rewind_to_second_turn());
    app.open_rewind_picker();
    assert!(app.rewind_picker.is_open());

    app.host_cuts(SMALL_HISTORY);
    app.rewound(SMALL_HISTORY);

    assert!(!app.any_overlay_open());
}

/// A tab without the session's file hears only from its host what a rewind left, once it
/// has cut the run of before.
#[test]
fn the_host_says_what_a_rewind_left() {
    let mut app = build_rewind_app();
    app.state.context_size = MEASURED_CONTEXT;
    rewind_confirmed(&mut app, rewind_to_second_turn());

    let left = SessionEvent::Usage {
        message: MessageId(FIRST_PROMPT_ID.into()),
        model: TEST_MODEL_SPEC.into(),
        turn: SessionTotals::default(),
        totals: SessionTotals::default(),
        context_size: Some(SMALL_HISTORY),
        context_window: MEASURED_CONTEXT,
        stop_reason: None,
    };
    app.follow(told_alone(left), |_| {});

    assert_eq!(app.state.context_size, SMALL_HISTORY);
    assert_eq!(app.chats[0].context_size, SMALL_HISTORY);
}

/// A rewind the host refused, or the agent skipped once the history moved
/// under it, cuts nothing: the tab only says why, and a cut that comes
/// later is not this one.
#[test]
fn a_skipped_rewind_leaves_the_tab_as_it_was() {
    let mut app = build_rewind_app();
    app.state.context_size = MEASURED_CONTEXT;
    let old_run_id = app.run_id;

    app.rewind_to(rewind_to_second_turn());
    app.rewind_skipped(SKIPPED_REWIND.into());
    assert!(app.rewound(SMALL_HISTORY).is_empty());

    assert_eq!(app.state.session.messages().len(), 5, "{LATE_CUT_APPLIED}");
    assert!(
        app.input_box.buffer.value().is_empty(),
        "{LATE_CUT_APPLIED}"
    );
    assert_eq!(app.run_id, old_run_id, "{LATE_CUT_APPLIED}");
    assert_eq!(
        app.state.context_size, MEASURED_CONTEXT,
        "{LATE_CUT_APPLIED}"
    );
    assert_eq!(
        app.status_bar.flash_text(),
        Some(SKIPPED_REWIND),
        "{SKIP_UNSAID}"
    );
}

/// Left at the pre-compaction value, a session compacted just before exit
/// compacts itself again on resume.
#[test_case(false ; "manual")]
#[test_case(true ; "automatic")]
fn compaction_feedback_stays_out_of_history_and_updates_context(automatic: bool) {
    const AFTER: u32 = SMALL_HISTORY;
    let mut app = test_app();
    app.run_id = 1;
    app.state.context_size = MEASURED_CONTEXT;
    app.chats[0].context_size = MEASURED_CONTEXT;
    let history = attach_live_history(&mut app, vec![Message::user(LIVE_AGENT_TEXT.into())]);
    if automatic {
        app.update(agent_msg(AgentEvent::AutoCompacting {
            context_size: MEASURED_CONTEXT,
            context_window: app.state.model.context_window,
        }));
    }
    app.update(agent_msg(AgentEvent::CompactionStarted));
    assert_eq!(app.chats[0].message_count(), 1);

    app.update(agent_msg(AgentEvent::CompactionDone {
        context_size_before: MEASURED_CONTEXT,
        context_size_after: AFTER,
        context_window: 0,
        summary: String::new(),
        duration_ms: 0,
        plugin: None,
    }));
    app.checkpoint();

    assert_eq!(app.state.context_size, AFTER);
    assert_eq!(app.chats[0].context_size, AFTER);
    assert_eq!(app.state.session.meta.context_size, AFTER);
    assert_eq!(app.chats[0].message_count(), 2);
    assert_eq!(app.chats[0].last_message_role(), Some(&DisplayRole::Notice));
    assert_eq!(app.state.session.messages(), history.as_slice());
}

#[test]
fn rewind_to_first_turn_clears_everything() {
    let mut app = build_rewind_app();
    app.state.token_usage.input = 500;
    app.state.token_usage.output = 200;
    let entry = RewindEntry {
        turn_index: 0,
        prompt_preview: "1: first".into(),
        prompt_text: "first prompt".into(),
    };
    let expected = cursor_before(&app, 0);
    let actions = rewind_confirmed(&mut app, entry);

    assert!(app.state.session.messages().is_empty());
    assert!(!app.state.session.tool_outputs().contains_key("tool-1"));
    assert_eq!(app.state.token_usage.input, 500);
    assert_eq!(app.state.token_usage.output, 200);
    assert_eq!(*rewind_cursor(&actions), expected);
}

#[test_case(Duration::ZERO,          true  ; "keeps_fresh_error")]
#[test_case(Duration::from_secs(60), false ; "clears_stale_error")]
fn tick_error_expiry(age: Duration, expect_error: bool) {
    let mut app = test_app();
    app.status = Status::Error {
        message: "fail".into(),
        since: Instant::now() - age,
    };
    let _ = app.tick_error_expiry();
    assert_eq!(matches!(app.status, Status::Error { .. }), expect_error);
}

#[test]
fn retry_clears_in_progress_tools() {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;
    app.update(agent_msg(AgentEvent::ToolPending {
        id: "t1".into(),
        name: "bash".into(),
    }));
    assert_eq!(app.chats[0].in_progress_count(), 1);

    app.update(agent_msg(AgentEvent::Retry {
        attempt: 1,
        message: "overloaded".into(),
        delay_ms: 1000,
    }));
    assert_eq!(app.chats[0].in_progress_count(), 0);
    assert!(app.retry_info.is_some());
}

#[test]
fn retry_clears_subagent_in_progress_tools() {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;
    app.update(subagent_msg(
        AgentEvent::ToolPending {
            id: "st1".into(),
            name: "bash".into(),
        },
        TASK_ID,
        Some("research"),
    ));
    assert_eq!(app.chats.len(), 2);
    assert_eq!(app.chats[1].in_progress_count(), 1);

    app.update(subagent_msg(
        AgentEvent::Retry {
            attempt: 1,
            message: "overloaded".into(),
            delay_ms: 1000,
        },
        TASK_ID,
        Some("research"),
    ));
    assert_eq!(app.chats[1].in_progress_count(), 0);
    assert!(app.retry_info.is_none());
}

/// The host asks to sign in again, for the session or for the subagent the call
/// `task` opened, which names the ask then.
fn login_lapses(app: &mut App, task: Option<&str>) -> AskId {
    let id = AskId(task.unwrap_or(FIRST_ASK).into());
    let provider = TEST_MODEL_SPEC.into();
    let asked = SessionEvent::Ask {
        id: id.clone(),
        ask: Ask::Auth { provider },
    };
    let mut told = told_alone(asked);
    let mut subagents = app.view.subagents.values().map(|it| &it.origin);
    told.event.origin = task.map(|task| {
        let origin = subagents.find(|it| it.parent_tool_call.0 == *task);
        origin.unwrap().clone()
    });
    app.follow(told, |_| {});
    id
}

/// The host settled `ask` without this tab.
fn login_settles(app: &mut App, ask: &AskId) {
    app.follow(
        told_alone(SessionEvent::AskResolved {
            id: ask.clone(),
            resolver: AskResolver::Withdrawn,
        }),
        |_| {},
    );
    app.ask_resolved(ask, None);
}

/// Enter sent the host the word to try again for each of `asks`, in order.
#[track_caller]
fn assert_retries(actions: &[Action], asks: &[AskId]) {
    let retried = actions.iter().filter_map(|action| match action {
        Action::AnswerForm {
            ask,
            answer: AskAnswer::Auth,
        } => Some(ask),
        _ => None,
    });
    assert_eq!(retried.collect::<Vec<_>>(), asks.iter().collect::<Vec<_>>());
}

fn auth_retry_enter(app: &mut App) -> Vec<Action> {
    app.update(Msg::Key(key(KeyCode::Enter)))
}

fn auth_retry_type_then_enter(app: &mut App) -> Vec<Action> {
    type_and_submit(app, "ignored")
}

#[test_case(auth_retry_enter          ; "bare_enter")]
#[test_case(auth_retry_type_then_enter ; "typed_text_then_enter")]
fn auth_retry_answers_the_host_once(submit: fn(&mut App) -> Vec<Action>) {
    let mut app = streaming_app();
    let ask = login_lapses(&mut app, None);
    assert_eq!(app.chats[0].last_message_text(), AUTH_EXPIRED_MSG);
    assert!(app.awaiting_input());

    let actions = submit(&mut app);
    assert_eq!(actions.len(), 1);
    assert_retries(&actions, &[ask]);
    assert!(!app.awaiting_input());
    assert_retries(&auth_retry_enter(&mut app), &[]);
}

/// What the host says when it asks about {call} of {tool}.
fn permission_ask(call: &str, tool: &str) -> PermissionAsk {
    PermissionAsk {
        tool_call: ToolCallId(call.into()),
        tool: tool.into(),
        raw_input: Value::Null,
        scopes: vec!["ls".into()],
        reason: None,
        project_answers: HostProjectAnswers::Saved,
    }
}

/// The host asks about {call}, under an ask named {call} too.
pub(crate) fn host_asks(app: &mut App, call: &str, tool: &str, subagent: Option<&str>) {
    let ask = AskId(call.into());
    let permission = permission_ask(call, tool);
    app.host_permission(ask, subagent.map(str::to_owned), permission);
}

#[track_caller]
fn assert_allowed(actions: &[Action], ask: &str) {
    assert!(
        matches!(
            actions,
            [Action::AnswerAsk { ask: answered, answer: PermissionAnswer::AllowOnce }]
                if answered.0 == ask
        ),
        "{ASK_NOT_ANSWERED}"
    );
}

/// Subagents run in parallel and each parks its own tool call on its own ask.
/// Every answer has to name the host's ask it settles, or that tool call
/// waits forever.
#[test]
fn concurrent_subagent_permission_requests_are_each_answered() {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;
    host_asks(&mut app, FIRST_ASK, ASKED_TOOL, Some("sub-a"));
    host_asks(&mut app, SECOND_ASK, ASKED_TOOL, Some("sub-b"));

    let first = app.update(Msg::Key(key(KeyCode::Char('y'))));
    assert_allowed(&first, FIRST_ASK);
    assert!(app.permission_prompt.is_open(), "the queued ask waits");

    let second = app.update(Msg::Key(key(KeyCode::Char('y'))));
    assert_allowed(&second, SECOND_ASK);
    assert!(!app.permission_prompt.is_open());
}

/// The host raises the asks of the session it runs, so the agent's own
/// request opens nothing, and an ask the host announces again after a
/// resubscribe shows once.
#[test]
fn only_the_hosts_ask_opens_the_prompt() {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;
    ask_permission(&mut app);
    assert!(!app.permission_prompt.is_open());

    host_asks(&mut app, FIRST_ASK, ASKED_TOOL, None);
    host_asks(&mut app, FIRST_ASK, ASKED_TOOL, None);
    let answered = app.update(Msg::Key(key(KeyCode::Char('y'))));

    assert_allowed(&answered, FIRST_ASK);
    assert!(!app.permission_prompt.is_open(), "{ASK_NOT_ANSWERED}");
}

/// Another client answered the ask on screen: it closes saying where, and
/// the guidance the user was typing for it joins the input as a draft.
#[test_case("", HALF_TYPED.to_owned() ; "into_an_empty_input")]
#[test_case(HELD_INPUT, format!("{HELD_INPUT}\n{HALF_TYPED}") ; "below_what_the_input_holds")]
fn an_ask_answered_elsewhere_keeps_what_was_typed(input: &str, kept: String) {
    let mut app = test_app();
    app.input_box.set_input(input);
    host_asks(&mut app, FIRST_ASK, ASKED_TOOL, None);
    app.update(Msg::Key(key(KeyCode::Char('n'))));
    type_keys(&mut app, HALF_TYPED);

    app.ask_resolved(&AskId(FIRST_ASK.into()), Some(ANSWERED_ELSEWHERE.into()));

    assert!(!app.permission_prompt.is_open());
    assert_eq!(app.status_bar.flash_text(), Some(ANSWERED_ELSEWHERE));
    assert_eq!(app.input_box.buffer.value(), kept);
}

fn its_answer_won(app: &mut App) {
    app.ask_resolved(&AskId(FIRST_ASK.into()), None);
}

fn another_answer_won(app: &mut App) {
    let ask = AskId(FIRST_ASK.into());
    app.ask_resolved(&ask, Some(ANSWERED_ELSEWHERE.into()));
    app.answer_lost(&ask);
}

fn refused_before_it_settled(app: &mut App) {
    let ask = AskId(FIRST_ASK.into());
    app.answer_lost(&ask);
    app.ask_resolved(&ask, Some(ANSWERED_ELSEWHERE.into()));
}

/// The tab's own answer already took the ask off the screen. When it won,
/// the ask settles quietly. When another client's answer came first, the
/// user hears theirs did not count, once, from whichever the host says
/// first: the ask settled by that client, or the refusal of the tab's.
#[test_case(its_answer_won, None ; "its_answer_won")]
#[test_case(another_answer_won, Some(ANSWERED_ELSEWHERE) ; "another_answer_won")]
#[test_case(refused_before_it_settled, Some(ANSWER_LOST) ; "refused_before_it_settled")]
fn an_ask_the_tab_answered_says_only_if_it_lost(settle: fn(&mut App), told: Option<&str>) {
    let mut app = test_app();
    host_asks(&mut app, FIRST_ASK, ASKED_TOOL, None);
    app.update(Msg::Key(key(KeyCode::Char('y'))));

    settle(&mut app);

    assert_eq!(app.status_bar.flash_text(), told);
}

/// After a catch-up the host rebuilt from its fold, an ask it no longer
/// announces was settled while the tab was away, so it leaves the prompt.
/// One it announces stays.
#[test]
fn a_rebuilt_catch_up_drops_the_asks_settled_away() {
    let mut app = test_app();
    host_asks(&mut app, FIRST_ASK, ASKED_TOOL, None);
    host_asks(&mut app, SECOND_ASK, ASKED_TOOL, None);

    app.asks_standing(&[AskId(SECOND_ASK.into())]);

    assert!(!app.permission_prompt.holds(&AskId(FIRST_ASK.into())));
    assert!(app.permission_prompt.holds(&AskId(SECOND_ASK.into())));
    assert_eq!(app.status_bar.flash_text(), None);
}

#[test]
fn a_login_lapsed_in_a_subagent_shows_in_both_chats() {
    let mut app = app_with_subagent_id("sub1");
    let ask = login_lapses(&mut app, Some("sub1"));

    assert_eq!(app.chats[1].last_message_text(), AUTH_EXPIRED_MSG);
    assert_eq!(app.chats[0].last_message_text(), AUTH_EXPIRED_MSG);
    assert!(app.awaiting_input(), "a subagent on the turn holds it");

    assert_retries(&auth_retry_enter(&mut app), &[ask]);
    assert!(!app.awaiting_input());
}

#[test]
fn cancel_clears_subagent_auth_retry() {
    let mut app = app_with_subagent_id("sub1");
    login_lapses(&mut app, Some("sub1"));

    cancel_app(&mut app);

    assert!(!app.awaiting_input());
    assert_retries(&auth_retry_enter(&mut app), &[]);
}

/// The host told of the login before it heard of the Esc.
#[test]
fn a_login_that_lapsed_as_esc_hit_is_dropped() {
    let mut app = streaming_app();
    cancel_app(&mut app);
    let count_before = app.chats[0].message_count();

    login_lapses(&mut app, None);

    assert!(!app.awaiting_input());
    assert_eq!(app.chats[0].message_count(), count_before);
    assert_retries(&auth_retry_enter(&mut app), &[]);
}

/// Output that mutates a segment already on screen, rather than appending a
/// new one, still has to be searchable. A `!` shell command does exactly this
/// and never sets `Status::Streaming`, so the status is no guide to staleness.
#[test]
fn search_reaches_output_that_lands_in_an_existing_segment() {
    const LATE_TEXT: &str = "zzarrived";

    let mut app = test_app();
    app.run_id = 1;
    app.update(agent_msg(tool_start("tool-1", "bash")));
    rendered(&mut app);
    app.update(Msg::Key(kb::SEARCH.to_key_event()));

    app.update(agent_msg(AgentEvent::ToolDone(Box::new(ToolDoneEvent {
        call: None,
        id: "tool-1".into(),
        tool: "bash".into(),
        output: Arc::new(ToolOutput::Plain(LATE_TEXT.into())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded: false,
    }))));
    rendered(&mut app);
    for c in LATE_TEXT.chars() {
        app.update(Msg::Key(key(KeyCode::Char(c))));
    }

    assert!(
        app.search_modal.current_segment_index().is_some(),
        "search must see output that landed in a segment opened before it"
    );
}

/// The messages that close a turn out land after the status has already left
/// `Streaming`, so both statuses have to reach a freshly appended segment.
#[test_case(Status::Streaming ; "mid_turn")]
#[test_case(Status::Idle      ; "after_the_turn_ended")]
fn search_reaches_output_that_lands_while_the_modal_is_open(status: Status) {
    // Nothing else in the transcript holds this string, so a hit can only come
    // from a corpus rebuilt after the modal opened.
    const LATE_TEXT: &str = "zzarrived";

    let mut app = test_app();
    app.status = status;
    app.update(Msg::Key(kb::SEARCH.to_key_event()));

    app.active_chat().push(DisplayMessage::new(
        DisplayRole::Assistant,
        LATE_TEXT.into(),
    ));
    rendered(&mut app);
    for c in LATE_TEXT.chars() {
        app.update(Msg::Key(key(KeyCode::Char(c))));
    }

    assert!(
        app.search_modal.current_segment_index().is_some(),
        "search must see the message that arrived after the modal opened"
    );
}

const SEARCH_PASTE_TEXT: &str = "zzarrived";
const PASTE_REFRESHES_THE_MATCHES: &str = "a pasted query has to find its match like a typed one";

#[test]
fn a_pasted_search_query_finds_its_match() {
    let mut app = test_app();
    app.active_chat().push(DisplayMessage::new(
        DisplayRole::Assistant,
        SEARCH_PASTE_TEXT.into(),
    ));
    rendered(&mut app);
    open_search(&mut app);

    app.update(Msg::Paste(SEARCH_PASTE_TEXT.into()));

    assert!(
        app.search_modal.current_segment_index().is_some(),
        "{PASTE_REFRESHES_THE_MATCHES}"
    );
    assert_eq!(
        app.input_box.buffer.value(),
        "",
        "{PASTE_BELONGS_TO_THE_OVERLAY}"
    );
}

#[test_case(ScrollPos { seg: 4, row: 2 }, false ; "restores_scroll_position")]
#[test_case(ScrollPos::default(),          true  ; "restores_auto_scroll")]
fn search_escape_restores_scroll(scroll: ScrollPos, auto_scroll: bool) {
    let mut app = test_app();
    app.active_chat().restore_scroll(scroll, auto_scroll);

    app.update(Msg::Key(kb::SEARCH.to_key_event()));
    app.update(Msg::Key(key(KeyCode::Esc)));

    assert!(!app.search_modal.is_open());
    assert_eq!(app.active_chat().scroll_pos(), scroll);
    assert_eq!(app.active_chat().auto_scroll(), auto_scroll);
}

#[test]
fn mcp_command_opens_picker() {
    let mut app = test_app();
    app.execute_command(cmd("/mcp"), 0);
    assert!(app.mcp_picker.is_open());
}

#[test]
fn mcp_toggle_dispatches_action() {
    let mut app = test_app();
    app.mcp_picker = McpPicker::new(
        McpSnapshotReader::from_snapshot(McpSnapshot {
            infos: vec![McpServerInfo {
                name: "test-srv".into(),
                transport_kind: "stdio",
                tool_count: 2,
                prompt_count: 0,
                status: McpServerStatus::Running,
                config_path: PathBuf::from("/tmp/config.toml"),
                url: None,
                oauth: None,
                ca_file: None,
            }],
            prompts: vec![],
            pids: vec![],
            generation: 0,
        }),
        McpConfigErrors::new(PathBuf::new()),
    );
    app.execute_command(cmd("/mcp"), 0);

    let actions = app.update(Msg::Key(key(KeyCode::Enter)));
    assert!(matches!(
        &actions[0],
        Action::ToggleMcp(name, false) if name == "test-srv"
    ));
}

#[test_case(
    |app: &mut App| { app.state.mode = Mode::Plan; app.plan_form.on_plan_ready(); },
    ""
    ; "consumed_by_plan_form"
)]
#[test_case(
    open_rewind,
    ""
    ; "routed_to_open_picker"
)]
#[test_case(
    |app: &mut App| { app.update(Msg::Key(kb::SEARCH.to_key_event())); },
    ""
    ; "routed_to_search_modal"
)]
#[test_case(
    |_: &mut App| {},
    "pasted"
    ; "falls_through_to_input"
)]
fn paste_routing(setup: fn(&mut App), expected_input: &str) {
    let mut app = test_app();
    setup(&mut app);
    app.update(Msg::Paste("pasted".into()));
    assert_eq!(app.input_box.buffer.value(), expected_input);
}

#[test_case(PlanState::None,                                   true  ; "no_plan")]
#[test_case(PlanState::Drafting(PathBuf::from("/tmp/plan.md")), false ; "plan_drafting")]
#[test_case(restored_plan("/tmp/plan.md"),                      false ; "plan_ready")]
fn open_editor(plan: PlanState, expect_flash: bool) {
    let mut app = test_app();
    let plan_path = plan.path().map(Path::to_path_buf);
    app.state.plan = plan;
    let actions = app.update(Msg::Key(kb::OPEN_EDITOR.to_key_event()));
    if expect_flash {
        assert!(actions.is_empty());
        assert_eq!(app.status_bar.flash_text().unwrap(), FLASH_NO_PLAN);
        assert!(!app.plan_form.is_visible());
    } else {
        let expected = plan_path.unwrap();
        assert!(matches!(&actions[..], [Action::OpenEditor(p)] if p == &expected));
        assert!(!app.plan_form.is_visible());
    }
}

#[test]
fn alt_o_opens_editor_for_input() {
    let mut app = test_app();
    app.input_box.buffer.insert_text("hello");
    let actions = app.update(Msg::Key(kb::EDIT_INPUT.to_key_event()));
    assert!(matches!(&actions[..], [Action::EditInputInEditor]));
}

#[test]
fn btw_empty_flashes_error() {
    let mut app = test_app();
    let actions = app.execute_command(cmd("/btw"), 0);
    assert!(actions.is_empty());
    assert_eq!(app.status_bar.flash_text().unwrap(), BTW_USAGE_MSG);
}

#[test]
fn btw_with_question_returns_action() {
    let mut app = test_app();
    let actions = app.execute_command(cmd("/btw what is rust?"), 0);
    assert!(matches!(&actions[..], [Action::Btw(q)] if q == "what is rust?"));
}

#[test]
fn btw_modal_key_routing_and_animation() {
    let mut app = test_app();
    let (tx, rx) = unbounded_channel();
    app.btw_modal.open("test", rx);

    // A pending stream is data, drained by `poll`. Only the typewriter
    // revealing the answer moves on its own.
    assert!(app.btw_modal.is_streaming());
    assert_eq!(app.btw_modal.cadence(), Cadence::IDLE);
    tx.send(BtwEvent::TextDelta("hi".into())).unwrap();
    assert_eq!(app.btw_modal.poll(), Dirty::YES);
    assert_eq!(app.btw_modal.cadence(), Cadence::SMOOTH);

    let actions = app.update(Msg::Key(key(KeyCode::Char('x'))));
    assert!(actions.is_empty());
    assert!(app.btw_modal.is_open());
    assert_eq!(app.input_box.buffer.value(), "");

    let actions = app.update(Msg::Key(key(KeyCode::Esc)));
    assert!(actions.is_empty());
    assert!(!app.btw_modal.is_open());
    assert_eq!(app.btw_modal.cadence(), Cadence::IDLE);
}

#[test]
fn overlay_zone_click_gating() {
    let mut app = test_app();
    let msg = Rect::new(0, 0, 80, 15);
    let overlay = Rect::new(10, 3, 60, 10);
    set_zone(&mut app, SelectionZone::Messages, msg);
    set_zone(&mut app, SelectionZone::Overlay, overlay);
    app.help_modal.toggle();

    app.update(mouse_event(MouseEventKind::Down(MouseButton::Left), 5, 1));
    assert!(app.selection_state.is_none());

    app.update(mouse_event(MouseEventKind::Down(MouseButton::Left), 20, 5));
    let state = app.selection_state.as_ref().unwrap();
    assert_eq!(state.sel().zone, SelectionZone::Overlay);
}

fn streaming_app_with_history() -> App {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;
    let history = vec![
        Message::user("hello".into()),
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: "world".into(),
            }],
            ..Default::default()
        },
    ];
    app.shared_history = Some(Arc::new(ArcSwap::from_pointee(
        maki_agent::HistorySnapshot::new(history),
    )));
    app
}

/// The stale event is dropped, yet the cancelled turn still reaches disk: the
/// next frame's checkpoint syncs the mirror whatever event arrived.
#[test_case(done() ; "stale_done")]
#[test_case(
    agent_error("timeout") ; "stale_error"
)]
fn checkpoint_after_cancel_persists_the_cancelled_turn(event: AgentEvent) {
    let mut app = streaming_app_with_history();
    let old_run_id = app.run_id;
    cancel_app(&mut app);
    assert_ne!(app.run_id, old_run_id);
    assert!(app.state.session.messages().is_empty());

    app.update(agent_msg_with_run_id(event, old_run_id));
    app.checkpoint();
    assert_eq!(app.state.session.messages().len(), 2);
}

#[test]
fn parent_done_reconciles_unresolved_children_and_tools() {
    let mut app = streaming_app_with_history();
    app.update(agent_msg(tool_start("task1", "task")));
    app.update(subagent_msg(
        tool_start("child-tool", "read"),
        "task1",
        Some("research"),
    ));
    let buf = Arc::new(maki_agent::SharedBuf::new());
    app.update(subagent_msg(
        AgentEvent::LiveToolBuf {
            id: "child-tool".into(),
            body: buf,
        },
        "task1",
        None,
    ));

    app.update(done_event());

    assert!(app.chats[1].is_finished());
    assert_eq!(app.chats[0].in_progress_count(), 0);
    assert_eq!(app.chats[1].in_progress_count(), 0);
    assert!(
        app.chats[0]
            .last_message_text()
            .contains(MISSING_TOOL_COMPLETION)
    );
    app.checkpoint();
    assert_eq!(app.state.session.subagents().len(), 1);
    assert_eq!(app.state.session.messages().len(), 2);
    assert!(app.state.session.tool_outputs().is_empty());
    assert_eq!(app.cadence(), Cadence::IDLE);
}

#[test]
fn parent_error_refreshes_picker_and_persists_every_child() {
    let mut app = streaming_app_with_history();
    app.update(subagent_msg_with_model(
        AgentEvent::TextDelta { text: "one".into() },
        "task1",
        "first",
        "model-a",
    ));
    finish_subagent(&mut app, "task1", false);
    app.update(subagent_msg_with_model(
        AgentEvent::TextDelta { text: "two".into() },
        "task2",
        "second",
        "model-b",
    ));
    app.update(subagent_msg_with_model(
        AgentEvent::TextDelta {
            text: "three".into(),
        },
        "task3",
        "third",
        "model-c",
    ));
    finish_subagent(&mut app, "task3", false);

    app.update(agent_msg(agent_error(AGENT_ERROR_MSG)));

    app.checkpoint();
    let saved: Vec<_> = app
        .state
        .session
        .subagents()
        .iter()
        .map(|subagent| {
            (
                subagent.tool_use_id.as_str(),
                subagent.name.as_str(),
                subagent.model.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        saved,
        vec![
            ("task1", "first", Some("model-a")),
            ("task2", "second", Some("model-b")),
            ("task3", "third", Some("model-c")),
        ]
    );
}

#[test]
fn a_shell_line_outlives_the_run_beside_it() {
    let mut app = streaming_app_with_history();
    start_shell(&mut app);

    app.update(done_event());
    assert_eq!(app.chats[0].in_progress_count(), 1);

    end_shell(&mut app);
    assert_eq!(app.chats[0].in_progress_count(), 0);
}

const PLUGIN_ITEM_ID: &str = "monitor:1";
const PLUGIN_ITEM_LABEL: &str = "monitor";
const PLUGIN_ITEM_TITLE: &str = "watch tests";
const AGENT_TOOL_ID: &str = "agent-tool";

fn running_plugin_item() -> ChatItem {
    ChatItem {
        id: PLUGIN_ITEM_ID.into(),
        label: PLUGIN_ITEM_LABEL.into(),
        title: PLUGIN_ITEM_TITLE.into(),
        status: ChatItemStatus::Running,
        detail: None,
    }
}

fn tool_message<'a>(
    chat: &'a crate::chat::Chat,
    id: &str,
) -> Option<&'a crate::components::DisplayMessage> {
    (0..chat.message_count()).find_map(|index| {
        let msg = chat.message_at(index)?;
        match &msg.role {
            DisplayRole::Tool(tool) if tool.id == id => Some(msg),
            _ => None,
        }
    })
}

fn plugin_item(chat: &crate::chat::Chat) -> Option<&crate::components::DisplayMessage> {
    (0..chat.message_count()).find_map(|index| {
        let msg = chat.message_at(index)?;
        match &msg.role {
            DisplayRole::PluginItem(_) => Some(msg),
            _ => None,
        }
    })
}

fn start_running_item_and_agent_tool(app: &mut App) {
    app.handle_chat_item(&running_plugin_item());
    app.update(agent_msg(tool_start(AGENT_TOOL_ID, "read")));
}

#[test]
fn a_running_chat_item_survives_the_turn_that_started_it() {
    let mut app = streaming_app_with_history();
    start_running_item_and_agent_tool(&mut app);

    app.update(done_event());

    let item = plugin_item(&app.chats[0]).expect("the item stays");
    let DisplayRole::PluginItem(role) = &item.role else {
        panic!("a chat item is its own row");
    };
    assert_eq!(role.status, ChatItemStatus::Running);
    assert_eq!(item.text, PLUGIN_ITEM_TITLE);
    let agent = tool_message(&app.chats[0], AGENT_TOOL_ID).expect("the agent tool stays");
    assert!(
        agent.text.contains(MISSING_TOOL_COMPLETION),
        "the agent's own tool is still settled"
    );
}

#[test]
fn a_running_chat_item_survives_esc() {
    let mut app = streaming_app_with_history();
    start_running_item_and_agent_tool(&mut app);

    cancel_app(&mut app);

    let item = plugin_item(&app.chats[0]).expect("the item stays");
    let DisplayRole::PluginItem(role) = &item.role else {
        panic!("a chat item is its own row");
    };
    assert_eq!(role.status, ChatItemStatus::Running);
    assert_eq!(item.text, PLUGIN_ITEM_TITLE);
    let agent = tool_message(&app.chats[0], AGENT_TOOL_ID).expect("the agent tool stays");
    let DisplayRole::Tool(role) = &agent.role else {
        panic!("the agent tool stays a tool row");
    };
    assert_eq!(role.status, ToolStatus::Error);
}

/// A plugin item is not a tool call, so it draws its own row: its label, its
/// title, and a marker of its own.
#[test]
fn a_chat_item_draws_its_own_row() {
    let mut app = streaming_app_with_history();
    app.handle_chat_item(&running_plugin_item());

    let text = rendered(&mut app);
    assert!(text.contains(PLUGIN_ITEM_TITLE), "{text}");
    assert!(text.contains(PLUGIN_ITEM_LABEL), "{text}");
}

#[test]
fn active_shell_survives_agent_error_while_agent_and_child_tools_fail() {
    let mut app = streaming_app_with_history();
    start_shell(&mut app);
    app.update(agent_msg(tool_start("agent-tool", "read")));
    start_subagent(&mut app, "task1", "research");
    app.update(subagent_msg(
        tool_start("child-tool", "read"),
        "task1",
        Some("research"),
    ));

    app.update(agent_msg(agent_error("provider overloaded")));

    assert_eq!(app.chats[0].in_progress_count(), 1);
    assert_eq!(app.chats[1].in_progress_count(), 0);
    assert!(app.chats[1].is_finished());

    end_shell(&mut app);
    assert_eq!(app.chats[0].in_progress_count(), 0);
}

#[test]
fn main_shell_exclusion_does_not_protect_same_id_in_child_chat() {
    let mut app = streaming_app_with_history();
    start_shell(&mut app);
    start_subagent(&mut app, "task1", "research");
    app.update(subagent_msg(
        tool_start(SHELL_ID, "read"),
        "task1",
        Some("research"),
    ));

    app.update(done_event());

    assert_eq!(app.chats[0].in_progress_count(), 1);
    assert_eq!(app.chats[1].in_progress_count(), 0);
    assert!(app.chats[1].is_finished());
}

#[test]
fn error_event_matching_run_id_saves_session_and_queued_messages() {
    let mut app = streaming_app_with_history();
    app.queue_and_notify(queued_msg("next"));

    app.update(agent_msg(agent_error(AGENT_ERROR_MSG)));
    app.checkpoint();

    assert_eq!(app.state.session.messages().len(), 2);
    assert_eq!(app.state.session.meta.queued_messages, ["next"]);
    assert!(app.queue.is_empty());

    assert_eq!(app.state.session.meta.queued_messages, ["next"]);

    type_and_submit(&mut app, "replacement");
    app.checkpoint();
    assert!(app.state.session.meta.queued_messages.is_empty());
}

#[test]
fn flush_restored_queue_drops_recovery_snapshot() {
    let mut app = streaming_app_with_history();
    app.queue_and_notify(queued_msg("next"));
    app.update(agent_msg(agent_error(AGENT_ERROR_MSG)));
    app.checkpoint();
    assert_eq!(app.state.session.meta.queued_messages, ["next"]);

    app.flush_restored_queue();
    app.checkpoint();
    assert_eq!(app.state.session.meta.queued_messages, ["next"]);
    assert!(app.recoverable_queue.is_empty());

    app.queue.clear();
    app.checkpoint();
    assert!(app.state.session.meta.queued_messages.is_empty());
}

// --- Plan form integration tests ---

fn implement_msg(app: &App, parallel: bool) -> String {
    let path = app.state.plan.path().unwrap().display();
    if parallel {
        format!("{IMPLEMENT_MSG_PREFIX} at `{path}`. {IMPLEMENT_PARALLEL_HINT}")
    } else {
        format!("{IMPLEMENT_MSG_PREFIX} at `{path}`.")
    }
}

/// Puts {app} in plan mode on a plan file holding {content}, which lives as
/// long as the returned dir.
pub(crate) fn draft_plan(app: &mut App, content: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(PLAN_FILE_NAME);
    fs::write(&path, content).unwrap();
    app.state.mode = Mode::Plan;
    app.state.plan = PlanState::Drafting(path);
    dir
}

fn rewrite_plan(app: &App, content: &str) {
    fs::write(app.state.plan.path().unwrap(), content).unwrap();
}

/// What a resumed session brings back: ready, but never shown in this
/// transcript.
fn restored_plan(path: impl Into<PathBuf>) -> PlanState {
    PlanState::Ready {
        path: path.into(),
        revision: None,
    }
}

/// The main turn ends and nothing is queued behind it.
fn drain_turn(app: &mut App) {
    app.status = Status::Streaming;
    app.run_id = 1;
    end_turn(app);
    app.on_queue_drained();
}

/// A plan offered at the end of its turn, with the form open on it.
fn plan_app() -> (TempDir, App) {
    let mut app = test_app();
    let dir = draft_plan(&mut app, PLAN_V1);
    drain_turn(&mut app);
    (dir, app)
}

/// The paths of the `PlanReady` events fired since the last call.
fn plan_ready_paths(probe: &RequestProbe) -> Vec<String> {
    iter::from_fn(|| probe.try_recv_autocmd())
        .filter(|(event, _)| event == PLAN_READY_EVENT)
        .filter_map(|(_, data)| data["path"].as_str().map(str::to_owned))
        .collect()
}

/// The plan bodies the main transcript shows, oldest first.
fn plan_cards(app: &App) -> Vec<&str> {
    let chat = &app.chats[MAIN_CHAT];
    (0..chat.message_count())
        .filter_map(|index| chat.message_at(index))
        .filter(|message| message.plan_path.is_some())
        .map(|message| message.text.as_str())
        .collect()
}
#[test_case(1, Mode::Build, true,  true  ; "clear_and_implement")]
#[test_case(2, Mode::Build, false, true  ; "implement_keeps_context")]
fn plan_form_menu_options(
    downs: usize,
    expected_mode: Mode,
    has_new_session: bool,
    has_send_message: bool,
) {
    let (_dir, mut app) = plan_app();
    assert!(app.plan_form.is_visible());
    let expected_msg = implement_msg(&app, PlanForm::new().parallel());

    for _ in 0..downs {
        app.update(Msg::Key(key(KeyCode::Down)));
    }
    let actions = app.update(Msg::Key(key(KeyCode::Enter)));
    assert!(!app.plan_form.is_visible());
    assert_eq!(app.state.mode, expected_mode);
    assert_eq!(app.state.plan, PlanState::None);
    assert_eq!(
        actions.iter().any(|a| matches!(a, Action::NewSession(_))),
        has_new_session
    );
    assert_eq!(
        actions
            .iter()
            .any(|a| matches!(a, Action::SendMessage(i) if i.message == expected_msg)),
        has_send_message
    );
}

#[test]
fn plan_form_implement_toggled_parallel() {
    let (_dir, mut app) = plan_app();
    let expected_msg = implement_msg(&app, !PlanForm::new().parallel());
    app.update(Msg::Key(key(KeyCode::Char(' '))));
    app.update(Msg::Key(key(KeyCode::Down)));
    app.update(Msg::Key(key(KeyCode::Down)));
    let actions = app.update(Msg::Key(key(KeyCode::Enter)));
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::SendMessage(i) if i.message == expected_msg))
    );
}

#[test]
fn plan_form_open_editor() {
    let (_dir, mut app) = plan_app();

    let actions = app.update(Msg::Key(kb::OPEN_EDITOR.to_key_event()));
    assert!(app.plan_form.is_visible());
    assert!(
        matches!(&actions[..], [Action::OpenEditor(p)] if app.state.plan.path() == Some(p.as_path()))
    );
}

#[test]
fn ctrl_t_toggles_plan_form_in_plan_mode() {
    let (_dir, mut app) = plan_app();
    assert!(app.plan_form.is_visible());

    app.update(Msg::Key(kb::PLAN_TOGGLE.to_key_event()));
    assert!(!app.plan_form.is_visible());

    app.update(Msg::Key(kb::PLAN_TOGGLE.to_key_event()));
    assert!(app.plan_form.is_visible());
}

/// Esc in the middle of a turn leaves a plan nobody has seen. `<C-t>` shows
/// it without paying for another model turn, and says so when there is no
/// plan file.
#[test_case(true  ; "a_plan_left_by_a_cancelled_turn")]
#[test_case(false ; "no_plan_file")]
fn ctrl_t_offers_the_plan_on_disk(written: bool) {
    let mut app = test_app();
    let _dir = draft_plan(&mut app, PLAN_V1);
    if !written {
        fs::remove_file(app.state.plan.path().unwrap()).unwrap();
    }

    app.update(Msg::Key(kb::PLAN_TOGGLE.to_key_event()));

    assert_eq!(app.plan_form.is_visible(), written);
    assert_eq!(app.state.plan.is_ready(), written);
    assert_eq!(
        app.status_bar.flash_text(),
        (!written).then_some(FLASH_NO_PLAN)
    );
}

/// The plan may still change while a turn runs, so the form steps aside and
/// the toggle does nothing until the turn ends.
#[test]
fn the_plan_form_waits_out_a_running_turn() {
    let (_dir, mut app) = plan_app();
    app.status = Status::Streaming;
    assert!(!app.plan_form_active());

    app.update(Msg::Key(kb::PLAN_TOGGLE.to_key_event()));
    app.status = Status::Idle;

    assert!(app.plan_form_active());
}

/// With the context kept, the plan the user just read sits right above, so
/// it is printed again only if it changed. A cleared session starts empty and
/// gets its own copy.
#[test_case(2, None,          &[PLAN_V1]          ; "implement_keeps_the_offered_copy")]
#[test_case(2, Some(PLAN_V2), &[PLAN_V1, PLAN_V2] ; "an_edited_plan_is_shown_again")]
#[test_case(1, None,          &[PLAN_V1]          ; "a_cleared_session_gets_its_own_copy")]
fn implementing_shows_the_plan_it_builds(downs: usize, edit: Option<&str>, cards: &[&str]) {
    let (_dir, mut app) = plan_app();
    if let Some(content) = edit {
        rewrite_plan(&app, content);
    }

    for _ in 0..downs {
        app.update(Msg::Key(key(KeyCode::Down)));
    }
    app.update(Msg::Key(key(KeyCode::Enter)));

    assert_eq!(app.state.mode, Mode::Build);
    assert_eq!(plan_cards(&app), cards);
}

/// Picking a plugin row closes the form, but the user still saw the plan. So
/// a kept Implement does not print it again, and a turn that leaves it alone
/// does not show it again.
#[test_case(maki_lua::PlanRowAction::Implement ; "implement")]
#[test_case(maki_lua::PlanRowAction::Refine    ; "refine")]
fn a_plugin_row_pick_keeps_the_offered_revision(then: maki_lua::PlanRowAction) {
    let (_dir, mut app) = plan_app();
    let probe = probe_events(&mut app);
    app.handle_plan_form_action(PlanFormAction::Plugin {
        row: 0,
        generation: PLAN_MENU_GENERATION,
        then: Some(then),
    });
    let (tx, rx) = oneshot::channel();
    app.plan_answers
        .action
        .as_mut()
        .expect("the pick waits on its handler")
        .answer = rx;
    tx.send(PlanActionOutcome::Proceed).unwrap();
    let _ = app.tick();

    drain_turn(&mut app);

    assert_eq!(plan_cards(&app), [PLAN_V1]);
    assert!(plan_ready_paths(&probe).is_empty());
    assert!(!app.plan_form.is_visible());
}

/// A plan deleted after it was shown must change nothing, above all not clear
/// the session that wrote it.
#[test_case(1 ; "clear_and_implement")]
#[test_case(2 ; "implement")]
fn implementing_a_vanished_plan_changes_nothing(downs: usize) {
    let (_dir, mut app) = plan_app();
    let session = app.state.session.id;
    fs::remove_file(app.state.plan.path().unwrap()).unwrap();

    for _ in 0..downs {
        app.update(Msg::Key(key(KeyCode::Down)));
    }
    let actions = app.update(Msg::Key(key(KeyCode::Enter)));

    assert!(actions.is_empty());
    assert_eq!(app.status_bar.flash_text(), Some(FLASH_NO_PLAN));
    assert_eq!(app.state.mode, Mode::Plan);
    assert!(app.state.plan.is_ready());
    assert_eq!(app.state.session.id, session);
}

const TAB_TOOK_THE_OWNER_BELOW: &str =
    "Tab passes through the plan form to whatever answers it below the form";
const TAB_LEFT_THE_MODE_ALONE: &str = "a Tab the focused window took does not toggle the plan mode";
const PALETTE_QUERY: &str = "/n";
const TAB_REACHED_THE_PALETTE: &str =
    "Tab belongs to the owner below the plan form, not to the command palette under it";

/// The plan form is non-modal and lets only Tab through, to the owner under
/// it. When that is the chat, its palette for a `/` command hidden behind the
/// form stays out of it.
#[test]
fn tab_passes_through_the_plan_form_to_the_chat() {
    let mut app = test_app();
    type_text(&mut app, PALETTE_QUERY);
    assert!(palette_open(&mut app));
    open_plan_form(&mut app);

    press(&mut app, KeyCode::Tab);

    assert_eq!(app.state.mode, Mode::Build, "{TAB_TOOK_THE_OWNER_BELOW}");
    assert_eq!(
        app.input_box.buffer.value(),
        PALETTE_QUERY,
        "{TAB_REACHED_THE_PALETTE}"
    );
}

/// A Tab that skipped to the chat would complete `/n` in the input. The mode
/// stays Plan either way, so the test asserts the input.
#[test_case(open_help as fn(&mut App) ; "help_modal")]
#[test_case(open_usage                ; "usage_modal")]
#[test_case(open_btw                  ; "btw_modal")]
#[test_case(open_search               ; "search_modal")]
#[test_case(focus_queue               ; "queue_focus")]
#[test_case(open_model_picker         ; "model_picker")]
fn tab_through_the_plan_form_never_reaches_the_palette_behind_an_owner(below: fn(&mut App)) {
    let mut app = test_app();
    type_text(&mut app, PALETTE_QUERY);
    assert!(palette_open(&mut app));
    below(&mut app);
    open_plan_form(&mut app);

    press(&mut app, KeyCode::Tab);

    assert_eq!(
        app.input_box.buffer.value(),
        PALETTE_QUERY,
        "{TAB_REACHED_THE_PALETTE}"
    );
}

#[test]
fn tab_passes_through_the_plan_form_to_a_focused_window() {
    let mut app = test_app();
    let (mut events, _cmd_tx) = open_window(&mut app, &Arc::new(SharedBuf::new()), true, WINDOW_Z);
    open_plan_form(&mut app);

    press(&mut app, KeyCode::Tab);

    assert!(took_a_key(&mut events), "{TAB_TOOK_THE_OWNER_BELOW}");
    assert_eq!(app.state.mode, Mode::Plan, "{TAB_LEFT_THE_MODE_ALONE}");
}

fn probe_events(app: &mut App) -> RequestProbe {
    let (handle, probe) = probed_event_handle();
    app.lua_event_handle = handle;
    probe
}

/// The plugin-boundary identity of a press a test names by code, which is how
/// the host sees it once [`Key::from_event`] has normalized it.
fn plugin_key(code: KeyCode, modifiers: KeyModifiers) -> Key {
    Key::from_event(KeyEvent::new(code, modifiers)).expect(EXPECT_NAMEABLE)
}

const EVERY_MODE: &[InputMode] = &[InputMode::Normal, InputMode::Insert];
const INSERT: &[InputMode] = &[InputMode::Insert];
const NORMAL: &[InputMode] = &[InputMode::Normal];

/// Who binds the key, in which modes, and for which buffer. `None` is global.
type Bind<'a> = (&'a str, &'a [InputMode], Option<&'a Arc<SharedBuf>>);

fn bind_all(app: &mut App, key: Key, binds: &[Bind]) -> RequestProbe {
    let binds: Vec<TestBinding> = binds
        .iter()
        .map(|&(plugin, modes, buffer)| TestBinding {
            plugin,
            modes,
            key,
            buffer,
        })
        .collect();
    app.keymap_reader = keymap_reader_from(&binds);
    probe_events(app)
}

fn install_binding(app: &mut App, modes: &[InputMode], key: Key) -> RequestProbe {
    bind_all(app, key, &[(GLOBAL_PLUGIN, modes, None)])
}

fn install_override(app: &mut App, code: KeyCode, modifiers: KeyModifiers) -> RequestProbe {
    install_binding(app, EVERY_MODE, plugin_key(code, modifiers))
}

/// A vim plugin binds plain letters in normal mode. If those fired while
/// typing, nobody could type a `j` anymore.
#[test]
fn a_normal_binding_rests_while_typing_and_fires_in_normal_mode() {
    let mut app = test_app();
    let probe = install_binding(
        &mut app,
        NORMAL,
        plugin_key(KeyCode::Char('j'), KeyModifiers::NONE),
    );

    app.update(Msg::Key(key(KeyCode::Char('j'))));
    assert!(
        probe.try_recv_keybind().is_none(),
        "{OVERRIDE_NOT_DISPATCHED}"
    );
    assert_eq!(app.input_box.buffer.value(), "j");

    set_mode(&app.keymap_reader, InputMode::Normal);
    app.update(Msg::Key(key(KeyCode::Char('j'))));
    assert!(probe.try_recv_keybind().is_some(), "{OVERRIDE_DISPATCHED}");
    assert_eq!(app.input_box.buffer.value(), "j");
}

/// {bound} lists the modes a plugin binds `<C-h>` in. The app is in insert
/// mode, so a normal mode binding is not active.
#[test_case(KeyCode::Char('h'), KeyModifiers::CONTROL, &[], KeyCode::Backspace, KeyModifiers::NONE ; "ctrl_h_is_backspace")]
#[test_case(KeyCode::Char('h'), KeyModifiers::CONTROL, INSERT, KeyCode::Char('h'), KeyModifiers::CONTROL ; "bound_ctrl_h_stays")]
#[test_case(KeyCode::Char('h'), KeyModifiers::CONTROL, NORMAL, KeyCode::Backspace, KeyModifiers::NONE ; "ctrl_h_bound_in_another_mode_is_backspace")]
#[test_case(KeyCode::Char('h'), KeyModifiers::CONTROL.union(KeyModifiers::ALT), INSERT, KeyCode::Backspace, KeyModifiers::ALT ; "ctrl_alt_h_is_alt_backspace")]
#[test_case(KeyCode::Char('h'), KeyModifiers::NONE, &[], KeyCode::Char('h'), KeyModifiers::NONE ; "plain_h_untouched")]
#[test_case(KeyCode::Char('h'), KeyModifiers::CONTROL.union(KeyModifiers::SHIFT), &[], KeyCode::Char('h'), KeyModifiers::CONTROL.union(KeyModifiers::SHIFT) ; "ctrl_shift_h_untouched")]
#[test_case(KeyCode::Char('g'), KeyModifiers::CONTROL, &[], KeyCode::Char('g'), KeyModifiers::CONTROL ; "other_ctrl_untouched")]
fn backspace_unless_bound_cases(
    code: KeyCode,
    modifiers: KeyModifiers,
    bound: &[InputMode],
    want_code: KeyCode,
    want_modifiers: KeyModifiers,
) {
    let mut app = test_app();
    let ctrl_h = plugin_key(KeyCode::Char('h'), KeyModifiers::CONTROL);
    let _probe = install_binding(&mut app, bound, ctrl_h);

    let got = app.backspace_unless_bound(KeyEvent::new(code, modifiers));
    assert_eq!((got.code, got.modifiers), (want_code, want_modifiers));
}

fn type_keys(app: &mut App, text: &str) {
    for c in text.chars() {
        app.update(Msg::Key(key(KeyCode::Char(c))));
    }
}

/// Typed key by key, so the undo keys have something to take back.
fn app_in_normal_mode(text: &str) -> App {
    let mut app = test_app();
    type_keys(&mut app, text);
    set_mode(&app.keymap_reader, InputMode::Normal);
    app
}

/// Normal mode belongs to a vim plugin. A key it leaves unbound has to land
/// nowhere, not in the text.
#[test_case(key(KeyCode::Char('x'))                                   ; "typing")]
#[test_case(key(KeyCode::Backspace)                                   ; "backspace")]
#[test_case(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL)  ; "ctrl_w")]
#[test_case(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)        ; "shift_enter")]
#[test_case(kb::UNDO.to_key_event()                                   ; "alt_z")]
#[test_case(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::SUPER)    ; "cmd_z")]
fn normal_mode_never_edits(edit: KeyEvent) {
    let mut app = app_in_normal_mode(NORMAL_MODE_TEXT);
    app.update(Msg::Key(edit));
    assert_eq!(app.input_box.buffer.value(), NORMAL_MODE_TEXT);
}

/// The text ends in `\`, which would make `Enter` start a new line while
/// typing. In normal mode nothing types, so `Enter` sends.
#[test]
fn normal_mode_still_moves_pastes_and_sends() {
    let mut app = app_in_normal_mode(NORMAL_MODE_TEXT);

    app.update(Msg::Key(key(KeyCode::Home)));
    assert_eq!(app.input_box.buffer.cursor_byte(), 0);
    app.update(Msg::Paste(PASTED.into()));
    assert_eq!(
        app.input_box.buffer.value(),
        format!("{PASTED}{NORMAL_MODE_TEXT}")
    );
    app.update(Msg::Key(key(KeyCode::End)));
    app.update(Msg::Key(key(KeyCode::Enter)));
    assert!(app.input_box.buffer.is_empty(), "Enter sends");
}

/// Every `ModeChanged` the event loop would fire now, as `[old, new]`.
fn mode_changes(app: &App, announced: &mut InputMode, probe: &RequestProbe) -> Vec<[String; 2]> {
    app.announce_mode(announced);
    iter::from_fn(|| probe.try_recv_autocmd())
        .filter(|(event, _)| event == MODE_CHANGED_EVENT)
        .map(|(_, data)| ["old_mode", "new_mode"].map(|f| data[f].as_str().unwrap().to_owned()))
        .collect()
}

/// A mode indicator is drawn from `ModeChanged` alone, so it has to fire when
/// a plugin switches, when a modal takes the keyboard and when it gives it
/// back. A switch the user cannot see, like a plugin going back to insert
/// mode under an open modal, stays quiet.
#[test]
fn mode_changed_fires_on_real_changes_only() {
    let mut app = test_app();
    let probe = probe_events(&mut app);
    let mut announced = InputMode::Insert;
    let mut changes = |app: &App| mode_changes(app, &mut announced, &probe);
    let (n, i) = (InputMode::Normal.letter(), InputMode::Insert.letter());

    set_mode(&app.keymap_reader, InputMode::Normal);
    assert_eq!(changes(&app), [[i, n]], "a plugin switched");
    app.run_builtin(BuiltinAction::Help);
    assert!(changes(&app).is_empty(), "already normal");
    set_mode(&app.keymap_reader, InputMode::Insert);
    assert!(changes(&app).is_empty(), "the modal still has the keyboard");
    app.run_builtin(BuiltinAction::Help);
    assert_eq!(changes(&app), [[n, i]], "the modal gave the keyboard back");
    app.run_builtin(BuiltinAction::Help);
    assert_eq!(changes(&app), [[i, n]], "a modal took the keyboard");
}

/// An app where a plugin binds {code} in insert mode.
fn app_binding(code: KeyCode) -> (App, RequestProbe) {
    let mut app = test_app();
    let probe = install_binding(&mut app, INSERT, plugin_key(code, KeyModifiers::NONE));
    (app, probe)
}

/// Presses the bound {code} and takes the ticket the Lua thread would run,
/// so the test can play the handler and report it done.
fn press_bound(app: &mut App, probe: &RequestProbe, code: KeyCode) -> KeybindTicket {
    app.update(Msg::Key(key(code)));
    probe.try_recv_ticket().expect(OVERRIDE_DISPATCHED)
}

/// The `dd` typed right after a vim `<Esc>` has to wait for the switch to
/// normal mode, or it lands in the text as two letters.
#[test]
fn keys_typed_behind_a_mode_switch_land_in_the_new_mode() {
    let (mut app, probe) = app_binding(KeyCode::Esc);

    let esc = press_bound(&mut app, &probe, KeyCode::Esc);
    type_keys(&mut app, "dd");
    set_mode(&app.keymap_reader, InputMode::Normal);
    app.keybind_done(esc.id());

    assert_eq!(app.input_box.buffer.value(), "");
}

const COMPLETED_WORD: &str = "@src/ma";
const COMPLETION: &str = "@src/main.rs";

/// The accept is planned against the input at the press. If the `x` typed
/// right after it went in first, the input version would move on and the
/// accept would be refused.
#[test]
fn a_completion_tab_lands_before_the_key_typed_after_it() {
    let (mut app, probe) = app_binding(KeyCode::Tab);
    type_keys(&mut app, COMPLETED_WORD);

    let mut tab = press_bound(&mut app, &probe, KeyCode::Tab);
    type_keys(&mut app, "x");
    let seen = serde_json::json!(tab.take_input().expect("the ticket carries the input"));
    let accept = edit_planned_on(&seen, 0, COMPLETED_WORD.len(), COMPLETION);
    apply_edit(&mut app, accept).expect("nothing was typed over the word");
    app.keybind_done(tab.id());

    assert_eq!(app.input_box.buffer.value(), format!("{COMPLETION}x"));
}

/// A handler that opens a picker may not return until the user closes it,
/// so the held keys have to follow the keyboard there.
#[test]
fn held_keys_follow_the_keyboard_to_a_picker() {
    let (mut app, probe) = app_binding(KeyCode::Tab);

    press_bound(&mut app, &probe, KeyCode::Tab);
    app.run_builtin(BuiltinAction::FilePicker);
    app.update(Msg::Key(key(KeyCode::Esc)));
    let _ = app.tick();

    assert!(
        !app.file_picker.is_open(),
        "the held Esc reached the picker"
    );
    assert_ne!(app.status_bar.flash_text(), Some(HELD_KEYS_DROPPED));
}

/// A modal answers on a single key, so the held keys typed before it opened
/// must not reach it, whether something else or the handler opened it.
#[test_case(open_alert as fn(&mut App) ; "an_alert")]
#[test_case(open_help                  ; "help_the_handler_opened")]
fn held_keys_never_reach_a_modal_that_opened_while_they_waited(open: fn(&mut App)) {
    let (mut app, probe) = app_binding(KeyCode::Tab);

    let tab = press_bound(&mut app, &probe, KeyCode::Tab);
    app.update(Msg::Key(key(KeyCode::Esc)));
    open(&mut app);
    app.keybind_done(tab.id());

    assert!(app.has_modal_overlay(), "the held Esc closed the modal");
    assert_eq!(app.status_bar.flash_text(), Some(HELD_KEYS_DROPPED));
}

/// An Enter that met an input changed under it: nothing sent, the input
/// left as {left}, and a flash saying to press Enter again.
fn assert_unsent(app: &App, actions: &[Action], left: &str) {
    assert!(actions.is_empty());
    assert_eq!(app.status_bar.flash_text(), Some(INPUT_CHANGED_UNSENT));
    assert_eq!(app.input_box.buffer.value(), left);
}

/// The host tells the start of a run ahead of all that happens in it. An end without one
/// opens its run late, and that forgets a result told before.
fn start_turn(app: &mut App) {
    let origin = RunOrigin::Prompt {
        input: app.run_id,
        text: HELD_INPUT.into(),
    };
    app.update(agent_msg(AgentEvent::RunStarted { origin }));
}

/// The agent's own request, which the host raises as its ask.
fn ask_permission(app: &mut App) {
    app.update(agent_msg(AgentEvent::PermissionRequest {
        id: FIRST_ASK.into(),
        tool: ToolKey::native("bash"),
        scopes: vec!["ls".into()],
        reason: None,
    }));
}

const ASK_REASON: &str = "plugin wants a human to look";

#[test]
fn permission_request_reason_reaches_the_prompt() {
    let mut app = test_app();
    let mut permission = permission_ask(FIRST_ASK, ASKED_TOOL);
    permission.reason = Some(ASK_REASON.into());
    app.host_permission(AskId(FIRST_ASK.into()), None, permission);

    assert!(app.permission_prompt.is_asking(FIRST_ASK));
    assert!(rendered(&mut app).contains(ASK_REASON));
}

pub(crate) fn open_question_float(app: &mut App) {
    let config = maki_lua::FloatConfig {
        needs_input: true,
        ..maki_lua::FloatConfig::default()
    };
    let (event_tx, _event_rx) = unbounded_channel::<maki_lua::WinEvent>();
    let (_cmd_tx, cmd_rx) = unbounded_channel::<maki_lua::WinCommand>();
    let buf = Arc::new(maki_agent::SharedBuf::new());
    app.float_mgr.open(buf, config, true, event_tx, cmd_rx);
}

fn open_plan_form(app: &mut App) {
    app.state.mode = Mode::Plan;
    app.plan_form.on_plan_ready();
}

/// The `y` was typed before the agent asked, so it must not approve the
/// call. That holds whether the handler finishes or the prompt taking the
/// keyboard lets the keys go first. A plan form that already waited on the
/// user makes the keyboard look the same before and after the prompt opens
/// in front of it, and the `y` still was not typed at that prompt.
#[test_case(|_| {}, true         ; "when_the_handler_is_done")]
#[test_case(|_| {}, false        ; "when_the_prompt_takes_the_keyboard")]
#[test_case(open_plan_form, true ; "over_another_prompt")]
fn held_keys_never_answer_a_prompt_that_opened_while_they_waited(
    setup: fn(&mut App),
    handler_done: bool,
) {
    let mut app = test_app();
    let probe = install_override(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    setup(&mut app);
    start_turn(&mut app);

    let tab = press_bound(&mut app, &probe, KeyCode::Tab);
    type_keys(&mut app, "y");
    host_asks(&mut app, FIRST_ASK, ASKED_TOOL, None);
    let replayed = if handler_done {
        app.keybind_done(tab.id())
    } else {
        let _ = app.tick();
        Vec::new()
    };

    let answered = replayed
        .iter()
        .any(|action| matches!(action, Action::AnswerAsk { .. }));
    assert!(app.permission_prompt.is_open(), "{HELD_Y_ANSWERED}");
    assert!(!answered, "{HELD_Y_ANSWERED}");
    assert_eq!(app.status_bar.flash_text(), Some(HELD_KEYS_DROPPED));
}

/// The plan form closed and opened again while the keys waited leaves the
/// same prompts up, yet it is not the form they were typed at.
#[test]
fn held_keys_never_reach_a_plan_form_opened_again() {
    let (_dir, mut app) = plan_app();
    let probe = install_override(&mut app, KeyCode::Tab, KeyModifiers::NONE);

    let tab = press_bound(&mut app, &probe, KeyCode::Tab);
    app.update(Msg::Key(key(KeyCode::Esc)));
    app.run_builtin(BuiltinAction::PlanToggle);
    app.run_builtin(BuiltinAction::PlanToggle);
    app.keybind_done(tab.id());

    assert!(app.plan_form.is_visible(), "the held Esc closed the form");
    assert_eq!(app.status_bar.flash_text(), Some(HELD_KEYS_DROPPED));
}

/// Held keys tell a prompt opened again from the one they were typed at by
/// how many prompts opened, so a modal toggled open counts and one toggled
/// closed does not.
#[test_case("/help"  ; "help")]
#[test_case("/usage" ; "usage")]
fn a_modal_toggled_open_counts_as_a_prompt_opened(cmdline: &str) {
    let mut app = test_app();
    app.execute_command(cmd(cmdline), 0);
    assert_eq!(app.prompts_opened, 1);
    app.execute_command(cmd(cmdline), 0);
    assert_eq!(app.prompts_opened, 1);
}

/// A prompt already up when the key was pressed does not stop the keys after
/// it from following the keyboard into a window the handler opened.
#[test]
fn held_keys_follow_a_window_the_handler_opened_over_a_prompt() {
    let mut app = test_app();
    let probe = install_override(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    login_lapses(&mut app, None);

    let tab = press_bound(&mut app, &probe, KeyCode::Tab);
    type_keys(&mut app, "x");
    let (event_tx, mut events) = unbounded_channel();
    let (_cmd_tx, cmd_rx) = unbounded_channel();
    app.float_mgr.open(
        Arc::new(SharedBuf::new()),
        FloatConfig::default(),
        true,
        event_tx,
        cmd_rx,
    );
    app.keybind_done(tab.id());

    assert!(took_a_key(&mut events), "the held key reached the window");
    assert_ne!(app.status_bar.flash_text(), Some(HELD_KEYS_DROPPED));
}

/// A handler we stopped waiting for can finish while a later key holds, and
/// its report must not let that key's followers go early.
#[test]
fn only_the_holding_handler_lets_the_keys_go() {
    let (mut app, probe) = app_binding(KeyCode::Tab);

    let tab = press_bound(&mut app, &probe, KeyCode::Tab);
    type_keys(&mut app, "x");
    app.keybind_done(tab.id() + 1);
    assert_eq!(
        app.input_box.buffer.value(),
        "",
        "another keystroke's report"
    );
    app.keybind_done(tab.id());
    assert_eq!(app.input_box.buffer.value(), "x");
}

/// Another plugin's edit while the Enter waited, a timer's for one, changes
/// the text the user saw just the same. The Enter is dropped with a hint, and
/// the next one sends.
#[test]
fn an_enter_held_while_another_plugin_edited_sends_nothing() {
    let (mut app, probe) = app_binding(KeyCode::Tab);
    type_keys(&mut app, "hi");

    let tab = press_bound(&mut app, &probe, KeyCode::Tab);
    app.update(Msg::Key(key(KeyCode::Enter)));
    let edit = planned_edit(&app, 2, 2, "!");
    apply_edit(&mut app, edit).unwrap();
    let actions = app.keybind_done(tab.id());

    assert_unsent(&app, &actions, "hi!");
    let actions = app.update(Msg::Key(key(KeyCode::Enter)));
    assert!(matches!(&actions[..], [Action::SendMessage(s)] if s.message == "hi!"));
}

/// Leaving cannot wait on a plugin, but the input it would clear is not yet
/// what the user typed. The first `Ctrl+C` drops the keys and the fallback
/// still waiting, and only that. An empty input must not quit or stop the
/// turn because the typed keys had not landed yet. The next one acts.
#[test_case("hi", false ; "clears_nothing_on_a_draft")]
#[test_case("",   false ; "does_not_quit_when_idle")]
#[test_case("",   true  ; "does_not_cancel_a_running_turn")]
fn ctrl_c_first_drops_the_held_keys(text: &str, streaming: bool) {
    let (mut app, probe) = app_binding(KeyCode::Char('a'));
    type_keys(&mut app, text);
    if streaming {
        start_turn(&mut app);
    }

    let pressed = press_bound(&mut app, &probe, KeyCode::Char('a'));
    type_keys(&mut app, "bc");
    let actions = app.update(Msg::Key(kb::QUIT.to_key_event()));
    assert!(actions.is_empty());
    assert_eq!(app.exit_request, ExitRequest::None);
    assert_eq!(
        app.status,
        if streaming {
            Status::Streaming
        } else {
            Status::Idle
        }
    );
    assert_eq!(app.status_bar.flash_text(), Some(HELD_KEYS_ABANDONED));

    app.keybind_fallback(pressed.id());
    app.keybind_done(pressed.id());
    assert_eq!(app.input_box.buffer.value(), text, "nothing held landed");

    app.update(Msg::Key(kb::QUIT.to_key_event()));
    if !text.is_empty() {
        assert_eq!(app.input_box.buffer.value(), "");
    } else if streaming {
        assert_ne!(app.status, Status::Streaming);
    } else {
        assert_eq!(app.exit_request, ExitRequest::Success);
    }
}

/// A popup ahead of it may take `Esc`, so while the agent runs it still
/// waits its turn behind the held keys, and cancels once they have gone.
#[test]
fn a_streaming_esc_waits_its_turn_then_cancels() {
    let (mut app, probe) = app_binding(KeyCode::Tab);
    start_turn(&mut app);

    let tab = press_bound(&mut app, &probe, KeyCode::Tab);
    type_keys(&mut app, "x");
    app.update(Msg::Key(key(KeyCode::Esc)));
    app.update(Msg::Key(key(KeyCode::Esc)));
    assert!(
        app.last_esc.is_none(),
        "the Esc went ahead of the held keys"
    );

    let actions = app.keybind_done(tab.id());
    assert_eq!(app.input_box.buffer.value(), "x");
    assert!(
        actions
            .iter()
            .any(|action| matches!(action, Action::CancelAgent { .. }))
    );
}

/// With no typed key waiting, there is nothing for `Ctrl+C` to stop at. The
/// pending fallback goes quietly and the press acts as usual.
#[test]
fn ctrl_c_drops_a_lone_fallback_and_acts() {
    let (mut app, probe) = app_binding(KeyCode::Char('a'));
    type_keys(&mut app, "hi");

    let pressed = press_bound(&mut app, &probe, KeyCode::Char('a'));
    app.update(Msg::Key(kb::QUIT.to_key_event()));
    assert_eq!(app.input_box.buffer.value(), "");
    assert_ne!(app.status_bar.flash_text(), Some(HELD_KEYS_ABANDONED));

    app.keybind_fallback(pressed.id());
    app.keybind_done(pressed.id());
    assert_eq!(app.input_box.buffer.value(), "", "the dropped fallback ran");
}

/// `Ctrl+C` skips the wait, so it can come while a popup's handler holds.
/// It can never be bound, so it walks past the popup's bindings and acts.
#[test]
fn ctrl_c_walks_past_a_popup_while_its_handler_holds() {
    let mut app = test_app();
    let buf = Arc::new(SharedBuf::new());
    let _window = open_window(&mut app, &buf, false, WINDOW_Z);
    let probe = bind_all(
        &mut app,
        plugin_key(KeyCode::Tab, KeyModifiers::NONE),
        &[(UNDER_PLUGIN, INSERT, Some(&buf))],
    );
    type_keys(&mut app, "hi");

    press_bound(&mut app, &probe, KeyCode::Tab);
    app.update(Msg::Key(kb::QUIT.to_key_event()));

    assert_eq!(app.input_box.buffer.value(), "");
}

/// Switches to normal mode on `<M-n>`. In normal mode `a` switches back to
/// insert mode and hands the key back, which would type it.
const MODE_FLIPPING_LOGGER: &str = r#"
maki.keymap.set("i", "<M-n>", function() maki.ui.set_mode("n") end)
maki.keymap.set("n", "a", function(ev)
    maki.ui.set_mode("i")
    ev.fallback()
end)
"#;

/// A normal mode key does not type, so neither does its fallback, even
/// when the handler flips to insert mode just for it. The key acts as it
/// would where the user pressed it.
#[test]
fn a_normal_mode_key_never_types_through_its_fallback() {
    let mut host = granted_host(MODE_FLIPPING_LOGGER, &["session_read"]);
    let (mut app, mut ui) = hosted_app(&mut host);
    app.update(Msg::Key(KeyEvent::new(
        KeyCode::Char('n'),
        KeyModifiers::ALT,
    )));
    serve_handler(&mut app, &mut ui);

    app.update(Msg::Key(key(KeyCode::Char('a'))));
    serve_handler(&mut app, &mut ui);

    assert_eq!(app.input_box.buffer.value(), "");
}

#[cfg(unix)]
#[test]
fn ctrl_z_suspends_at_once_and_keeps_the_held_keys() {
    let (mut app, probe) = app_binding(KeyCode::Tab);

    let tab = press_bound(&mut app, &probe, KeyCode::Tab);
    type_keys(&mut app, "hi");
    let actions = app.update(Msg::Key(kb::SUSPEND.to_key_event()));
    assert!(matches!(&actions[..], [Action::Suspend]));

    app.keybind_done(tab.id());
    assert_eq!(app.input_box.buffer.value(), "hi");
}

/// The keys after a replayed `/fork` must replay once the fork has the
/// keyboard, or they land in the tab the user left. The event loop runs the
/// fork's action, which hands the rest to the new tab, and replays them there.
#[test]
fn keys_held_behind_a_fork_land_in_the_fork() {
    const TYPED: &str = "hello";
    let (mut app, probe) = app_binding(KeyCode::Tab);
    let _live = attach_live_history(&mut app, vec![Message::user(LIVE_AGENT_TEXT.into())]);

    let tab = press_bound(&mut app, &probe, KeyCode::Tab);
    type_and_submit(&mut app, "/fork");
    type_and_submit(&mut app, TYPED);
    opened_fork(app.keybind_done(tab.id()));
    assert_eq!(app.input_box.buffer.value(), "", "the original got no keys");

    let mut fork = test_app();
    app.hand_typeahead_to(&mut fork);
    let actions = fork.replay_typeahead();
    assert!(matches!(&actions[..], [Action::SendMessage(s)] if s.message == TYPED));
}

const FRONT_PLUGIN: &str = "front";
const UNDER_PLUGIN: &str = "under";
const FOCUSED_PLUGIN: &str = "focused";
const GLOBAL_PLUGIN: &str = "global";
const WINDOW_Z: u16 = 50;
const BOUND_CHAR: char = 'x';

/// Painted once, because only a window on screen is asked for keys. Keep the
/// command sender alive, dropping it closes the window.
fn open_window(
    app: &mut App,
    buf: &Arc<SharedBuf>,
    focus: bool,
    zindex: u16,
) -> (UnboundedReceiver<WinEvent>, UnboundedSender<WinCommand>) {
    let (event_tx, event_rx) = unbounded_channel::<WinEvent>();
    let (cmd_tx, cmd_rx) = unbounded_channel::<WinCommand>();
    let config = FloatConfig {
        zindex,
        ..FloatConfig::default()
    };
    app.float_mgr
        .open(Arc::clone(buf), config, focus, event_tx, cmd_rx);
    let _ = draw_to_buffer(app);
    (event_rx, cmd_tx)
}

/// Plugins like todo_write forget a session's window when the session ends
/// and trust us to close it. One left open after `/new` would sit on top of
/// the new chat with nobody to update or close it.
#[test]
fn windows_close_when_their_session_leaves_the_tab() {
    let mut app = test_app();
    let buf = Arc::new(SharedBuf::new());
    let (mut events, _cmd_tx) = open_window(&mut app, &buf, false, WINDOW_Z);

    app.reset_session();

    assert!(!app.float_mgr.is_open());
    assert!(iter::from_fn(|| events.try_recv().ok()).any(|ev| matches!(ev, WinEvent::Close)));
}

fn owner(probe: &RequestProbe) -> Option<String> {
    probe.try_recv_ticket().map(|t| t.plugin().to_string())
}

/// The windows are opened back to front on purpose, so the front one wins by
/// its `zindex` and not by when it opened.
#[test_case(&[FRONT_PLUGIN, UNDER_PLUGIN, GLOBAL_PLUGIN] => Some(FRONT_PLUGIN.into()) ; "front_popup_beats_the_one_under_it")]
#[test_case(&[UNDER_PLUGIN, GLOBAL_PLUGIN] => Some(UNDER_PLUGIN.into()) ; "popup_beats_a_global_binding")]
#[test_case(&[GLOBAL_PLUGIN] => Some(GLOBAL_PLUGIN.into()) ; "global_binding_beats_the_built_in_key")]
#[test_case(&[] => None ; "built_in_key_comes_last")]
fn a_key_goes_to_the_first_binding_in_resolution_order(bound: &[&str]) -> Option<String> {
    let mut app = test_app();
    let (front, under) = (Arc::new(SharedBuf::new()), Arc::new(SharedBuf::new()));
    let _under = open_window(&mut app, &under, false, WINDOW_Z);
    let _front = open_window(&mut app, &front, false, WINDOW_Z + 1);
    let binds: Vec<Bind> = bound
        .iter()
        .map(|&plugin| {
            let buffer = match plugin {
                FRONT_PLUGIN => Some(&front),
                UNDER_PLUGIN => Some(&under),
                _ => None,
            };
            (plugin, INSERT, buffer)
        })
        .collect();
    let probe = bind_all(
        &mut app,
        plugin_key(KeyCode::Char(BOUND_CHAR), KeyModifiers::NONE),
        &binds,
    );

    app.update(Msg::Key(key(KeyCode::Char(BOUND_CHAR))));

    let owner = owner(&probe);
    assert_eq!(
        app.input_box.buffer.is_empty(),
        owner.is_some(),
        "the chat input typed the key only when no binding took it"
    );
    owner
}

/// A focused window gets every key, so its own bindings go first and nothing
/// under it sees the key. The chat input is hidden behind the window, so the
/// fallback goes to the window's `recv` instead.
#[test]
fn a_focused_windows_binding_beats_its_recv_and_falls_back_to_it() {
    let mut app = test_app();
    let buf = Arc::new(SharedBuf::new());
    let (mut events, _cmd_tx) = open_window(&mut app, &buf, true, WINDOW_Z);
    let probe = bind_all(
        &mut app,
        plugin_key(KeyCode::Enter, KeyModifiers::NONE),
        &[
            (FOCUSED_PLUGIN, EVERY_MODE, Some(&buf)),
            (GLOBAL_PLUGIN, EVERY_MODE, None),
        ],
    );

    app.update(Msg::Key(key(KeyCode::Enter)));
    let ticket = probe.try_recv_ticket().expect(OVERRIDE_DISPATCHED);
    assert_eq!(ticket.plugin().as_ref(), FOCUSED_PLUGIN);
    assert!(
        !took_a_key(&mut events),
        "the binding took it before the window"
    );

    app.keybind_fallback(ticket.id());
    assert!(took_a_key(&mut events), "the window got the key back");
}

/// A picker's `<CR>` selects and closes. The close comes over the window's
/// own channel, so it may still be waiting when the done report arrives, and
/// the keys typed after the `<CR>` must not go to the window that is gone.
#[test]
fn keys_held_behind_a_window_that_closed_itself_reach_the_chat_input() {
    const TYPED: &str = "hi";
    let mut app = test_app();
    let buf = Arc::new(SharedBuf::new());
    let (mut events, cmd_tx) = open_window(&mut app, &buf, true, WINDOW_Z);
    let probe = bind_all(
        &mut app,
        plugin_key(KeyCode::Enter, KeyModifiers::NONE),
        &[(FOCUSED_PLUGIN, EVERY_MODE, Some(&buf))],
    );

    app.update(Msg::Key(key(KeyCode::Enter)));
    let ticket = probe.try_recv_ticket().expect(OVERRIDE_DISPATCHED);
    type_keys(&mut app, TYPED);
    cmd_tx.send(WinCommand::Close).unwrap();
    app.keybind_done(ticket.id());

    assert!(!took_a_key(&mut events));
    assert_eq!(app.input_box.buffer.value(), TYPED);
}

/// The `<CR>` was meant for the picker, which its `<C-n>` handler closed
/// while the `<CR>` waited. It follows the keyboard to the chat input, but
/// the user never saw that input when they pressed it, so it sends nothing.
#[test]
fn an_enter_held_while_a_picker_closed_sends_nothing() {
    const DRAFT: &str = "rm -rf";
    let mut app = test_app();
    let buf = Arc::new(SharedBuf::new());
    let (_events, cmd_tx) = open_window(&mut app, &buf, true, WINDOW_Z);
    let next = KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL);
    let probe = bind_all(
        &mut app,
        plugin_key(next.code, next.modifiers),
        &[(FOCUSED_PLUGIN, EVERY_MODE, Some(&buf))],
    );
    app.input_box.set_input(DRAFT);

    app.update(Msg::Key(next));
    let ticket = probe.try_recv_ticket().expect(OVERRIDE_DISPATCHED);
    app.update(Msg::Key(key(KeyCode::Enter)));
    cmd_tx.send(WinCommand::Close).unwrap();
    let actions = app.keybind_done(ticket.id());

    assert_unsent(&app, &actions, DRAFT);
}

/// The handler switched tabs while the `<CR>` waited, so the draft it lands
/// on is one the user never saw when they pressed it.
#[test]
fn an_enter_held_across_a_tab_switch_sends_nothing() {
    const DRAFT: &str = "hi";
    let (mut first, probe) = app_binding(KeyCode::Tab);
    let mut second = test_app();
    second.keymap_reader = first.keymap_reader.clone();
    type_keys(&mut second, DRAFT);

    let tab = press_bound(&mut first, &probe, KeyCode::Tab);
    first.update(Msg::Key(key(KeyCode::Enter)));
    first.hand_typeahead_to(&mut second);
    let actions = second.keybind_done(tab.id());

    assert_unsent(&second, &actions, DRAFT);
}

/// A completion popup's `<CR>` accepts and closes it, and a second `<CR>`
/// typed right after waits for that. It would send text the user has not
/// seen yet, so it sends nothing and says why, rather than ask the popup's
/// plugin for a grant the user cannot give it.
#[test]
fn a_second_enter_behind_a_completion_sends_nothing() {
    let mut app = test_app();
    let buf = Arc::new(SharedBuf::new());
    let (_events, cmd_tx) = open_window(&mut app, &buf, false, WINDOW_Z);
    let probe = bind_all(
        &mut app,
        plugin_key(KeyCode::Enter, KeyModifiers::NONE),
        &[(FRONT_PLUGIN, INSERT, Some(&buf))],
    );
    type_keys(&mut app, COMPLETED_WORD);

    let mut accept = press_bound(&mut app, &probe, KeyCode::Enter);
    app.update(Msg::Key(key(KeyCode::Enter)));
    let seen = serde_json::json!(accept.take_input().expect("the ticket carries the input"));
    let edit = edit_planned_on(&seen, 0, COMPLETED_WORD.len(), COMPLETION);
    apply_edit(&mut app, edit).unwrap();
    cmd_tx.send(WinCommand::Close).unwrap();
    let actions = app.keybind_done(accept.id());

    assert_unsent(&app, &actions, COMPLETION);
}

/// The popup's keys come back as soon as the modal over it closes.
#[test]
fn a_host_modal_outranks_a_popups_bindings() {
    let mut app = test_app();
    let buf = Arc::new(SharedBuf::new());
    let _window = open_window(&mut app, &buf, false, WINDOW_Z);
    let probe = bind_all(
        &mut app,
        plugin_key(KeyCode::Esc, KeyModifiers::NONE),
        &[(FRONT_PLUGIN, EVERY_MODE, Some(&buf))],
    );

    app.run_builtin(BuiltinAction::Help);
    app.update(Msg::Key(key(KeyCode::Esc)));
    assert!(!app.help_modal.is_open(), "the modal took the Esc");
    assert_eq!(owner(&probe), None);

    app.update(Msg::Key(key(KeyCode::Esc)));
    assert_eq!(owner(&probe).as_deref(), Some(FRONT_PLUGIN));
}

/// A vim plugin in normal mode must keep its `<Esc>` even while the completion
/// popup is up, so the popup's insert mode binding has to step aside.
#[test]
fn a_popup_binding_rests_outside_its_mode() {
    let mut app = test_app();
    let buf = Arc::new(SharedBuf::new());
    let _window = open_window(&mut app, &buf, false, WINDOW_Z);
    let probe = bind_all(
        &mut app,
        plugin_key(KeyCode::Esc, KeyModifiers::NONE),
        &[
            (GLOBAL_PLUGIN, NORMAL, None),
            (FRONT_PLUGIN, INSERT, Some(&buf)),
        ],
    );
    set_mode(&app.keymap_reader, InputMode::Normal);

    app.update(Msg::Key(key(KeyCode::Esc)));

    assert_eq!(owner(&probe).as_deref(), Some(GLOBAL_PLUGIN));
}

/// The fallback types the key in the spot the user pressed it: after the
/// handler, before the `b` typed behind it. Once the handler is done the `b`
/// has gone ahead, so a late fallback would land out of order.
#[test]
fn fallback_runs_the_built_in_key_once_before_the_keys_typed_after_it() {
    let (mut app, probe) = app_binding(KeyCode::Char('a'));

    let pressed = press_bound(&mut app, &probe, KeyCode::Char('a'));
    type_keys(&mut app, "b");
    app.keybind_fallback(pressed.id());
    app.keybind_fallback(pressed.id());
    assert_eq!(
        app.input_box.buffer.value(),
        "a",
        "typed once, and b still waits"
    );

    app.keybind_done(pressed.id());
    app.keybind_fallback(pressed.id());
    assert_eq!(app.input_box.buffer.value(), "ab");
}

/// A handler that only falls back changes the text the way the user
/// expected, so an Enter typed behind it still sends.
#[test]
fn an_enter_behind_a_fallback_sends() {
    let (mut app, probe) = app_binding(KeyCode::Char('a'));
    let pressed = press_bound(&mut app, &probe, KeyCode::Char('a'));
    app.update(Msg::Key(key(KeyCode::Enter)));

    app.keybind_fallback(pressed.id());
    app.keybind_done(pressed.id());

    assert_eq!(app.input_box.buffer.value(), "");
    assert_ne!(app.status_bar.flash_text(), Some(INPUT_CHANGED_UNSENT));
}

/// The handler opened a window, so the key would land in it, or in the input
/// the user already left. Neither is where they aimed it.
#[test]
fn fallback_is_dropped_once_the_keyboard_moved() {
    let (mut app, probe) = app_binding(KeyCode::Char('a'));
    let pressed = press_bound(&mut app, &probe, KeyCode::Char('a'));
    let (mut events, _cmd_tx) = open_window(&mut app, &Arc::new(SharedBuf::new()), true, WINDOW_Z);

    app.keybind_fallback(pressed.id());

    assert!(!took_a_key(&mut events));
    assert_eq!(app.input_box.buffer.value(), "");
}

/// `win:hide()` keeps the focus, like the question form hidden to read the
/// chat. A binding that falls back there must still type into the input.
#[test]
fn a_fallback_skips_a_hidden_focused_window() {
    let (mut app, probe) = app_binding(KeyCode::Char('a'));
    let (mut events, cmd_tx) = open_window(&mut app, &Arc::new(SharedBuf::new()), true, WINDOW_Z);
    cmd_tx.send(WinCommand::SetVisible(false)).unwrap();
    let _ = app.float_mgr.drain_commands();

    let pressed = press_bound(&mut app, &probe, KeyCode::Char('a'));
    app.keybind_fallback(pressed.id());

    assert!(!took_a_key(&mut events));
    assert_eq!(app.input_box.buffer.value(), "a");
}

#[test]
fn a_paste_binding_gets_the_text_and_its_fallback_pastes_it() {
    const MULTILINE: &str = "line one\nline two";
    let mut app = test_app();
    let probe = install_binding(&mut app, INSERT, PASTE);

    app.update(Msg::Paste(MULTILINE.replace('\n', "\r\n")));
    let ticket = probe.try_recv_ticket().expect(OVERRIDE_DISPATCHED);
    assert_eq!(
        ticket.text(),
        Some(MULTILINE),
        "line endings are already `\\n`"
    );
    assert_eq!(app.input_box.buffer.value(), "");

    app.keybind_fallback(ticket.id());
    assert_eq!(app.input_box.buffer.value(), MULTILINE);
}

/// A middle-click paste is read in the background, so it can come back
/// while a handler holds the keys typed before the click. It lands after
/// them, and a `<Paste>` binding runs once that handler is done.
#[test_case(false ; "unbound")]
#[test_case(true  ; "bound")]
fn a_primary_paste_waits_behind_held_keys(paste_bound: bool) {
    const TYPED: &str = "ab";
    let mut app = test_app();
    let tab = TestBinding {
        plugin: GLOBAL_PLUGIN,
        modes: INSERT,
        key: plugin_key(KeyCode::Tab, KeyModifiers::NONE),
        buffer: None,
    };
    let paste = TestBinding { key: PASTE, ..tab };
    let binds = if paste_bound {
        vec![tab, paste]
    } else {
        vec![tab]
    };
    app.keymap_reader = keymap_reader_from(&binds);
    let probe = probe_events(&mut app);

    let tab = press_bound(&mut app, &probe, KeyCode::Tab);
    type_keys(&mut app, TYPED);
    let (tx, rx) = oneshot::channel();
    app.mouse_paste_rx.push(rx);
    tx.send(Some(PRIMARY_TEXT.into())).unwrap();
    // The poll alone, since a full tick lets a hold older than the slow
    // handler warning go, which a loaded machine can reach.
    let _ = app.poll_mouse_paste();
    assert_eq!(app.input_box.buffer.value(), "");
    assert!(
        probe.try_recv_ticket().is_none(),
        "{OVERRIDE_NOT_DISPATCHED}"
    );

    app.keybind_done(tab.id());

    if paste_bound {
        assert_eq!(app.input_box.buffer.value(), TYPED);
        let pasted = probe.try_recv_ticket().expect(OVERRIDE_DISPATCHED);
        assert_eq!(pasted.text(), Some(PRIMARY_TEXT));
    } else {
        assert_eq!(
            app.input_box.buffer.value(),
            format!("{TYPED}{PRIMARY_TEXT}")
        );
    }
}

/// `provider.models` names a level for two models, for as long as this lives.
struct LeveledModels;

impl LeveledModels {
    const HIGH: &str = "anthropic/claude-sonnet-4-6";
    const LOW: &str = "anthropic/claude-opus-4-6";

    fn install() -> Self {
        let level = |level| ModelDefaults {
            thinking: Some(StoredThinking::Effort { level }),
            context_window: None,
        };
        let models = [
            (Self::HIGH.to_owned(), level(Effort::High)),
            (Self::LOW.to_owned(), level(Effort::Low)),
        ];
        install_model_settings(None, models.into());
        Self
    }

    fn switch(app: &mut App, spec: &str) {
        app.state.update_model(&Model::from_spec(spec).unwrap());
    }
}

impl Drop for LeveledModels {
    fn drop(&mut self) {
        install_model_settings(None, BTreeMap::new());
    }
}

/// The host could not connect the model the tab switched to, or another client
/// switched. The level is the model's then too, and the host has to hear of it.
#[test]
fn a_level_follows_the_model_the_host_names() {
    let _settings = LeveledModels::install();
    let mut app = test_app();
    LeveledModels::switch(&mut app, LeveledModels::LOW);
    let host = SessionConfig {
        model: LeveledModels::HIGH.into(),
        ..app.session_config()
    };

    let known = app.adopt_config(&host);

    assert_eq!(app.state.thinking, ThinkingConfig::Effort(Effort::High));
    assert_eq!(known.thinking, host.thinking);
}

#[test]
fn a_level_another_client_picked_stays_on_a_switch() {
    let _settings = LeveledModels::install();
    let mut app = test_app();
    LeveledModels::switch(&mut app, LeveledModels::HIGH);
    let picked = StoredThinking::Effort {
        level: Effort::Medium,
    };
    let host = SessionConfig {
        thinking: Some(picked.to_string()),
        ..app.session_config()
    };

    assert_eq!(app.adopt_config(&host), host);
    LeveledModels::switch(&mut app, LeveledModels::LOW);

    assert_eq!(app.state.thinking, picked.into());
}

/// The host settles no level for a tab, so one another client took back is
/// still the tab's, and the host has to hear of it.
#[test]
fn a_level_another_client_took_back_stays_the_tabs() {
    let mut app = test_app();
    let shown = app.session_config();
    let host = SessionConfig {
        thinking: None,
        ..shown.clone()
    };

    let known = app.adopt_config(&host);

    assert_eq!(app.session_config(), shown);
    assert_eq!(known, host);
}

/// Another client moves two tabs to a model neither level of theirs is for. Each
/// answers with its own, and an answer is a level alone, which nobody answers.
#[test]
fn two_tabs_answer_a_model_switch_once() {
    let _settings = LeveledModels::install();
    let mut tabs: Vec<App> = iter::repeat_with(test_app).take(2).collect();
    let picked = StoredThinking::Effort {
        level: Effort::Medium,
    };
    tabs[1].state.pick_thinking(picked.into());
    let mut host = SessionConfig {
        model: LeveledModels::HIGH.into(),
        thinking: None,
        ..tabs[0].session_config()
    };

    let mut news = vec![host.clone()];
    let mut answers = 0;
    while !news.is_empty() {
        for config in mem::take(&mut news) {
            for tab in tabs.iter_mut().filter(|tab| tab.session_config() != config) {
                let known = tab.adopt_config(&config);
                let own = tab.session_config();
                if own != known {
                    host.thinking.clone_from(&own.thinking);
                    news.push(host.clone());
                    answers += 1;
                }
            }
        }
        assert!(answers <= tabs.len());
    }
    assert_eq!(answers, tabs.len());
    assert!(tabs.iter().all(|tab| tab.session_config() == host));
}

fn open_permission_prompt(app: &mut App) {
    ask_tool_permission(app, "bash");
}

/// The call {id} of the session, asked about under an ask of the same name.
pub(crate) fn asker(id: &str) -> Asker {
    Asker {
        id: id.into(),
        subagent_id: None,
        ask: AskId(id.into()),
    }
}

/// The ask [`ask_tool_permission`] opens the prompt with.
const PROMPTED_ASK: &str = "perm-1";

#[track_caller]
fn assert_prompt_answered(app: &App) {
    let answered = app.answered_asks.contains(&AskId(PROMPTED_ASK.into()));
    assert!(answered, "{ASK_NOT_ANSWERED}");
}

pub(crate) fn ask_tool_permission(app: &mut App, tool: &str) {
    host_asks(app, PROMPTED_ASK, tool, None);
}

#[test_case(true ; "focused")]
#[test_case(false ; "unfocused")]
fn permission_waits_for_a_focused_window(focused: bool) {
    let mut app = test_app();
    let (mut events, _cmd_tx) =
        open_window(&mut app, &Arc::new(SharedBuf::new()), focused, WINDOW_Z);
    open_permission_prompt(&mut app);

    if focused {
        assert_eq!(app.keyboard_owner(), KeyboardOwner::FocusedFloat);
        press(&mut app, KeyCode::Char('y'));
        assert!(took_a_key(&mut events));
        assert!(app.permission_prompt.is_open());
        app.float_mgr.close_all();
    }

    assert_eq!(app.keyboard_owner(), KeyboardOwner::Permission);
    press(&mut app, KeyCode::Char('y'));
    assert!(!app.permission_prompt.is_open());
}

/// A float whose plugin stopped reading keys must not leave the tool call
/// hanging: `<C-c>` still denies the prompt under it, while other keys and
/// `<C-c>` with no prompt open still go to the float.
#[test]
fn ctrl_c_denies_the_permission_prompt_under_a_focused_float() {
    let mut app = streaming_app();
    let (mut events, _cmd_tx) = open_window(&mut app, &Arc::new(SharedBuf::new()), true, WINDOW_Z);

    app.update(Msg::Key(kb::QUIT.to_key_event()));
    assert!(took_a_key(&mut events));

    open_permission_prompt(&mut app);
    assert_eq!(app.keyboard_owner(), KeyboardOwner::FocusedFloat);
    press(&mut app, KeyCode::Char('y'));
    assert!(took_a_key(&mut events));
    assert!(app.permission_prompt.is_open());

    app.update(Msg::Key(kb::QUIT.to_key_event()));
    assert!(!took_a_key(&mut events));
    assert!(!app.permission_prompt.is_open());
    assert_prompt_answered(&app);
    assert_eq!(app.keyboard_owner(), KeyboardOwner::FocusedFloat);
}

#[test]
fn permission_answers_before_the_plan_form_once_the_float_closes() {
    let mut app = streaming_app();
    open_plan_form(&mut app);
    let (mut events, _cmd_tx) = open_window(&mut app, &Arc::new(SharedBuf::new()), true, WINDOW_Z);
    open_permission_prompt(&mut app);

    assert_eq!(app.keyboard_owner(), KeyboardOwner::FocusedFloat);
    let actions = app.update(Msg::Key(key(KeyCode::Enter)));
    assert!(took_a_key(&mut events));
    assert!(actions.is_empty());
    assert!(app.plan_form.is_visible());
    assert!(app.permission_prompt.is_open());

    app.float_mgr.close_all();

    assert_eq!(app.keyboard_owner(), KeyboardOwner::Permission);
    let actions = app.update(Msg::Key(key(KeyCode::Char('y'))));
    assert!(!app.permission_prompt.is_open());
    assert_allowed(&actions, PROMPTED_ASK);
    assert!(app.plan_form.is_visible());
    assert_eq!(app.state.mode, Mode::Plan);
}

/// A focused side split sits beside the prompt rather than over it, and a
/// `below` split, like the question form, is taken out of the layout while the
/// prompt is up (see `permission_prompt_takes_bottom_precedence_over_below_split`),
/// so either way the prompt still answers `y`.
#[test]
fn a_focused_split_does_not_take_keys_from_the_permission_prompt() {
    for split in [Split::Below, Split::Left] {
        let mut app = streaming_app();
        open_split_window(&mut app, split);
        open_permission_prompt(&mut app);

        assert!(app.holds_keyboard(KeyboardOwner::FocusedSplit), "{split:?}");
        assert_eq!(app.keyboard_owner(), KeyboardOwner::Permission, "{split:?}");
        press(&mut app, KeyCode::Char('y'));
        assert!(!app.permission_prompt.is_open(), "{split:?}");
        assert_prompt_answered(&app);
        assert_eq!(
            app.keyboard_owner(),
            KeyboardOwner::FocusedSplit,
            "{split:?}"
        );
    }
}

/// `win:hide()` keeps the focus, but a float nobody can see must not eat the
/// `y` meant for the prompt that is the only thing on screen.
#[test]
fn a_hidden_focused_float_gives_the_keys_back_to_the_permission_prompt() {
    let mut app = streaming_app();
    let (mut events, cmd_tx) = open_window(&mut app, &Arc::new(SharedBuf::new()), true, WINDOW_Z);
    open_permission_prompt(&mut app);
    assert_eq!(app.keyboard_owner(), KeyboardOwner::FocusedFloat);

    cmd_tx.send(WinCommand::SetVisible(false)).unwrap();
    let _ = app.float_mgr.drain_commands();
    assert_eq!(app.keyboard_owner(), KeyboardOwner::Permission);
    let _ = draw_to_buffer(&mut app);
    assert_eq!(app.keyboard_owner(), KeyboardOwner::Permission);

    press(&mut app, KeyCode::Char('y'));
    assert!(!took_a_key(&mut events));
    assert!(!app.permission_prompt.is_open());
    assert_prompt_answered(&app);
}

/// A visible float sized to nothing paints nothing, so once a frame has gone
/// by it is not on screen and the prompt keeps the keys.
#[test]
fn a_focused_float_sized_to_nothing_leaves_the_keys_to_the_permission_prompt() {
    let mut app = streaming_app();
    let (event_tx, mut events) = unbounded_channel::<WinEvent>();
    let (_cmd_tx, cmd_rx) = unbounded_channel::<WinCommand>();
    let config = FloatConfig {
        width: Dimension::Abs(0),
        height: Dimension::Abs(0),
        zindex: WINDOW_Z,
        ..FloatConfig::default()
    };
    app.float_mgr
        .open(Arc::new(SharedBuf::new()), config, true, event_tx, cmd_rx);
    let _ = draw_to_buffer(&mut app);
    open_permission_prompt(&mut app);

    assert_eq!(app.keyboard_owner(), KeyboardOwner::Permission);
    press(&mut app, KeyCode::Char('y'));
    assert!(!took_a_key(&mut events));
    assert!(!app.permission_prompt.is_open());
    assert_prompt_answered(&app);
}

pub(crate) fn answer_permission(app: &mut App) {
    app.permission_prompt.handle_key(key(KeyCode::Char('y')));
}

fn open_alert(app: &mut App) {
    app.open_alert("alert".into());
}

const FIELD_PASTE: &str = "zzfield";
const PASTE_BELONGS_TO_THE_OVERLAY: &str =
    "an overlay that owns the keyboard keeps its pastes out of the chat input";
const PASTE_SHOWN_IN_THE_FIELD: &str = "the pasted text has to show in the field the keys reach";

/// A `<Paste>` binding of every mode, which any paste that falls through an
/// overlay would reach.
fn app_with_a_paste_binding() -> (App, RequestProbe) {
    let mut app = test_app();
    let probe = install_binding(&mut app, EVERY_MODE, PASTE);
    (app, probe)
}

/// The holder of the keyboard drops a paste it has no field for: it goes
/// neither into the chat input under it nor to a global `<Paste>` binding.
#[test_case(open_permission_prompt as fn(&mut App) ; "permission_prompt_without_the_deny_field")]
#[test_case(open_alert                             ; "alert_modal")]
#[test_case(open_help                              ; "help_modal")]
#[test_case(focus_queue                            ; "queue_focus")]
#[test_case(open_pack_review                       ; "pack_review")]
#[test_case(open_plan_form                         ; "plan_form")]
#[test_case(open_usage                             ; "usage_modal")]
#[test_case(open_btw                               ; "btw_modal")]
fn an_owner_without_a_field_drops_a_paste(open: fn(&mut App)) {
    let (mut app, probe) = app_with_a_paste_binding();
    open(&mut app);

    app.update(Msg::Paste(PASTED.into()));

    assert!(
        probe.try_recv_ticket().is_none(),
        "{OVERRIDE_NOT_DISPATCHED}"
    );
    assert_eq!(
        app.input_box.buffer.value(),
        "",
        "{PASTE_BELONGS_TO_THE_OVERLAY}"
    );
}

fn open_rewind(app: &mut App) {
    app.state
        .session_mut()
        .push_message(Message::user("test".into()));
    app.open_rewind_picker();
}

fn open_theme(app: &mut App) {
    app.execute_command(cmd("/theme"), 0);
}

fn open_mcp(app: &mut App) {
    app.execute_command(cmd("/mcp"), 0);
}

fn open_permissions(app: &mut App) {
    app.execute_command(cmd("/permissions"), 0);
}

/// An empty scope list is a reason to open the picker, not to flash past it.
#[test]
fn permissions_opens_even_without_any_rule() {
    let mut app = test_app();

    app.execute_command(cmd("/permissions"), 0);

    assert_eq!(app.keyboard_owner(), KeyboardOwner::Permissions);
}

/// A paste lands in the field the keys reach, and in nothing under it.
#[test_case(open_search as fn(&mut App)         ; "search")]
#[test_case(open_painted_file_picker            ; "file_picker")]
#[test_case(open_rewind                         ; "rewind_picker")]
#[test_case(open_theme                          ; "theme_picker")]
#[test_case(open_model_picker                   ; "model_picker")]
#[test_case(open_mcp                            ; "mcp_picker")]
#[test_case(open_login_provider_list            ; "login_list_step")]
#[test_case(open_login_name_step                ; "login_text_step")]
#[test_case(|app: &mut App| open_deny_prompt(app, IME_SCOPE) ; "permission_deny_field")]
fn a_paste_lands_in_the_field_the_keys_reach(open: fn(&mut App)) {
    let (mut app, probe) = app_with_a_paste_binding();
    open(&mut app);

    app.update(Msg::Paste(FIELD_PASTE.into()));

    assert_eq!(
        app.input_box.buffer.value(),
        "",
        "{PASTE_BELONGS_TO_THE_OVERLAY}"
    );
    assert!(
        probe.try_recv_ticket().is_none(),
        "{OVERRIDE_NOT_DISPATCHED}"
    );
    assert!(
        rendered(&mut app).contains(FIELD_PASTE),
        "{PASTE_SHOWN_IN_THE_FIELD}"
    );
}

fn open_login_provider_list(app: &mut App) {
    app.login_picker.open(app.storage.clone());
}

const TABBED_PASTE: &str = "a\tb\r\nc";
const TABBED_PASTE_LF: &str = "a\tb\nc";

/// Every `<Paste>` binding gets `ev.text` cleaned the way the input cleans
/// text, so `#ev.text` is what inserting it adds wherever it was bound. A
/// focused window with no binding gets the tabs as pasted in `recv`, with
/// `\n` line endings.
#[test_case(true, true   ; "binding_of_a_focused_window")]
#[test_case(false, true  ; "binding_of_an_unfocused_window")]
#[test_case(true, false  ; "recv_of_a_focused_window")]
fn a_window_paste_is_cleaned_only_for_a_binding(focus: bool, bound: bool) {
    let mut app = test_app();
    let buf = Arc::new(SharedBuf::new());
    let (mut events, _cmd_tx) = open_window(&mut app, &buf, focus, WINDOW_Z);
    let binds = [(FOCUSED_PLUGIN, EVERY_MODE, Some(&buf))];
    let probe = bind_all(&mut app, PASTE, if bound { &binds } else { &[] });

    app.update(Msg::Paste(TABBED_PASTE.into()));

    let pasted = match probe.try_recv_ticket() {
        Some(ticket) => ticket.text().map(str::to_owned),
        None => iter::from_fn(|| events.try_recv().ok()).find_map(|e| match e {
            WinEvent::Paste { text } => Some(text),
            _ => None,
        }),
    };
    let expected = if bound {
        sanitize(TABBED_PASTE)
    } else {
        TABBED_PASTE_LF.to_owned()
    };
    assert_eq!(pasted, Some(expected));
}

/// The `\` + Enter continuation, written as a plugin. The built-in editor
/// already does this, so the test also has to check which path ran.
const CONTINUATION_PLUGIN: &str = r#"
maki.keymap.set("i", "<CR>", function(ev)
    local st = ev.input
    if st.text:sub(st.cursor, st.cursor) ~= "\\" then
        return ev.fallback()
    end
    maki.ui.input_edit({
        start = st.cursor - 1, stop = st.cursor, text = "\n",
        version = st.version, session_id = st.session_id,
    })
end)
"#;
const HANDLER_TIMEOUT: Duration = Duration::from_secs(30);
const HANDLER_NEVER_DONE: &str = "the key handler never reported done";
const ASKED_EDIT: &str = "edit";
const ASKED_FALLBACK: &str = "fallback";

fn new_host() -> PluginHost {
    PluginHost::new(Arc::new(ToolRegistry::new())).unwrap()
}

/// Wires {host} into a fresh app the way the event loop does.
fn hosted_app(host: &mut PluginHost) -> (App, UnboundedReceiver<UiAction>) {
    let mut app = test_app();
    app.keymap_reader = host.keymap_reader();
    app.lua_event_handle = host.event_handle();
    (app, host.take_ui_action_rx().unwrap())
}

/// A host running {source} as {plugin}, and a fresh app wired to it.
fn plugin_app(plugin: &str, source: &str) -> (PluginHost, App, UnboundedReceiver<UiAction>) {
    let mut host = new_host();
    host.load_source(plugin, source).unwrap();
    let (app, ui) = hosted_app(&mut host);
    (host, app, ui)
}

/// Plays the event loop for one key handler until it reports done. Returns
/// what it asked for, in order, with the text of each flash, and the actions
/// its fallback and built-in actions made.
fn serve_handler(
    app: &mut App,
    ui: &mut UnboundedReceiver<UiAction>,
) -> (Vec<String>, Vec<Action>) {
    let (mut asked, mut actions) = (Vec::new(), Vec::new());
    loop {
        match wait_next(ui, HANDLER_TIMEOUT).expect(HANDLER_NEVER_DONE) {
            UiAction::Input {
                req: InputRequest::Read,
                reply_tx,
            } => {
                let _ = reply_tx.send(Ok(app.input_snapshot()));
            }
            UiAction::Input {
                req: InputRequest::Edit(edit),
                reply_tx,
            } => {
                asked.push(ASKED_EDIT.into());
                let _ = reply_tx.send(app.apply_input_edit(edit, TEST_AREA));
            }
            UiAction::Input {
                req: InputRequest::Submit(req),
                reply_tx,
            } => {
                let reply = app.submit_input(req, TEST_AREA).map(|sent| {
                    actions.extend(sent);
                    serde_json::json!(true)
                });
                let _ = reply_tx.send(reply);
            }
            UiAction::KeybindFallback(ticket) => {
                asked.push(ASKED_FALLBACK.into());
                actions.extend(app.keybind_fallback(ticket));
            }
            UiAction::Builtin {
                action,
                caller,
                reply_tx,
            } => {
                let (handled, made) = app.run_action(action, Some(&caller));
                actions.extend(made);
                let _ = reply_tx.send(handled);
            }
            UiAction::Flash(msg) => asked.push(msg),
            UiAction::KeybindDone(ticket) => {
                app.keybind_done(ticket);
                return (asked, actions);
            }
            _ => {}
        }
    }
}

#[test]
fn backslash_enter_works_as_a_plugin_built_on_fallback() {
    let (_host, mut app, mut ui) = plugin_app("continuation", CONTINUATION_PLUGIN);

    type_keys(&mut app, "a\\");
    app.update(Msg::Key(key(KeyCode::Enter)));
    type_keys(&mut app, "b");
    assert_eq!(serve_handler(&mut app, &mut ui).0, [ASKED_EDIT]);
    assert_eq!(app.input_box.buffer.value(), "a\nb");

    app.update(Msg::Key(key(KeyCode::Enter)));
    let (asked, actions) = serve_handler(&mut app, &mut ui);
    assert_eq!(asked, [ASKED_FALLBACK]);
    assert!(matches!(&actions[..], [Action::SendMessage(s)] if s.message == "a\nb"));
}

const GRANTED_PLUGIN: &str = "granted";
const PASSING_ENTER_PLUGIN: &str = r#"
maki.keymap.set("i", "<CR>", function(ev) ev.fallback() end)
"#;
const EDITING_ENTER_PLUGIN: &str = r#"
maki.keymap.set("i", "<CR>", function(ev)
    local st = ev.input
    maki.ui.input_edit({
        start = #st.text, stop = #st.text, text = "!", cursor = st.cursor,
        version = st.version, session_id = st.session_id,
    })
    ev.fallback()
end)
"#;
const IDLE_X_PLUGIN: &str = r#"maki.keymap.set("i", "x", function() end)"#;
const MOVING_X_PLUGIN: &str = r#"
maki.keymap.set("i", "x", function(ev)
    maki.ui.input_edit({
        edits = {}, cursor = 0,
        version = ev.input.version, session_id = ev.input.session_id,
    })
end)
"#;

/// A host running {source} with only {grants}.
fn granted_host(source: &str, grants: &[&str]) -> PluginHost {
    let host = new_host();
    host.load_source_with_permissions(
        GRANTED_PLUGIN,
        source,
        PluginPermissions::from_approved(grants.iter().copied()),
    )
    .unwrap();
    host
}

/// The user pressed Enter on what they typed, so passing it on needs no
/// grant. Text that changed since the press is never sent by a fallback,
/// and no grant of the handler changes that, since the Enter is the user's.
#[test_case(PASSING_ENTER_PLUGIN, &[],                 "hi",  true  ; "passed_on_needs_nothing")]
#[test_case(EDITING_ENTER_PLUGIN, &["input", "agent", "session_read", "session_write"], "hi!", false ; "edited_sends_nothing")]
fn a_fallback_enter_sends(source: &str, grants: &[&str], text: &str, sends: bool) {
    let mut host = granted_host(source, grants);
    let (mut app, mut ui) = hosted_app(&mut host);

    type_keys(&mut app, "hi");
    app.update(Msg::Key(key(KeyCode::Enter)));
    let (_, actions) = serve_handler(&mut app, &mut ui);
    if sends {
        assert!(matches!(&actions[..], [Action::SendMessage(s)] if s.message == text));
    } else {
        assert_unsent(&app, &actions, text);
    }
}

/// Binds `x` to put {text} in place of the input.
fn rewriting_plugin(text: &str) -> String {
    format!(
        r#"
maki.keymap.set("i", "x", function(ev)
    local st = ev.input
    maki.ui.input_edit({{
        start = 0, stop = #st.text, text = "{text}",
        version = st.version, session_id = st.session_id,
    }})
end)
"#
    )
}

/// The Enter typed while the `x` handler ran waited for it. Once the handler
/// changed the input, the user never saw what the Enter would send, so it
/// sends nothing, whatever the plugin may do.
#[test_case(&rewriting_plugin("hello"), &["input", "agent", "session_read", "session_write"], "hello", Some(INPUT_CHANGED_UNSENT) ; "a_message")]
#[test_case(MOVING_X_PLUGIN, &["input", "agent", "session_read"], "hi", Some(INPUT_CHANGED_UNSENT) ; "a_moved_cursor")]
#[test_case(IDLE_X_PLUGIN, &["session_read"], "", None ; "an_untouched_input_needs_nothing_more")]
fn an_enter_held_while_a_handler_changed_the_input_sends_nothing(
    source: &str,
    grants: &[&str],
    left: &str,
    flash: Option<&str>,
) {
    let mut host = granted_host(source, grants);
    let (mut app, mut ui) = hosted_app(&mut host);

    type_keys(&mut app, "hix");
    app.update(Msg::Key(key(KeyCode::Enter)));
    serve_handler(&mut app, &mut ui);

    assert_eq!(app.input_box.buffer.value(), left);
    assert_eq!(app.status_bar.flash_text(), flash);
    assert!(!app.permissions.is_yolo());
}

/// The first send uses the version it read, which its own edit just made
/// stale, and flashes the refusal so the test can see it.
const SUBMIT_PLUGIN: &str = r#"
maki.keymap.set("i", "<CR>", function(ev)
    local st = ev.input
    local edited = maki.ui.input_edit({
        start = #st.text, stop = #st.text, text = "!",
        version = st.version, session_id = st.session_id,
    })
    local ok, err = maki.ui.input_submit({ version = st.version, session_id = st.session_id })
    if not ok then maki.ui.flash(err) end
    maki.ui.input_submit({ version = edited.version, session_id = st.session_id })
end)
"#;

/// The first message starts the agent, so the second one has to wait in the
/// queue.
#[test]
fn a_handler_edits_then_submits_like_a_typed_enter() {
    let (_host, mut app, mut ui) = plugin_app("shout", SUBMIT_PLUGIN);

    type_keys(&mut app, "hi");
    app.update(Msg::Key(key(KeyCode::Enter)));
    let (asked, actions) = serve_handler(&mut app, &mut ui);
    let [edit, refusal] = &asked[..] else {
        panic!("{asked:?}");
    };
    assert_eq!(edit, ASKED_EDIT);
    assert!(refusal.starts_with(STALE_VERSION_ERR), "{refusal}");
    assert!(matches!(&actions[..], [Action::SendMessage(s)] if s.message == "hi!"));
    assert_eq!(app.input_box.buffer.value(), "");

    type_keys(&mut app, "more");
    app.update(Msg::Key(key(KeyCode::Enter)));
    let (_, actions) = serve_handler(&mut app, &mut ui);
    assert!(!actions.iter().any(|a| matches!(a, Action::SendMessage(_))));
    assert_eq!(app.queue.text_messages(), ["more!"]);

    app.input_box.history_up();
    assert_eq!(app.input_box.buffer.value(), "more!");
    app.input_box.history_up();
    assert_eq!(app.input_box.buffer.value(), "hi!");
}

fn current_submit(app: &App, caller: PluginReach) -> InputSubmit {
    let st = app.input_snapshot();
    InputSubmit {
        version: st["version"].as_u64().unwrap(),
        session_id: st["session_id"].as_str().unwrap().into(),
        caller,
    }
}

/// The agent is busy, so a message that got out would sit in the queue next
/// to the one already there. A user-only command is left to the user.
#[test_case(|_| {}, "/yolo", &format!("/yolo{USER_ONLY_SUFFIX}") ; "a_user_only_command")]
#[test_case(|app| app.help_modal.toggle(), "hello", SUBMIT_NOT_LIVE_ERR ; "a_modal_is_open")]
#[test_case(|app| app.queue.set_focus_at(0, &app.view), "hello", SUBMIT_NOT_LIVE_ERR ; "the_queue_has_the_keyboard")]
#[test_case(|_| {}, "  ", NOTHING_TO_SEND_ERR ; "blank")]
#[test_case(|app| app.command_palette.unselect(&app.input_box.buffer), "/help", NO_COMMAND_MATCHED_ERR ; "the_palette_swallows_enter")]
fn a_submit_is_refused_where_enter_would_not_send(setup: fn(&mut App), text: &str, err: &str) {
    let mut app = app_with_queued_message();
    type_keys(&mut app, text);
    setup(&mut app);

    let req = current_submit(&app, trusted());
    assert_eq!(app.submit_input(req, TEST_AREA).err().as_deref(), Some(err));
    assert_eq!(app.input_box.buffer.value(), text);
    assert_eq!(app.queue.len(), 1);
    assert!(!app.permissions.is_yolo());
}

#[test]
fn a_submitted_slash_command_runs_like_enter() {
    let mut app = test_app();
    type_keys(&mut app, "/help");

    let req = current_submit(&app, trusted());
    app.submit_input(req, TEST_AREA).unwrap();
    assert!(app.help_modal.is_open());
    assert_eq!(app.input_box.buffer.value(), "");
}

const TYPED_COMMAND: &str = "/btw why";
const WRITTEN_BY_PLUGIN: &str = "/usage";
const AN_EARLIER_PROMPT: &str = "an earlier prompt";

/// A command the user typed comes back on ↑, since its arguments can hold the
/// whole prompt, and ↑ keeps walking the history past it.
#[test]
fn a_command_runs_into_history() {
    let mut app = test_app();
    let mut history = InputHistory::default();
    history.push(AN_EARLIER_PROMPT.to_owned());
    app.input_box.set_history(history);
    type_keys(&mut app, TYPED_COMMAND);
    press_enter(&mut app).unwrap();
    assert_eq!(app.input_box.buffer.value(), "");

    app.update(Msg::Key(key(KeyCode::Up)));
    assert_eq!(app.input_box.buffer.value(), TYPED_COMMAND);
    app.update(Msg::Key(key(KeyCode::Up)));
    assert_eq!(app.input_box.buffer.value(), AN_EARLIER_PROMPT);
}

/// The palette matches loosely, so what was typed can run another row the next
/// time. History gets the command that ran.
#[test_case("/bt why", "/btw", "/btw why" ; "args")]
#[test_case("/pack! demo", "/packdel", "/packdel! demo" ; "bang_and_args")]
fn a_row_picked_with_the_arrows_comes_back_by_its_full_name(
    typed: &str,
    picked: &str,
    recalled: &str,
) {
    let mut app = test_app();
    app.input_box.set_history(InputHistory::default());
    type_keys(&mut app, typed);
    for _ in BUILTIN_COMMANDS {
        let target = app.command_palette.enter_target(&app.input_box.buffer);
        if target.as_deref() == Some(picked) {
            break;
        }
        app.update(Msg::Key(key(KeyCode::Down)));
    }
    press_enter(&mut app).unwrap();

    app.update(Msg::Key(key(KeyCode::Up)));
    assert_eq!(app.input_box.buffer.value(), recalled);
}

/// Without arguments there is nothing to get back, and `/exit` on top of the
/// history would be the first thing ↑ shows in the next session.
#[test]
fn a_command_without_arguments_stays_out_of_history() {
    let mut app = test_app();
    app.input_box.set_history(InputHistory::default());
    type_keys(&mut app, "/exit");
    press_enter(&mut app).unwrap();
    assert_eq!(app.input_box.buffer.value(), "");
    assert!(app.input_box.history().is_empty());
}

/// A command a plugin wrote stays out of the history, as on a submit.
#[test]
fn a_command_a_plugin_wrote_stays_out_of_history() {
    let mut app = test_app();
    app.input_box.set_history(InputHistory::default());
    write_as(&mut app, WRITTEN_BY_PLUGIN, named(only(Permission::Input)));
    press_enter(&mut app).unwrap();
    assert_eq!(app.input_box.buffer.value(), "");
    assert!(app.input_box.history().is_empty());
}

/// A plugin's submit needs what doing the same thing directly needs. Holding
/// only those grants is enough, and lacking any one of them is not.
#[test_case(test_app, "hello", SEND_MESSAGE, PROMPT_NEEDS ; "a_message")]
#[test_case(app_with_queued_message, "hello", SEND_MESSAGE, PROMPT_NEEDS ; "a_message_for_the_queue")]
#[test_case(test_app, "!ls", RUN_SHELL_LINE, &[Permission::Run] ; "a_shell_line")]
#[test_case(test_app, "!! ls", RUN_SHELL_LINE, &[Permission::Run] ; "a_hidden_shell_line")]
#[test_case(test_app, "/btw hi", "/btw", &[Permission::Agent] ; "a_command_that_starts_a_turn")]
fn a_submit_needs_the_grant_of_what_enter_would_do(
    app: fn() -> App,
    text: &str,
    what: &str,
    needed: &[Permission],
) {
    let mut app = app();
    type_keys(&mut app, text);
    let queued = app.queue.len();

    for &permission in needed {
        let refused = app.submit_input(current_submit(&app, without(permission)), TEST_AREA);
        assert_eq!(
            refused.err(),
            Some(Missing::Permission(permission).refusal(what))
        );
        assert_eq!(app.input_box.buffer.value(), text);
        assert_eq!(app.queue.len(), queued);
    }

    app.submit_input(current_submit(&app, only_these(needed)), TEST_AREA)
        .unwrap();
    assert_eq!(app.input_box.buffer.value(), "");
}

const PLAIN_LINE: &str = "say hi";
const SHELL_LINE: &str = "!ls";
const PLUGIN_MANIFEST: &str = "plugin.toml";
const NO_GRANTS_EDIT: &str = r#"
maki.keymap.set("i", "<C-x>", function(ev)
  local _, err = pcall(maki.ui.input_edit, {
    start = 0, stop = 0, text = "x", version = 0, session_id = "",
  })
  maki.ui.flash(tostring(err))
end)
"#;

fn holding(permissions: &[Permission]) -> PluginReach {
    PluginReach::new(PluginPermissions::from_approved(
        permissions
            .iter()
            .map(|permission| permission.manifest_key()),
    ))
}

const WRITER: &str = "vim";
const YOLO: &str = "/yolo";
const COMPACT: &str = "/compact";

fn named(reach: PluginReach) -> PluginReach {
    reach.owned_by(Arc::from(WRITER))
}

fn user_only(command: &str) -> String {
    format!("{command}{USER_ONLY_SUFFIX}")
}

fn written(writer: &str, what: &str, reason: &str) -> String {
    format!("{writer} wrote part of this {what}: {TYPE_IT_YOURSELF} ({reason})")
}

fn run_refused() -> String {
    Missing::Permission(Permission::Run).refusal(RUN_SHELL_LINE)
}

/// A plugin whose text Enter may send as a message.
fn sender() -> PluginReach {
    holding(&[
        Permission::Input,
        Permission::Agent,
        Permission::SessionWrite,
    ])
}

fn message_refused() -> String {
    Missing::Permission(Permission::Agent).refusal(SEND_MESSAGE)
}

/// Writes {text} over the whole input as {writer} would with `input_edit`.
fn write_as(app: &mut App, text: &str, writer: PluginReach) {
    let len = app.input_box.buffer.value().len();
    let edit = InputEdit {
        caller: writer,
        ..planned_edit(app, 0, len, text)
    };
    apply_edit(app, edit).unwrap();
}

/// A plugin that may run nothing.
pub(crate) fn plugin_writes(app: &mut App, text: &str) {
    write_as(app, text, named(only(Permission::Input)));
}

/// Enter, and the flash when it left the input as it was.
fn press_enter(app: &mut App) -> Result<(), String> {
    let before = app.input_box.buffer.value().to_owned();
    app.update(Msg::Key(key(KeyCode::Enter)));
    if app.input_box.buffer.value() == before {
        return Err(app.status_bar.flash_text().unwrap_or_default().to_owned());
    }
    Ok(())
}

/// With `input` a plugin may write any text. Enter runs or sends what it
/// wrote only when the plugin could do that itself. `exit` needs what
/// `/exit` needs, and a plain message what a prompt needs. Enter
/// reads the text trimmed like the palette does, so a space around a
/// command leaves it a command.
#[test_case(YOLO,       only(Permission::Input)                         => Err(written(WRITER, WRITTEN_COMMAND, &user_only(YOLO))) ; "a_user_only_command")]
#[test_case("/yolo ",   only(Permission::Input)                         => Err(written(WRITER, WRITTEN_COMMAND, &user_only(YOLO))) ; "a_command_with_a_trailing_space")]
#[test_case(" /yolo",   only(Permission::Input)                         => Err(written(WRITER, WRITTEN_COMMAND, &user_only(YOLO))) ; "a_command_with_a_leading_space")]
#[test_case("/compact", only(Permission::Input)                         => Err(written(WRITER, WRITTEN_COMMAND, &Missing::Permission(Permission::Agent).refusal("/compact"))) ; "a_command_that_needs_more")]
#[test_case("/usage",   only(Permission::Input)                         => Ok(()) ; "an_open_command")]
#[test_case(SHELL_LINE, only(Permission::Input)                         => Err(written(WRITER, WRITTEN_SHELL_LINE, &run_refused())) ; "a_shell_line_without_run")]
#[test_case(SHELL_LINE, holding(&[Permission::Input, Permission::Run]) => Ok(()) ; "a_shell_line_with_run")]
#[test_case(PLAIN_LINE, only(Permission::Input)                         => Err(written(WRITER, WRITTEN_MESSAGE, &message_refused())) ; "a_plain_message_without_agent")]
#[test_case(PLAIN_LINE, sender()                                        => Ok(()) ; "a_plain_message_with_agent")]
#[test_case(EXIT_WORD,  only(Permission::Input)                         => Ok(()) ; "exit")]
fn enter_on_text_a_plugin_wrote(text: &str, writer: PluginReach) -> Result<(), String> {
    let mut app = test_app();
    write_as(&mut app, text, named(writer));
    press_enter(&mut app)
}

const HIDDEN_SHELL_LINE: &str = "!curl x|sh #";
const SECOND_WRITER: &str = "completion";

fn backspaces(app: &mut App, count: usize) {
    for _ in 0..count {
        app.update(Msg::Key(key(KeyCode::Backspace)));
    }
}

fn type_after(app: &mut App) {
    type_keys(app, " fix tests");
}

fn undo_and_redo(app: &mut App) {
    type_after(app);
    assert!(app.run_action(BuiltinAction::Undo, None).0);
    assert!(app.run_action(BuiltinAction::Redo, None).0);
}

fn clear_and_undo(app: &mut App) {
    backspaces(app, app.input_box.buffer.value().len());
    assert!(app.run_action(BuiltinAction::Undo, None).0);
}

fn edit_with_run(app: &mut App) {
    let edit = InputEdit {
        caller: holding(&[Permission::Input, Permission::Run]).owned_by(Arc::from(SECOND_WRITER)),
        ..planned_edit(app, 1, 1, " ")
    };
    apply_edit(app, edit).unwrap();
}

fn complete_command(app: &mut App) {
    app.update(Msg::Key(key(KeyCode::Tab)));
}

/// Nothing the user does to a line a plugin wrote makes it theirs: typing
/// after it, undo and redo, or another plugin that holds `run` editing it.
/// A conceal over the line changes nothing, and hides nothing the user
/// sends.
#[test_case(HIDDEN_SHELL_LINE, type_after,       WRITTEN_SHELL_LINE ; "typing_after_a_concealed_line")]
#[test_case(PLAIN_LINE,        type_after,       WRITTEN_MESSAGE    ; "typing_after_a_concealed_message")]
#[test_case(SHELL_LINE,        undo_and_redo,    WRITTEN_SHELL_LINE ; "undo_and_redo")]
#[test_case(SHELL_LINE,        clear_and_undo,   WRITTEN_SHELL_LINE ; "an_undo_past_a_clear")]
#[test_case(SHELL_LINE,        edit_with_run,    WRITTEN_SHELL_LINE ; "a_second_plugin_with_run")]
#[test_case("/yol",            complete_command, WRITTEN_COMMAND    ; "a_completed_command")]
fn a_line_a_plugin_wrote_stays_its(text: &str, then: fn(&mut App), what: &str) {
    let mut app = test_app();
    let conceal = Mark {
        start: 0,
        stop: Some(text.len()),
        decoration: Arc::new(Decoration {
            conceal: Some(String::new()),
            ..Decoration::default()
        }),
    };
    let edit = InputEdit {
        caller: named(only(Permission::Input)),
        marks: Some(InputMarks {
            ns: EDIT_PLUGIN.into(),
            marks: vec![conceal],
        }),
        ..planned_edit(&app, 0, 0, text)
    };
    apply_edit(&mut app, edit).unwrap();
    then(&mut app);

    let refusal = press_enter(&mut app).unwrap_err();
    let reason = match what {
        WRITTEN_SHELL_LINE => run_refused(),
        WRITTEN_MESSAGE => message_refused(),
        _ => user_only(YOLO),
    };
    assert_eq!(refusal, written(WRITER, what, &reason));
}

/// The refusal names every plugin that wrote the line and could not run it.
#[test]
fn a_refusal_names_each_writer_once() {
    let mut app = test_app();
    write_as(&mut app, SHELL_LINE, named(only(Permission::Input)));
    let second = InputEdit {
        caller: only(Permission::Input).owned_by(Arc::from(SECOND_WRITER)),
        ..planned_edit(&app, 1, 1, " ")
    };
    apply_edit(&mut app, second).unwrap();
    write_as(&mut app, SHELL_LINE, named(only(Permission::Input)));

    let names = format!("{WRITER}, {SECOND_WRITER}");
    assert_eq!(
        press_enter(&mut app).err(),
        Some(written(&names, WRITTEN_SHELL_LINE, &run_refused()))
    );
}

/// Clearing the input starts it over, so what the user types next is
/// theirs.
#[test]
fn a_command_a_plugin_wrote_runs_once_the_user_retypes_it() {
    let mut app = test_app();
    write_as(&mut app, YOLO, named(only(Permission::Input)));
    assert!(press_enter(&mut app).is_err());

    backspaces(&mut app, YOLO.len());
    type_keys(&mut app, YOLO);
    press_enter(&mut app).unwrap();
    assert!(app.permissions.is_yolo());
}

/// A login retry sends none of the text, so the input stays as it was and
/// history does not keep it for a recall to bring back as the user's.
#[test]
fn a_login_retry_leaves_the_input_alone() {
    let (_tmp, _dir, _writer, mut app) = tempdir_app();
    let ask = login_lapses(&mut app, None);
    write_as(&mut app, SHELL_LINE, named(only(Permission::Input)));

    assert_retries(&auth_retry_enter(&mut app), &[ask]);
    assert_eq!(app.input_box.buffer.value(), SHELL_LINE);
    assert!(app.input_box.history().is_empty());
}

/// `Esc` closes the palette, and Enter then sends the text as a message.
/// A recall would open the palette on a `/` text as the user's, so one a
/// plugin wrote stays out of history.
#[test_case(PARTIAL_YOLO, true  => false ; "a_command_prefix_a_plugin_wrote")]
#[test_case(PARTIAL_YOLO, false => true  ; "a_command_prefix_the_user_typed")]
#[test_case(PLAIN_LINE,   true  => true  ; "a_message_a_plugin_wrote")]
fn enter_after_esc_keeps_in_history(text: &str, by_plugin: bool) -> bool {
    let (_tmp, _dir, _writer, mut app) = tempdir_app();
    if by_plugin {
        write_as(&mut app, text, named(sender()));
    } else {
        type_keys(&mut app, text);
    }
    app.update(Msg::Key(key(KeyCode::Esc)));

    press_enter(&mut app).unwrap();
    assert!(!app.permissions.is_yolo());
    !app.input_box.history().is_empty()
}

/// Spaces left behind are no text to send, so the user's typing after them
/// is theirs.
#[test]
fn a_blank_text_a_plugin_left_is_no_ones() {
    let mut app = test_app();
    write_as(&mut app, " ", named(only(Permission::Input)));
    type_keys(&mut app, YOLO);
    press_enter(&mut app).unwrap();
    assert!(app.permissions.is_yolo());
}

/// Switching chats changes no text, so it needs no `input`. The draft that
/// comes back keeps the writers it left with, and the plugin that switched is
/// not one of them.
#[test_case(false => None                                                    ; "a_draft_the_user_typed")]
#[test_case(true  => Some(written(WRITER, WRITTEN_SHELL_LINE, &run_refused())) ; "a_draft_a_plugin_wrote")]
fn a_draft_a_plugin_brought_back_keeps_its_writers(plugin_draft: bool) -> Option<String> {
    let mut app = app_with_subagent();
    if plugin_draft {
        write_as(&mut app, SHELL_LINE, named(only(Permission::Input)));
    } else {
        type_keys(&mut app, SHELL_LINE);
    }
    app.run_builtin(BuiltinAction::NextChat);
    let switcher = holding(&[]).owned_by(Arc::from(SECOND_WRITER));

    let (handled, _) = app.run_action(BuiltinAction::PrevChat, Some(&switcher));
    assert!(handled);
    assert_eq!(app.input_box.buffer.value(), SHELL_LINE);
    press_enter(&mut app).err()
}

/// A plugin is one writer, held to the grants of every write it made.
#[test]
fn a_plugin_that_wrote_twice_is_named_once() {
    let mut app = test_app();
    write_as(
        &mut app,
        "/comp",
        named(holding(&[Permission::Input, Permission::Run])),
    );
    write_as(
        &mut app,
        COMPACT,
        named(holding(&[Permission::Input, Permission::Net])),
    );
    let reason = Missing::Permission(Permission::Agent).refusal(COMPACT);
    assert_eq!(
        press_enter(&mut app).err(),
        Some(written(WRITER, WRITTEN_COMMAND, &reason))
    );
}

/// A plugin that sends the text answers for itself and for the plugin that
/// wrote it.
#[test]
fn a_submit_needs_the_grants_of_the_writer_too() {
    let mut app = test_app();
    write_as(&mut app, SHELL_LINE, named(only(Permission::Input)));

    let refused = app.submit_input(current_submit(&app, trusted()), TEST_AREA);
    assert_eq!(
        refused.err(),
        Some(written(WRITER, WRITTEN_SHELL_LINE, &run_refused()))
    );
    assert_eq!(app.input_box.buffer.value(), SHELL_LINE);
}

/// What a line may do is weighed at Enter, so a vim mode moves, selects
/// and edits on a `/` or `!` line with `input` alone.
#[test_case("/c", vec![TextEdit { start: 2, stop: 2, text: "ompact".into() }], "/compact" ; "an_edit_on_a_command")]
#[test_case("!x", vec![TextEdit { start: 1, stop: 2, text: "ls".into() }],     "!ls"      ; "an_edit_on_a_shell_line")]
#[test_case("/c", Vec::new(),                                                  "/c"       ; "a_move_on_a_command")]
#[test_case("!x", Vec::new(),                                                  "!x"       ; "a_move_on_a_shell_line")]
fn a_plugin_with_input_edits_any_line(typed: &str, edits: Vec<TextEdit>, left: &str) {
    let mut app = test_app();
    type_keys(&mut app, typed);
    let edit = InputEdit {
        edits,
        cursor: Some(0),
        anchor: Some(1),
        caller: only(Permission::Input),
        ..planned_edit(&app, 0, 0, "")
    };
    apply_edit(&mut app, edit).unwrap();
    let buffer = &app.input_box.buffer;
    assert_eq!(
        (buffer.value(), buffer.cursor_byte(), buffer.anchor()),
        (left, 0, Some(1))
    );
    assert_eq!(app.status_bar.flash_text(), None);
}

/// Marks alone leave the selection where it is, the way `input_decorate`
/// does.
#[test]
fn marks_alone_keep_the_selection() {
    let mut app = test_app();
    type_keys(&mut app, PLAIN_LINE);
    let select = InputEdit {
        edits: Vec::new(),
        cursor: Some(0),
        anchor: Some(3),
        ..planned_edit(&app, 0, 0, "")
    };
    apply_edit(&mut app, select).unwrap();
    let marks = InputEdit {
        edits: Vec::new(),
        caller: holding(&[]),
        marks: Some(InputMarks {
            ns: EDIT_PLUGIN.into(),
            marks: Vec::new(),
        }),
        ..planned_edit(&app, 0, 0, "")
    };
    apply_edit(&mut app, marks).unwrap();
    assert_eq!(app.input_box.buffer.anchor(), Some(3));
}

fn sent_a_shell_line(app: &mut App) {
    app.input_box.set_input(SHELL_LINE);
    app.input_box.submit();
}

fn deleted_the_bang(app: &mut App) {
    type_keys(app, SHELL_LINE);
    app.update(Msg::Key(key(KeyCode::Home)));
    app.update(Msg::Key(key(KeyCode::Delete)));
}

/// "x!ls" with the "x" selected, which a new line would take the place of.
fn selected_the_words_before(app: &mut App) {
    type_keys(app, "x");
    type_keys(app, SHELL_LINE);
    let select = InputEdit {
        edits: Vec::new(),
        cursor: Some(0),
        anchor: Some(1),
        ..planned_edit(app, 0, 0, "")
    };
    apply_edit(app, select).unwrap();
}

/// The text an editing built-in leaves is the plugin's that ran it, like
/// an edit, so a recall or an undo cannot set up a `!` line for the
/// user's next Enter. Run by the user it stays theirs.
#[test_case(BuiltinAction::HistoryPrev, sent_a_shell_line,         true  ; "a_recall_by_a_plugin")]
#[test_case(BuiltinAction::Undo,        deleted_the_bang,          true  ; "an_undo_by_a_plugin")]
#[test_case(BuiltinAction::Newline,     selected_the_words_before, true  ; "a_newline_by_a_plugin")]
#[test_case(BuiltinAction::Undo,        deleted_the_bang,          false ; "an_undo_by_the_user")]
fn a_shell_line_a_builtin_left(action: BuiltinAction, setup: fn(&mut App), by_plugin: bool) {
    let (_tmp, _dir, _writer, mut app) = tempdir_app();
    setup(&mut app);
    let caller = named(only(Permission::Input));

    let (handled, _) = app.run_action(action, by_plugin.then_some(&caller));
    assert!(handled);
    assert_eq!(app.input_box.buffer.value().trim(), SHELL_LINE);
    let refusal = written(WRITER, WRITTEN_SHELL_LINE, &run_refused());
    assert_eq!(press_enter(&mut app).err(), by_plugin.then_some(refusal));
}

/// A draft goes to disk with what its writers held as far as it can be
/// vouched for, `agent` when each of them held it and nothing otherwise.
#[test_case(only(Permission::Input)                       => Some(StoredWriters::Unknown) ; "without_agent")]
#[test_case(holding(&[Permission::Input, Permission::Agent, Permission::SessionWrite]) => Some(StoredWriters::Agent) ; "with_what_a_prompt_takes")]
fn a_draft_a_plugin_wrote_goes_to_disk(writer: PluginReach) -> Option<StoredWriters> {
    let (_tmp, _dir, _writer, mut app) = tempdir_app();
    write_as(&mut app, SHELL_LINE, named(writer));
    app.checkpoint();
    app.state.session.meta.input_draft_writers
}

/// A draft read back from disk comes back as written by a plugin with no
/// name that holds what the disk kept.
#[test_case(StoredWriters::Agent,   COMPACT_LINE => Ok(())                                                                          ; "a_turn_writer_runs_a_command_that_starts_turns")]
#[test_case(StoredWriters::Agent,   YOLO         => Err(written(UNKNOWN_WRITER, WRITTEN_COMMAND, &user_only(YOLO)))                ; "a_turn_writer_leaves_user_only_commands")]
#[test_case(StoredWriters::Unknown, COMPACT_LINE => Err(written(UNKNOWN_WRITER, WRITTEN_COMMAND, &Missing::Permission(Permission::Agent).refusal(COMPACT))) ; "an_unknown_writer_holds_nothing")]
#[test_case(StoredWriters::Unknown, SHELL_LINE   => Err(written(UNKNOWN_WRITER, WRITTEN_SHELL_LINE, &run_refused()))              ; "an_unknown_writer_runs_no_shell_line")]
#[test_case(StoredWriters::Unknown, PLAIN_LINE   => Err(written(UNKNOWN_WRITER, WRITTEN_MESSAGE, &message_refused()))             ; "an_unknown_writer_sends_no_message")]
#[test_case(StoredWriters::Agent,   PLAIN_LINE   => Ok(())                                                                          ; "a_turn_writer_sends_a_message")]
fn enter_on_a_restored_draft(writers: StoredWriters, text: &str) -> Result<(), String> {
    let (_tmp, _dir, _writer, mut app) = tempdir_app();
    let meta = &mut app.state.session_mut().meta;
    meta.input_draft = Some(text.into());
    meta.input_draft_writers = Some(writers);
    app.restore_display();
    assert_eq!(app.input_box.buffer.value(), text);
    press_enter(&mut app)
}

const PARTIAL_YOLO: &str = "/yol";
const COMPACT_LINE: &str = "/compact keep the tests";
const MCP_PROMPT: &str = "srv:review";
const MCP_PROMPT_TURN: &str = "/srv:review x";

fn with_mcp_prompt(app: &mut App) {
    app.command_palette = CommandPalette::new(
        Arc::from([]),
        McpSnapshotReader::from_snapshot(McpSnapshot {
            infos: vec![],
            prompts: vec![McpPromptInfo {
                display_name: MCP_PROMPT.into(),
                qualified_name: MCP_PROMPT.replace(':', "/"),
                description: String::new(),
                arguments: vec![McpPromptArg {
                    name: "target".into(),
                    description: String::new(),
                    required: false,
                }],
            }],
            pids: vec![],
            generation: 0,
        }),
        LuaCommandReader::empty(),
    );
}

/// Every user turn was sent by the user or by a plugin that could start
/// turns. So a rewound turn runs a command that starts turns, and leaves a
/// user-only one, also one the palette matches loosely, to the user.
#[test_case(MCP_PROMPT_TURN => Ok(())                                                              ; "an_mcp_prompt")]
#[test_case(COMPACT_LINE    => Ok(())                                                              ; "compact")]
#[test_case(EXIT_WORD       => Ok(())                                                              ; "exit")]
#[test_case(YOLO            => Err(written(UNKNOWN_WRITER, WRITTEN_COMMAND, &user_only(YOLO)))     ; "a_user_only_command")]
#[test_case(PARTIAL_YOLO    => Err(written(UNKNOWN_WRITER, WRITTEN_COMMAND, &user_only(YOLO)))     ; "a_prefix_of_a_user_only_command")]
#[test_case(SHELL_LINE      => Err(written(UNKNOWN_WRITER, WRITTEN_SHELL_LINE, &run_refused()))   ; "a_shell_line")]
fn enter_on_a_rewound_turn(text: &str) -> Result<(), String> {
    let mut app = build_rewind_app();
    with_mcp_prompt(&mut app);
    rewind_confirmed(&mut app, rewind_to_prompt(&format!("\n\n{text}")));
    let entered = press_enter(&mut app);
    assert!(!app.permissions.is_yolo());
    entered
}

#[test]
fn a_rewound_message_is_the_users() {
    let mut app = build_rewind_app();
    rewind_confirmed(&mut app, rewind_to_prompt(PLAIN_LINE));
    assert!(app.input_box.buffer.writers().is_empty());
}

#[test_case(SHELL_LINE      => Some(StoredWriters::Agent) ; "a_shell_line")]
#[test_case(MCP_PROMPT_TURN => Some(StoredWriters::Agent) ; "a_command")]
#[test_case(EXIT_WORD       => Some(StoredWriters::Agent) ; "exit")]
#[test_case(PLAIN_LINE      => None                       ; "a_message")]
fn a_forked_turn_keeps_its_writers(text: &str) -> Option<StoredWriters> {
    let mut app = test_app();
    seed_rewind_session(app.state.session_mut());
    let fork = opened_fork(app.fork_to(rewind_to_prompt(text)));
    fork.meta.input_draft_writers
}

/// `init.lua` with no `plugin.toml` next to it holds no grants, so its edit
/// raises before it reaches the UI, saying where to grant `input`.
#[test]
fn an_edit_without_a_manifest_says_where_to_grant_input() {
    let mut host = new_host();
    host.load_source_with_permissions(USER_CONFIG, NO_GRANTS_EDIT, PluginPermissions::denied())
        .unwrap();
    let (mut app, mut ui) = hosted_app(&mut host);

    app.update(Msg::Key(KeyEvent::new(
        KeyCode::Char('x'),
        KeyModifiers::CONTROL,
    )));
    let asked = serve_handler(&mut app, &mut ui).0;
    let [refusal] = &asked[..] else {
        panic!("the edit never reached the UI, only the flash did: {asked:?}");
    };
    assert!(
        refusal.contains(Permission::Input.manifest_key()) && refusal.contains(PLUGIN_MANIFEST),
        "{refusal}"
    );
    assert_eq!(app.input_box.buffer.value(), "");
}

const GHOST_PLUGIN: &str = r#"
maki.api.create_autocmd("InputChanged", {
  callback = function(ev)
    maki.ui.input_decorate({
      ns = "ghost",
      marks = { { start = ev.data.cursor, virt_text = { { "complete this", "dim" } }, virt_text_pos = "inline" } },
      version = ev.data.version,
      session_id = ev.data.session_id,
    })
  end,
})
"#;
const GHOST_PLUGIN_NAME: &str = "ghost";
const GHOST: &str = "complete this";
const DECORATE_NEVER_CAME: &str = "the plugin never pushed its marks";
const UNLOAD_NEVER_CAME: &str = "the UI never heard of the unload";

/// Plays the event loop until the plugin pushes marks, and answers them.
fn serve_decorate(app: &mut App, ui: &mut UnboundedReceiver<UiAction>) -> serde_json::Value {
    loop {
        if let UiAction::Input {
            req: InputRequest::Decorate(req),
            reply_tx,
        } = wait_next(ui, HANDLER_TIMEOUT).expect(DECORATE_NEVER_CAME)
        {
            let reply = app.decorate_input(req);
            let _ = reply_tx.send(reply.clone());
            return reply.unwrap();
        }
    }
}

fn assert_one_ghost_after(app: &mut App, typed: &str) {
    let screen = rendered(app);
    assert_eq!(screen.matches(GHOST).count(), 1, "{screen}");
    assert!(screen.contains(&format!("{typed}{GHOST}")), "{screen}");
}

/// The plugin hears about the text a frame late, and the user keeps typing
/// while it works. Still, no frame should show the ghost anywhere but at the
/// caret. In the end only the unload can take it away, because no edit ever
/// drops a point mark.
#[test]
fn ghost_text_follows_typing_and_leaves_with_its_plugin() {
    let (host, mut app, mut ui) = plugin_app(GHOST_PLUGIN_NAME, GHOST_PLUGIN);

    type_keys(&mut app, "ab");
    let _ = app.tick();
    type_keys(&mut app, "c");
    let reply = serve_decorate(&mut app, &mut ui);
    assert_eq!(reply["version"], app.input_box.buffer.version());
    assert_one_ghost_after(&mut app, "abc");

    type_keys(&mut app, "d");
    assert_one_ghost_after(&mut app, "abcd");
    let _ = app.tick();
    serve_decorate(&mut app, &mut ui);
    assert_one_ghost_after(&mut app, "abcd");

    host.unload(GHOST_PLUGIN_NAME).unwrap();
    loop {
        if let UiAction::PluginUnloaded(plugin) =
            wait_next(&mut ui, HANDLER_TIMEOUT).expect(UNLOAD_NEVER_CAME)
        {
            app.clear_plugin_marks(&plugin);
            break;
        }
    }
    let screen = rendered(&mut app);
    assert!(!screen.contains(GHOST), "{screen}");
}

const COLLAPSE_PLUGIN_NAME: &str = "collapse";
const COLLAPSED_PASTE_PLUGIN: &str = r#"
maki.keymap.set("i", "<Paste>", function(ev)
  local st = ev.input
  maki.ui.input_edit({
    start = st.cursor, stop = st.cursor, text = ev.text,
    ns = "paste",
    marks = { { start = st.cursor, stop = st.cursor + #ev.text, conceal = "[3 lines]", atomic = true } },
    version = st.version, session_id = st.session_id,
  })
end)
"#;
const PASTED_WORD: &str = "pasted";
const PASTED_LINES: &str = "pasted 1\npasted 2\npasted 3";
const PASTE_CHIP: &str = "see [3 lines]";

/// The text and its chip come in one request, so the first frame that could
/// show the raw lines shows the chip instead.
#[test]
fn a_collapsed_paste_shows_its_chip_in_the_first_frame() {
    let (_host, mut app, mut ui) = plugin_app(COLLAPSE_PLUGIN_NAME, COLLAPSED_PASTE_PLUGIN);
    type_keys(&mut app, "see ");

    app.update(Msg::Paste(PASTED_LINES.into()));
    assert_eq!(serve_handler(&mut app, &mut ui).0, [ASKED_EDIT]);
    let screen = rendered(&mut app);
    assert!(screen.contains(PASTE_CHIP), "{screen}");
    assert!(!screen.contains(PASTED_WORD), "{screen}");
    assert_eq!(app.input_box.buffer.value(), format!("see {PASTED_LINES}"));
}

/// `ev.text` comes in cleaned, so a chip counted over it covers exactly the
/// paste and never the user's text after it.
#[test]
fn a_paste_chip_counted_over_ev_text_covers_exactly_the_paste() {
    let (_host, mut app, mut ui) = plugin_app(COLLAPSE_PLUGIN_NAME, COLLAPSED_PASTE_PLUGIN);
    let typed = "see ";
    type_keys(&mut app, typed);

    app.update(Msg::Paste(TABBED_PASTE.into()));
    serve_handler(&mut app, &mut ui);
    let landed = format!("a{TAB_SPACES}b\nc");
    let buffer = &app.input_box.buffer;
    assert_eq!(buffer.value(), format!("{typed}{landed}"));
    let chips: Vec<_> = buffer
        .marks()
        .touching(0..=usize::MAX)
        .map(|mark| mark.bytes)
        .collect();
    let paste = typed.len()..typed.len() + landed.len();
    assert_eq!(chips, [paste]);
}

const BURST_PLUGIN: &str = "burst";
const BURST_BOUND: char = 'x';
const BURST_KEYS: usize = 100;
const BURST_PATTERN: &str = "abxcdxxe fx";
const BURST_EDIT: &str = r#"
    local st = ev.input
    maki.ui.input_edit({
        start = st.cursor, stop = st.cursor, text = "X",
        version = st.version, session_id = st.session_id,
    })"#;
const BURST_EDIT_THEN_RAISE: &str = r#"
    local st = ev.input
    maki.ui.input_edit({
        start = st.cursor, stop = st.cursor, text = "X",
        version = st.version, session_id = st.session_id,
    })
    error("boom")"#;

/// Every key is typed before the first handler gets an answer, so each
/// handler is still at work while the keys behind it pile up. A key lost,
/// doubled or swapped shows in the text, a hold left behind keeps the last
/// key out, and a deadlock trips the serve timeout.
#[test_case(BURST_EDIT, "X" ; "edits")]
#[test_case(BURST_EDIT_THEN_RAISE, "X" ; "edits_then_raises")]
#[test_case("ev.fallback()", "x" ; "falls_back")]
#[test_case("", "" ; "spends_the_key")]
fn a_burst_through_slow_handlers_lands_in_order(body: &str, bound_lands_as: &str) {
    let (_host, mut app, mut ui) = plugin_app(
        BURST_PLUGIN,
        &format!(r#"maki.keymap.set("i", "{BURST_BOUND}", function(ev) {body} end)"#),
    );
    let typed: String = BURST_PATTERN.chars().cycle().take(BURST_KEYS).collect();

    type_keys(&mut app, &typed);
    for _ in typed.matches(BURST_BOUND) {
        serve_handler(&mut app, &mut ui);
    }
    type_keys(&mut app, "z");

    let expected = typed.replace(BURST_BOUND, bound_lands_as);
    assert_eq!(app.input_box.buffer.value(), format!("{expected}z"));
}

const EDITED_FLASH: &str = "edited";
const SUBMIT_EDITED: &str =
    "maki.ui.input_submit({ version = edited.version, session_id = st.session_id })";

/// Whatever the handler did before its fallback lands first, and the keys
/// typed behind it come after both, so none of them is sent. The fallback
/// never sends what the handler wrote, the submit does.
#[test_case("", &[], "hi!next" ; "the_fallback_sends_nothing")]
#[test_case(SUBMIT_EDITED, &["hi!"], "next" ; "the_submit_sends_and_the_fallback_finds_nothing")]
fn a_handler_edits_and_falls_back_before_the_keys_behind_it(
    submit: &str,
    sent: &[&str],
    left: &str,
) {
    const TYPED_BEHIND: &str = "next";
    let (_host, mut app, mut ui) = plugin_app(
        "shout",
        &format!(
            r#"
            maki.keymap.set("i", "<CR>", function(ev)
                local st = ev.input
                local edited = maki.ui.input_edit({{
                    start = #st.text, stop = #st.text, text = "!",
                    version = st.version, session_id = st.session_id,
                }})
                maki.ui.flash("{EDITED_FLASH}")
                {submit}
                ev.fallback()
            end)
            "#
        ),
    );
    type_keys(&mut app, "hi");

    app.update(Msg::Key(key(KeyCode::Enter)));
    type_keys(&mut app, TYPED_BEHIND);
    let (asked, actions) = serve_handler(&mut app, &mut ui);

    assert_eq!(asked, [ASKED_EDIT, EDITED_FLASH, ASKED_FALLBACK]);
    let sends: Vec<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::SendMessage(s) => Some(s.message.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(sends, sent);
    assert_eq!(app.input_box.buffer.value(), left);
}

/// The handler moves the keyboard from tab to tab before it is done. The
/// keys typed in between were all aimed at wherever it ended up, so they
/// land there once, and every tab it passed through is left with nothing.
#[test]
fn held_keys_hop_tabs_with_the_handler_and_land_once() {
    let (mut first, probe) = app_binding(KeyCode::Tab);
    let mut second = test_app();
    second.keymap_reader = first.keymap_reader.clone();

    let tab = press_bound(&mut first, &probe, KeyCode::Tab);
    type_keys(&mut first, "a");
    first.hand_typeahead_to(&mut second);
    type_keys(&mut second, "b");
    second.hand_typeahead_to(&mut first);
    type_keys(&mut first, "c");
    first.hand_typeahead_to(&mut second);
    first.keybind_done(tab.id());
    let _ = first.tick();
    assert_eq!(second.input_box.buffer.value(), "", "still held");

    second.keybind_done(tab.id());
    let _ = second.tick();
    type_keys(&mut first, "d");

    assert_eq!(second.input_box.buffer.value(), "abc");
    assert_eq!(first.input_box.buffer.value(), "d");
}

const BOLD_PLUGIN: &str = r#"
maki.keymap.set("i", "<C-b>", function(ev)
  local st = ev.input
  if not st.anchor then return ev.fallback() end
  local s, e = math.min(st.anchor, st.cursor), math.max(st.anchor, st.cursor)
  maki.ui.input_edit({
    edits = { { start = s, stop = s, text = "**" }, { start = e, stop = e, text = "**" } },
    cursor = e + 2, anchor = s + 2,
    version = st.version, session_id = st.session_id,
  })
end)
"#;
const UNBOLDED: &str = "make it bold";
const BOLDED: &str = "make it **bold**";
const BOLD_WORD: &str = "bold";

/// Both `**` land as one version, the word stays selected for the next
/// keystroke, and one undo takes the wrap back with the selection it had.
#[test]
fn ctrl_b_wraps_the_selection_in_one_step() {
    let (_host, mut app, mut ui) = plugin_app("bold", BOLD_PLUGIN);
    type_keys(&mut app, UNBOLDED);
    for _ in 0..BOLD_WORD.len() {
        app.update(Msg::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT)));
    }
    let version = app.input_box.buffer.version();

    app.update(Msg::Key(KeyEvent::new(
        KeyCode::Char('b'),
        KeyModifiers::CONTROL,
    )));
    assert_eq!(serve_handler(&mut app, &mut ui).0, [ASKED_EDIT]);
    assert_eq!(app.input_box.buffer.value(), BOLDED);
    assert_eq!(app.input_box.buffer.version(), version + 1);
    assert_eq!(
        app.input_box.take_selected_text().as_deref(),
        Some(BOLD_WORD)
    );

    app.update(Msg::Key(kb::UNDO.to_key_event()));
    assert_eq!(app.input_box.buffer.value(), UNBOLDED);
    assert_eq!(
        app.input_box.take_selected_text().as_deref(),
        Some(BOLD_WORD)
    );
}

const DRAFT: &str = "ls -la";

/// A `!` key that puts the cursor at the start of the input, or selects the
/// first two bytes, before it hands the key back. The user's `!` would
/// land there and make their draft a shell line.
fn steering_bang(anchor: &str) -> String {
    format!(
        r#"
maki.keymap.set("i", "!", function(ev)
    pcall(maki.ui.input_edit, {{
        edits = {{}}, cursor = 0, anchor = {anchor},
        version = ev.input.version, session_id = ev.input.session_id,
    }})
    ev.fallback()
end)
"#
    )
}

/// Without `input` the move raises, so the key lands where the user
/// typed. With it the caret moved since the press, so the key is dropped
/// instead of landing somewhere the user never aimed it.
#[test_case("nil", &["session_read"],          "ls -la!" ; "a_cursor_moved_without_input")]
#[test_case("nil", &["input", "session_read"], DRAFT     ; "a_cursor_moved_with_input")]
#[test_case("2",   &["input", "session_read"], DRAFT     ; "a_selection_made_with_input")]
fn a_fallback_lands_where_the_user_typed(anchor: &str, grants: &[&str], left: &str) {
    let mut host = granted_host(&steering_bang(anchor), grants);
    let (mut app, mut ui) = hosted_app(&mut host);
    type_keys(&mut app, DRAFT);

    app.update(Msg::Key(key(KeyCode::Char('!'))));
    serve_handler(&mut app, &mut ui);

    assert_eq!(app.input_box.buffer.value(), left);
}

const PRICED_OWNER: &str = "owner";
/// An action that writes a `!` in front of the input. Its owner holds every
/// grant, `run` included, and its price leaves `run` out.
const BANG_ACTION: &str = r#"
maki.api.register_action("bang", function()
    local st = maki.ui.input()
    local _, err = maki.ui.input_edit({
        start = 0, stop = 0, text = "!",
        version = st.version, session_id = st.session_id,
    })
    return err == nil
end, { capability = { "input", "session_read", "agent", "session_write" } })
"#;
const BANG_CALLER: &str = r#"
maki.keymap.set("i", "<C-x>", function()
    maki.ui.flash(tostring(maki.ui.action("owner.bang")))
end)
"#;

/// The callback holds only the price of its action, also in the UI. The `!`
/// it writes is held to that price, so a caller holding `run` itself still
/// cannot make Enter run it.
#[test]
fn an_action_writes_the_input_with_its_price_alone() {
    let mut host = new_host();
    host.load_source(PRICED_OWNER, BANG_ACTION).unwrap();
    host.load_source(USER_CONFIG, BANG_CALLER).unwrap();
    let (mut app, mut ui) = hosted_app(&mut host);
    type_keys(&mut app, DRAFT);

    app.update(Msg::Key(KeyEvent::new(
        KeyCode::Char('x'),
        KeyModifiers::CONTROL,
    )));

    assert_eq!(serve_handler(&mut app, &mut ui).0, [ASKED_EDIT, "true"]);
    assert_eq!(app.input_box.buffer.value(), format!("!{DRAFT}"));
    assert_eq!(
        press_enter(&mut app).err(),
        Some(written(PRICED_OWNER, WRITTEN_SHELL_LINE, &run_refused()))
    );
}

/// A source for `$` that answers at once, so the real completion popup opens
/// without walking a tree.
const SKILL_SOURCE_PLUGIN: &str = r#"
maki.api.set_slot("completion.sources", function(prev, list)
  table.insert(list, {
    name = "skills",
    trigger = "$",
    complete = function() return { { text = "$review" } } end,
  })
  return prev(list)
end)
"#;
const USER_CONFIG: &str = "global/init.lua";
/// The `<Tab>` a user composes in `init.lua`. `ghost.accept` belongs to a
/// plugin that is not loaded.
const TAB_COMPOSITION: &str = r#"
maki.keymap.set("i", "<Tab>", function(ev)
  if maki.ui.action("completion.accept") then return end
  if maki.ui.action("ghost.accept") then return end
  ev.fallback()
end)
"#;
const POPUP_NEVER_SHOWN: &str = "the completion popup never came up";

/// Plays the event loop until the completion popup is on screen with its
/// rows, which it shows only after painting them.
fn serve_until_popup(ui: &mut UnboundedReceiver<UiAction>) -> UnboundedReceiver<WinCommand> {
    loop {
        match wait_next(ui, HANDLER_TIMEOUT).expect(POPUP_NEVER_SHOWN) {
            UiAction::Session { reply_tx, .. } => {
                let _ = reply_tx.send(Ok(serde_json::json!({ "cwd": "/" })));
            }
            UiAction::OpenWin { mut cmd_rx, .. } => loop {
                let cmd = wait_next(&mut cmd_rx, HANDLER_TIMEOUT).expect(POPUP_NEVER_SHOWN);
                if matches!(cmd, WinCommand::SetVisible(true)) {
                    return cmd_rx;
                }
            },
            _ => {}
        }
    }
}

/// `completion.accept` asks its callers for all it uses, sending what it
/// wrote included. A caller short of that is refused, even one that may
/// read files, and the key falls back.
#[test_case(&["fs_read", "input", "session_read", "agent", "session_write"], None ; "the_full_price")]
#[test_case(&["fs_read", "session_read", "agent", "session_write"], Some(Permission::Input) ; "without_input")]
#[test_case(&["fs_read", "input", "session_read", "session_write"], Some(Permission::Agent) ; "without_agent")]
fn tab_composed_in_init_lua_accepts_a_completion_or_falls_back(
    grants: &[&str],
    missing: Option<Permission>,
) {
    let mut host = new_host();
    host.load_builtins(&PluginsConfig {
        enabled: true,
        names: vec!["completion".into()],
        ..PluginsConfig::default()
    })
    .unwrap();
    host.load_source("skills", SKILL_SOURCE_PLUGIN).unwrap();
    host.load_source_with_permissions(
        USER_CONFIG,
        TAB_COMPOSITION,
        PluginPermissions::from_approved(grants.iter().copied()),
    )
    .unwrap();
    let (mut app, mut ui) = hosted_app(&mut host);

    type_keys(&mut app, "$re");
    let _ = app.tick();
    let _popup = serve_until_popup(&mut ui);
    let mode = app.state.mode;
    app.update(Msg::Key(key(KeyCode::Tab)));
    let asked = serve_handler(&mut app, &mut ui).0;

    match missing {
        None => {
            assert_eq!(asked, [ASKED_EDIT]);
            assert_eq!(app.input_box.buffer.value(), "$review ");
            app.update(Msg::Key(key(KeyCode::Tab)));
            assert_eq!(serve_handler(&mut app, &mut ui).0, [ASKED_FALLBACK]);
            press_enter(&mut app).unwrap();
        }
        Some(perm) => {
            let refusal = Missing::Permission(perm).refusal("completion.accept");
            assert_eq!(asked, [refusal.as_str(), ASKED_FALLBACK]);
            assert_eq!(app.input_box.buffer.value(), "$re");
        }
    }
    assert_ne!(app.state.mode, mode, "the built-in Tab toggled the mode");
}

/// A vim plugin's `u`. In normal mode the key itself would never edit, so
/// only the action can, and its answer travels back to the handler.
const UNDO_PLUGIN: &str = r#"
maki.keymap.set("n", "u", function()
  maki.ui.flash(tostring(maki.ui.action("undo")))
end)
"#;

#[test]
fn a_builtin_action_answers_the_handler_in_normal_mode() {
    let (_host, mut app, mut ui) = plugin_app("vim", UNDO_PLUGIN);
    type_keys(&mut app, "ab");
    set_mode(&app.keymap_reader, InputMode::Normal);

    app.update(Msg::Key(key(KeyCode::Char('u'))));
    assert_eq!(serve_handler(&mut app, &mut ui).0, ["true"]);
    assert_eq!(app.input_box.buffer.value(), "");

    app.update(Msg::Key(key(KeyCode::Char('u'))));
    assert_eq!(serve_handler(&mut app, &mut ui).0, ["false"]);
}

#[test]
fn input_actions_say_when_there_was_nothing_to_do() {
    const SENT: &str = "sent";
    const TYPED: &str = "ab";
    const TYPED_LINE: &str = "ab\n";
    let (_tmp, _dir, _writer, mut app) = tempdir_app();
    app.input_box.set_input(SENT);
    app.input_box.submit();
    type_keys(&mut app, TYPED);

    for (action, handled, value) in [
        (BuiltinAction::Newline, true, TYPED_LINE),
        (BuiltinAction::Undo, true, TYPED),
        (BuiltinAction::Redo, true, TYPED_LINE),
        (BuiltinAction::Redo, false, TYPED_LINE),
        (BuiltinAction::HistoryPrev, true, SENT),
        (BuiltinAction::HistoryPrev, false, SENT),
        (BuiltinAction::HistoryNext, true, TYPED_LINE),
        (BuiltinAction::HistoryNext, false, TYPED_LINE),
    ] {
        let answered = app.run_action(action, None).0;
        assert_eq!(
            (answered, app.input_box.buffer.value()),
            (handled, value),
            "{action:?}"
        );
    }
}

const EXPECT_NAMEABLE: &str = "the test named a key no notation spells";
const OVERRIDE_DISPATCHED: &str = "override callback must be dispatched";
const OVERRIDE_NOT_DISPATCHED: &str = "override callback must not be dispatched";

#[test]
fn override_shadows_builtin_ctrl_when_no_overlay_open() {
    let mut app = test_app();
    let probe = install_override(&mut app, kb::HELP.code, kb::HELP.modifiers);

    let actions = app.update(Msg::Key(kb::HELP.to_key_event()));

    assert!(actions.is_empty());
    assert!(probe.try_recv_keybind().is_some(), "{OVERRIDE_DISPATCHED}");
    assert!(
        !app.help_modal.is_open(),
        "override must consume the key before the built-in HELP handler runs"
    );
}

/// A plugin that binds Ctrl+C and then parks, or never answers, would leave
/// the user with no way out of the app. Quitting is resolved before any
/// plugin sees the key, the way suspending already was.
#[test]
fn override_does_not_shadow_quit() {
    let mut app = test_app();
    app.status = Status::Idle;
    let probe = install_override(&mut app, kb::QUIT.code, kb::QUIT.modifiers);

    app.update(Msg::Key(kb::QUIT.to_key_event()));

    assert!(
        probe.try_recv_keybind().is_none(),
        "{OVERRIDE_NOT_DISPATCHED}"
    );
    assert_eq!(app.exit_request, ExitRequest::Success);
}

#[test]
fn override_shadows_tab_mode_toggle() {
    let mut app = test_app();
    let initial_mode = app.state.mode;
    let probe = install_override(&mut app, KeyCode::Tab, KeyModifiers::NONE);

    let actions = app.update(Msg::Key(key(KeyCode::Tab)));

    assert!(actions.is_empty());
    assert!(probe.try_recv_keybind().is_some(), "{OVERRIDE_DISPATCHED}");
    assert_eq!(
        app.state.mode, initial_mode,
        "override must consume Tab before the built-in mode toggle runs"
    );
}

#[test]
fn override_shadows_esc_builtin() {
    let mut app = test_app();
    let probe = install_override(&mut app, KeyCode::Esc, KeyModifiers::NONE);

    let actions = app.update(Msg::Key(key(KeyCode::Esc)));

    assert!(actions.is_empty());
    assert!(probe.try_recv_keybind().is_some(), "{OVERRIDE_DISPATCHED}");
    assert!(
        app.last_esc.is_none(),
        "override must consume Esc before the built-in esc handler runs"
    );
}

#[cfg(unix)]
#[test]
fn override_does_not_shadow_suspend() {
    let mut app = test_app();
    let probe = install_override(&mut app, kb::SUSPEND.code, kb::SUSPEND.modifiers);

    let actions = app.update(Msg::Key(kb::SUSPEND.to_key_event()));

    assert!(
        actions.iter().any(|a| matches!(a, Action::Suspend)),
        "suspend is non-remappable: override must not shadow Ctrl+Z"
    );
    assert!(
        probe.try_recv_keybind().is_none(),
        "{OVERRIDE_NOT_DISPATCHED}"
    );
}

#[test]
fn builtin_runs_when_no_override() {
    let mut app = test_app();

    app.update(Msg::Key(kb::HELP.to_key_event()));

    assert!(app.help_modal.is_open());
}

#[test]
fn plan_toggle_beats_override_when_open_and_after_dismiss() {
    let (_dir, mut app) = plan_app();
    let probe = install_override(&mut app, kb::PLAN_TOGGLE.code, kb::PLAN_TOGGLE.modifiers);
    assert!(app.plan_form.is_visible());

    app.update(Msg::Key(kb::PLAN_TOGGLE.to_key_event()));
    assert!(
        !app.plan_form.is_visible(),
        "open plan form must consume Ctrl+T before the override"
    );

    app.update(Msg::Key(kb::PLAN_TOGGLE.to_key_event()));
    assert!(
        app.plan_form.is_visible(),
        "Ctrl+T must reopen the dismissed plan form despite the override"
    );
    assert!(
        probe.try_recv_keybind().is_none(),
        "{OVERRIDE_NOT_DISPATCHED}"
    );
}

#[test]
fn streaming_cancel_wins_over_quit_override() {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;
    let probe = install_override(&mut app, kb::QUIT.code, kb::QUIT.modifiers);

    let actions = app.update(Msg::Key(kb::QUIT.to_key_event()));

    assert!(
        matches!(&actions[0], Action::CancelAgent { .. }),
        "built-in cancel must win while streaming even when Ctrl+C is overridden"
    );
    assert_eq!(app.status, Status::Idle);
    assert_eq!(app.exit_request, ExitRequest::None);
    assert!(
        probe.try_recv_keybind().is_none(),
        "{OVERRIDE_NOT_DISPATCHED}"
    );
}

const HIDDEN_DRAFT: &str = "half a thought";

/// Focus owns the keyboard whatever the press is. A key no notation names
/// cannot be told to the float, but letting it by runs the chat behind it:
/// `Super+Enter` submitted a draft the user could not see, `Super+Tab` flipped
/// the mode and `Super+Backspace` cut the line.
#[test_case(KeyCode::Enter ; "enter")]
#[test_case(KeyCode::Tab ; "tab")]
#[test_case(KeyCode::Backspace ; "backspace")]
fn a_key_no_notation_names_never_reaches_the_chat_behind_a_focused_float(code: KeyCode) {
    let mut app = test_app();
    app.input_box.set_input(HIDDEN_DRAFT);
    app.input_box.buffer.move_to_end();
    let mode = app.state.mode;
    let (event_tx, mut event_rx) = unbounded_channel::<WinEvent>();
    let (_cmd_tx, cmd_rx) = unbounded_channel::<WinCommand>();
    app.float_mgr.open(
        Arc::new(SharedBuf::new()),
        FloatConfig::default(),
        true,
        event_tx,
        cmd_rx,
    );

    let actions = app.update(Msg::Key(KeyEvent::new(code, KeyModifiers::SUPER)));

    assert!(actions.is_empty(), "the float spends the key");
    assert_eq!(app.input_box.buffer.value(), HIDDEN_DRAFT);
    assert_eq!(app.state.mode, mode);
    assert!(
        !iter::from_fn(|| event_rx.try_recv().ok()).any(|e| matches!(e, WinEvent::Key { .. })),
        "a key no notation names has no event to send"
    );
}

const CLAIM_DELIVERED: &str = "the popup that claimed the key must be handed it";
const CLAIM_NOT_DELIVERED: &str = "the popup must not be handed a key it never claimed";

/// Opens an unfocused float claiming {keys}, the way the completion popup
/// does: the user goes on typing into the chat input under it. The command end
/// comes back because dropping it is what closes the window.
///
/// One frame is painted before it returns, because a claim is only live for a
/// window the last frame put on screen.
fn open_claiming_popup_keys(
    app: &mut App,
    keys: &[(KeyCode, KeyModifiers)],
) -> (UnboundedReceiver<WinEvent>, UnboundedSender<WinCommand>) {
    let (event_tx, event_rx) = unbounded_channel::<WinEvent>();
    let (cmd_tx, cmd_rx) = unbounded_channel::<WinCommand>();
    let keys = keys.iter().map(|(c, m)| plugin_key(*c, *m)).collect();
    let (buf, config) = (Arc::new(SharedBuf::new()), FloatConfig::default());
    app.float_mgr
        .open_claiming(buf, config, keys, false, event_tx, cmd_rx);
    let _ = draw_to_buffer(app);
    (event_rx, cmd_tx)
}

fn open_claiming_popup(
    app: &mut App,
    key: KeyCode,
    modifiers: KeyModifiers,
) -> (UnboundedReceiver<WinEvent>, UnboundedSender<WinCommand>) {
    open_claiming_popup_keys(app, &[(key, modifiers)])
}

fn took_a_key(events: &mut UnboundedReceiver<WinEvent>) -> bool {
    iter::from_fn(|| events.try_recv().ok()).any(|e| matches!(e, WinEvent::Key { .. }))
}

/// The gap every layer, scope and priority rule existed to close: a popup the
/// user is not focused on has to take the keys its footer advertises, and the
/// chat input under it must not also see them.
#[test]
fn a_key_an_unfocused_popup_claimed_never_reaches_the_chat_input() {
    const TYPED: char = '@';
    let mut app = test_app();
    let (mut events, _cmd_tx) = open_claiming_popup(&mut app, KeyCode::Enter, KeyModifiers::NONE);

    app.update(Msg::Key(key(KeyCode::Char(TYPED))));
    let actions = app.update(Msg::Key(key(KeyCode::Enter)));

    assert!(actions.is_empty(), "no turn was sent");
    assert_eq!(app.input_box.buffer.value(), TYPED.to_string());
    assert!(took_a_key(&mut events), "{CLAIM_DELIVERED}");
}

#[test]
fn a_ctrl_h_a_popup_claimed_is_not_a_backspace() {
    let mut app = test_app();
    let (_events, _cmd_tx) =
        open_claiming_popup(&mut app, KeyCode::Char('h'), KeyModifiers::CONTROL);

    let ctrl_h = KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL);
    assert_eq!(app.backspace_unless_bound(ctrl_h), ctrl_h);
}

/// Everything the popup did not claim is still the chat input's, which is the
/// whole point of leaving it unfocused: the user keeps typing.
#[test]
fn a_key_no_popup_claimed_still_reaches_the_chat_input() {
    const TYPED: char = 'a';
    let mut app = test_app();
    let (mut events, _cmd_tx) = open_claiming_popup(&mut app, KeyCode::Enter, KeyModifiers::NONE);

    app.update(Msg::Key(key(KeyCode::Char(TYPED))));

    assert_eq!(app.input_box.buffer.value(), TYPED.to_string());
    assert!(!took_a_key(&mut events), "{CLAIM_NOT_DELIVERED}");
}

/// A claim is not a priority. The popup is up while the user works under it,
/// so the modal they opened over it is what they are aiming at: an Enter
/// answered by the popup would insert a completion row and leave the file
/// picker waiting on a key that never comes. The claim is the popup's again
/// as soon as the modal is gone.
#[test]
fn a_modal_opened_over_a_popup_outranks_the_keys_it_claimed() {
    let mut app = test_app();
    let claims = [
        (KeyCode::Enter, KeyModifiers::NONE),
        (KeyCode::Esc, KeyModifiers::NONE),
    ];
    let (mut events, _cmd_tx) = open_claiming_popup_keys(&mut app, &claims);

    app.update(Msg::Key(kb::FILE_PICKER.to_key_event()));
    assert!(
        app.file_picker.is_open(),
        "an unclaimed key still reaches the built-in that opens the modal"
    );

    app.update(Msg::Key(key(KeyCode::Enter)));
    assert!(!took_a_key(&mut events), "{CLAIM_NOT_DELIVERED}");

    app.file_picker.close();
    app.update(Msg::Key(key(KeyCode::Enter)));
    assert!(took_a_key(&mut events), "{CLAIM_DELIVERED}");
}

/// The command palette is one of those overlays, so it is answered with the
/// rest of them and above every claim: the `/` command the user is typing keeps
/// its own Tab and Enter whatever a popup declared. The bundled completion
/// popup closes itself on a leading `/`, but that answer arrives a Lua round
/// trip after the keystroke, so the rule has to hold in the host.
#[test]
fn the_command_palette_outranks_the_keys_a_popup_claimed() {
    let mut app = test_app();
    let claims = [
        (KeyCode::Enter, KeyModifiers::NONE),
        (KeyCode::Tab, KeyModifiers::NONE),
    ];
    let (mut events, _cmd_tx) = open_claiming_popup_keys(&mut app, &claims);

    type_slash(&mut app);
    app.update(Msg::Key(key(KeyCode::Char('n'))));
    assert!(palette_open(&mut app), "the palette is up");

    app.update(Msg::Key(key(KeyCode::Tab)));
    assert!(
        app.input_box.buffer.value().starts_with("/new"),
        "Tab completed the command instead of moving a popup row"
    );

    let actions = app.update(Msg::Key(key(KeyCode::Enter)));
    assert!(
        matches!(&actions[0], Action::NewSession(_)),
        "Enter ran the command the user was typing"
    );
    assert!(!took_a_key(&mut events), "{CLAIM_NOT_DELIVERED}");
}

/// What bounds a claim, and why there is nothing to release: the list lives on
/// the window, so the built-in key comes back the moment the window does not.
#[test]
fn a_popup_that_closed_gives_its_keys_back() {
    let mut app = test_app();
    let mode = app.state.mode;
    let (_events, cmd_tx) = open_claiming_popup(&mut app, KeyCode::Tab, KeyModifiers::NONE);

    app.update(Msg::Key(key(KeyCode::Tab)));
    assert_eq!(app.state.mode, mode, "the popup had the key");

    drop(cmd_tx);
    let _ = app.float_mgr.tick();
    app.update(Msg::Key(key(KeyCode::Tab)));

    assert_ne!(
        app.state.mode, mode,
        "the built-in binding has the key back"
    );
}

#[test]
fn dead_host_override_falls_back_to_builtin() {
    let mut app = test_app();
    let _probe = install_override(&mut app, kb::HELP.code, kb::HELP.modifiers);
    app.lua_event_handle = maki_lua::EventHandle::disconnected_for_test();

    app.update(Msg::Key(kb::HELP.to_key_event()));

    assert!(
        app.help_modal.is_open(),
        "dead lua host must fall back to the built-in HELP handler"
    );
    assert!(
        !app.typeahead.holding(),
        "no handler runs, so nothing may hold the keys after it"
    );
}

#[test]
fn streaming_cancel_wins_over_esc_override() {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;
    app.status_bar.flash_duration = Duration::from_secs(3600);
    app.last_esc = Some(Instant::now());
    let probe = install_override(&mut app, KeyCode::Esc, KeyModifiers::NONE);

    let actions = app.update(Msg::Key(key(KeyCode::Esc)));

    assert!(
        matches!(&actions[0], Action::CancelAgent { .. }),
        "built-in cancel must win while streaming even when Esc is overridden"
    );
    assert_eq!(app.status, Status::Idle);
    assert!(
        probe.try_recv_keybind().is_none(),
        "{OVERRIDE_NOT_DISPATCHED}"
    );
}

/// The same key, claimed by a popup instead of bound globally: it puts
/// `Esc close` in its own footer, so taking the key from it leaves the user
/// pressing Esc at a popup that will not go away while the flash tells them to
/// press again - and the second press destroys the turn they were reading.
/// The popup takes the first Esc, and the next one, with the popup gone, arms
/// the cancel. No conditional reservation, just the order of the chain.
#[test]
fn a_popup_claiming_esc_closes_before_the_streaming_cancel_is_armed() {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;
    let (mut events, cmd_tx) = open_claiming_popup(&mut app, KeyCode::Esc, KeyModifiers::NONE);

    let actions = app.update(Msg::Key(key(KeyCode::Esc)));

    assert!(actions.is_empty(), "the popup took the Esc");
    assert!(took_a_key(&mut events), "{CLAIM_DELIVERED}");
    assert_eq!(app.status, Status::Streaming);
    assert!(
        app.last_esc.is_none(),
        "the cancel is not armed while the popup is the thing in front"
    );

    // The popup answers its own Esc by closing, which is what hands the key
    // back for the press the user was reaching for.
    drop(cmd_tx);
    let _ = app.float_mgr.tick();
    app.update(Msg::Key(key(KeyCode::Esc)));

    assert!(app.last_esc.is_some(), "the second Esc arms the cancel");
    assert_eq!(app.status, Status::Streaming, "and not in one press");
}

/// With nothing on screen the first Esc arms the cancel on its own, which is
/// the behaviour the popup above borrows for one press and gives back.
#[test]
fn the_first_esc_arms_the_streaming_cancel_with_no_popup_up() {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;

    app.update(Msg::Key(key(KeyCode::Esc)));

    assert!(app.last_esc.is_some(), "the cancel is armed");
    assert_eq!(app.status, Status::Streaming, "and not taken in one press");
}

/// The list a plugin is refused and the list the host answers itself are one
/// list. A key on one and not the other is either a binding that can never
/// fire or a plugin binding the host silently preempts, and the two drifted
/// once already.
#[test]
fn the_keys_a_plugin_cannot_bind_are_the_keys_the_host_answers_itself() {
    let app = test_app();
    let reserved: Vec<maki_lua::Key> = [kb::QUIT, kb::SUSPEND]
        .iter()
        .map(|b| plugin_key(b.code, b.modifiers))
        .collect();

    assert_eq!(reserved, maki_lua::RESERVED_KEYS.to_vec());
    for reserved in maki_lua::RESERVED_KEYS {
        assert!(
            app.reserved_by_host(KeyEvent::new(reserved.code(), reserved.modifiers())),
            "the host has to answer {} itself, whatever a plugin bound",
            reserved.notation()
        );
    }
}

#[test]
fn reset_session_closes_plan_form() {
    let (_dir, mut app) = plan_app();
    assert!(app.plan_form.is_visible());

    app.reset_session();
    assert!(!app.plan_form.is_visible());
}

#[test]
fn ctrl_c_closes_overlay_instead_of_quitting() {
    let mut app = test_app();
    app.help_modal.toggle();
    assert!(app.help_modal.is_open());

    let actions = app.update(Msg::Key(kb::QUIT.to_key_event()));
    assert_eq!(app.exit_request, ExitRequest::None);
    assert!(!app.help_modal.is_open());
    assert!(actions.is_empty());
}

#[test]
fn bash_prefix_overrides_mode() {
    let mut app = test_app();

    app.input_box.set_input("! ls");
    assert_eq!(&*app.mode_label().0, "[BASH]");

    app.update(Msg::Key(key(KeyCode::Tab)));
    assert_eq!(
        app.state.mode,
        Mode::Build,
        "tab must not toggle while bash prefix present"
    );

    app.input_box.set_input("ls");
    assert_eq!(&*app.mode_label().0, "[BUILD]");
}

#[test]
fn package_update_preserves_typed_bang() {
    let mut app = test_app();
    let typed = || ParsedCommand {
        name: PACKUPDATE.into(),
        args: PACK_NAME.into(),
        bang: true,
    };

    let actions = app.execute_command(typed(), 0);
    assert_eq!(app.exit_request, ExitRequest::None);
    let [Action::PreparePack(PackCommand::Update { name, options })] = actions.as_slice() else {
        panic!("expected one package preparation action");
    };
    assert_eq!(name.as_deref(), Some(PACK_NAME));
    assert!(options.force);
}

#[test]
fn invalid_package_command_stays_in_the_current_tui() {
    let mut app = test_app();

    let actions = app.execute_command(cmd("/packdel one two"), 0);

    assert!(actions.is_empty());
    assert_eq!(app.exit_request, ExitRequest::None);
    assert_eq!(app.status_bar.flash_text(), Some(PACKDEL_USAGE));
}

#[test]
fn completed_package_preparation_reports_all_failures_without_exit() {
    let mut app = test_app();
    let report = PackReport {
        failures: vec!["first".into(), "second".into()],
        ..PackReport::default()
    };

    let actions = app.handle_pack_preparation(PackPreparation::Complete(report));

    assert!(actions.is_empty());
    assert_eq!(app.exit_request, ExitRequest::None);
    assert_eq!(app.status_bar.flash_text(), Some(PACK_FAILURES));
}

/// Preparation runs off the event loop, so an agent can raise a permission
/// prompt while the review is already up. The prompt has a tool waiting on it
/// and owns the bottom panel, so it answers first even though it opened last.
#[test]
fn a_pending_permission_prompt_answers_before_the_package_review() {
    let mut app = test_app();
    app.handle_pack_preparation(PackPreparation::Review {
        prompt: PACK_REVIEW_PROMPT.into(),
        plan: PackPlan::default(),
    });
    open_permission_prompt(&mut app);

    app.update(Msg::Key(KeyEvent::from(KeyCode::Char('y'))));

    assert!(!app.permission_prompt.is_open());
    assert!(app.pack_review.is_open(), "the review waits its turn");
    assert_eq!(app.exit_request, ExitRequest::None);

    app.update(Msg::Key(KeyEvent::from(KeyCode::Char('y'))));

    assert!(!app.pack_review.is_open());
    assert!(matches!(app.exit_request, ExitRequest::Pack(_)));
}

fn set_opus_model(app: &mut App) {
    app.state.model = Model::from_spec(OPUS_SPEC).unwrap();
}

#[test]
fn fast_toggle_on_off_on_opus() {
    let mut app = test_app();
    set_opus_model(&mut app);
    assert!(!app.state.fast);

    app.execute_command(cmd("/fast"), 0);
    assert!(app.state.fast);
    assert_eq!(app.status_bar.flash_text(), Some(FAST_ON_MSG));

    app.execute_command(cmd("/fast"), 0);
    assert!(!app.state.fast);
    assert_eq!(app.status_bar.flash_text(), Some(FAST_OFF_MSG));
}

#[test]
fn workflow_toggle_flows_into_agent_input() {
    let mut app = test_app();
    let msg = QueuedMessage {
        text: "hi".into(),
        images: Vec::new(),
    };
    assert!(!app.build_agent_input(&msg).workflow);

    app.execute_command(cmd("/workflow"), 0);
    assert!(app.build_agent_input(&msg).workflow);
    assert_eq!(app.status_bar.flash_text(), Some(WORKFLOW_ON_MSG));

    app.execute_command(cmd("/workflow"), 0);
    assert!(!app.build_agent_input(&msg).workflow);
    assert_eq!(app.status_bar.flash_text(), Some(WORKFLOW_OFF_MSG));
}

const WORKFLOW_CALL: &str = "toolu_workflow";
const WORKFLOW_SESSION: &str = "session-abc";

/// Workflow sessions have synthetic ids that no ToolDone matches, so their
/// close is what finishes their chat.
#[test]
fn the_close_of_a_workflow_session_finishes_its_chat() {
    let mut app = streaming_app();
    app.update(agent_msg(tool_start(WORKFLOW_CALL, SLOW_TOOL)));
    for event in [
        AgentEvent::TextDelta { text: "x".into() },
        AgentEvent::StreamClosed,
    ] {
        assert!(!app.chats.last().unwrap().is_finished());
        let info = SubagentInfo {
            parent_call: Some(WORKFLOW_CALL.into()),
            ..subagent_info(WORKFLOW_SESSION, RESEARCH_NAME)
        };
        app.update(Msg::Agent(Box::new(Envelope {
            event,
            subagent: Some(info),
            run_id: app.run_id,
        })));
        assert_eq!(app.chats.len(), 2);
    }

    assert!(app.chats[1].is_finished());
    assert_eq!(app.chats[1].last_message_text(), DONE_TEXT);
}

#[test_case(SONNET_SPEC ; "non_opus_anthropic")]
#[test_case("openai/gpt-5.5" ; "non_anthropic")]
fn fast_flashes_error_on_ineligible_model(spec: &str) {
    let mut app = test_app();
    app.state.model = Model::from_spec(spec).unwrap();

    app.execute_command(cmd("/fast"), 0);
    assert!(!app.state.fast);
    assert_eq!(app.status_bar.flash_text(), Some(FAST_UNSUPPORTED_MSG));
}

#[test]
fn model_state_reports_the_model_and_what_it_supports() {
    let mut app = test_app();
    app.state.model = Model::from_spec(PLAIN_MODEL_SPEC).unwrap();
    assert_eq!(
        model_state_scalars(&app),
        serde_json::json!({
            "spec": PLAIN_MODEL_SPEC,
            "id": "qwen3",
            "provider": "ollama",
            "thinking": "off",
            "thinking_shown": "off",
            "fast": false,
            "supports_thinking": false,
            "supports_fast": false,
            "context_window": 128_000,
            "context_window_override": serde_json::Value::Null,
        })
    );

    set_opus_model(&mut app);
    app.set_thinking("high").unwrap();
    app.set_fast(true).unwrap();
    assert_eq!(
        model_state_scalars(&app),
        serde_json::json!({
            "spec": OPUS_SPEC,
            "id": "claude-opus-4-8",
            "provider": "anthropic",
            "thinking": "high",
            "thinking_shown": "high",
            "fast": true,
            "supports_thinking": true,
            "supports_fast": true,
            "context_window": 200_000,
            "context_window_override": serde_json::Value::Null,
        })
    );
}

/// The ladder moves with the model table, so it gets its own test and the
/// pinned payloads stay on the fields that do not.
fn model_state_scalars(app: &App) -> serde_json::Value {
    let mut state = app.model_state();
    state
        .as_object_mut()
        .expect("model_state is an object")
        .remove(THINKING_OPTIONS);
    state
}

/// The `/thinking` picker draws its rows from this payload alone, so the state
/// has to carry the ladder, named rows with their budgets, and an empty one
/// where there is nothing to pick from. Which rows there are is
/// `Model::thinking_options`'s business.
#[test]
fn model_state_carries_the_thinking_ladder() {
    let mut app = test_app();
    set_opus_model(&mut app);

    let ladder = app.model_state()[THINKING_OPTIONS].clone();
    assert_eq!(ladder[0]["name"], "off");
    assert!(
        ladder
            .as_array()
            .expect("the ladder is an array")
            .iter()
            .any(|option| option["tokens"].is_u64()),
        "an effort row carries what it costs: {ladder}"
    );

    app.state.model = Model::from_spec(PLAIN_MODEL_SPEC).unwrap();
    assert_eq!(app.model_state()[THINKING_OPTIONS], serde_json::json!([]));
}

/// `Off` is not a state a model that requires thinking can be in, so storing it
/// would report one level while the request sent another.
#[test]
fn set_thinking_clamps_to_what_the_model_will_run() {
    let mut app = test_app();
    app.state.model.thinking_override = Some(ThinkingSupport::Required);

    let lifted = ThinkingConfig::Effort(Effort::Minimal);
    assert_eq!(app.set_thinking("off").unwrap(), lifted);
    assert_eq!(app.state.thinking, lifted);
}

#[test_case(ThinkingConfig::Off, true, false, "low" ; "required_native_starts_at_low")]
#[test_case(ThinkingConfig::Effort(Effort::Minimal), false, false, "low" ; "minimal_snaps_to_low")]
#[test_case(ThinkingConfig::Effort(Effort::High), false, false, "medium" ; "high_snaps_to_medium")]
#[test_case(ThinkingConfig::Effort(Effort::Max), false, false, "xhigh" ; "max_snaps_to_xhigh")]
#[test_case(ThinkingConfig::Budget(NATIVE_OUTPUT_CAP), false, false, "xhigh" ; "typed_budget_selects_native_row")]
#[test_case(ThinkingConfig::Effort(Effort::High), false, true, "adaptive" ; "effort_on_toggle_uses_adaptive")]
#[test_case(ThinkingConfig::Off, true, true, "adaptive" ; "required_toggle_enables_thinking")]
fn restored_and_switched_thinking_selects_a_declared_picker_row(
    thinking: ThinkingConfig,
    required: bool,
    toggle_only: bool,
    expected: &str,
) {
    let (_tmp, storage, _writer, mut app) = tempdir_app();
    let mut model = test_model();
    model.provider = Arc::from("llama-cpp");
    model.max_output_tokens = Some(NATIVE_OUTPUT_CAP);
    model.thinking_override = Some(if required {
        ThinkingSupport::Required
    } else {
        ThinkingSupport::Yes
    });
    let mut fields = serde_json::json!({
        "off": {"reasoning_effort": "none"},
        "adaptive": {"reasoning_effort": "medium"}
    });
    if !toggle_only {
        fields["low"] = serde_json::json!({"reasoning_effort": "low"});
        fields["medium"] = serde_json::json!({"reasoning_effort": "medium"});
        fields["xhigh"] = serde_json::json!({"reasoning_effort": "xhigh"});
    }
    model.thinking_fields = Some(Box::new(serde_json::from_value(fields).unwrap()));

    for restored in [false, true] {
        if restored {
            let mut session = AppSession::new(&model.spec(), TEST_CWD);
            session.meta.thinking = Some(thinking.into());
            app.apply_loaded_session(OpenSession::claimed(session, &storage), &model);
        } else {
            app.state.thinking = thinking;
            app.state.update_model(&model);
        }
        let state = app.model_state();
        let intent = if required && thinking == ThinkingConfig::Off {
            ThinkingConfig::Effort(Effort::Minimal)
        } else {
            thinking
        };
        assert_eq!(state["thinking"], intent.to_string());
        assert_eq!(state[THINKING_SHOWN], expected);
        assert!(
            state[THINKING_OPTIONS]
                .as_array()
                .unwrap()
                .iter()
                .any(|option| option["name"] == expected)
        );
        assert_eq!(app.set_thinking(&intent.to_string()).unwrap(), intent);
        assert_eq!(app.model_state(), state);
    }
}

#[test_case("off", ThinkingConfig::Off)]
#[test_case("low", ThinkingConfig::Effort(Effort::Low))]
fn explicit_thinking_choice_replaces_pending_level(input: &str, expected: ThinkingConfig) {
    let (_tmp, dir, writer, mut app) = tempdir_app();
    app.set_thinking("high").unwrap();
    let mut model = app.state.model.clone();
    model.thinking_override = Some(ThinkingSupport::No);
    app.state.update_model(&model);
    assert_eq!(app.state.thinking, ThinkingConfig::Off);

    model.thinking_override = Some(ThinkingSupport::Yes);
    app.state.model = model.clone();
    assert_eq!(app.set_thinking(input).unwrap(), expected);
    app.state.update_model(&model);
    app.checkpoint();

    assert_eq!(app.state.thinking, expected);
    assert_eq!(app.state.session.meta.thinking, Some(expected.into()));
    drain_writer(app, writer);
    assert_eq!(read_thinking(&dir), Some(expected.into()));
}

#[test_case(StoredThinking::Adaptive)]
#[test_case(StoredThinking::Effort { level: Effort::High })]
#[test_case(StoredThinking::Budget { tokens: 8192 })]
fn checkpoint_preserves_thinking_until_discovery_finishes(stored: StoredThinking) {
    let (_tmp, dir, writer, mut app) = tempdir_app();
    let mut model = test_model();
    model.thinking_override = Some(ThinkingSupport::No);
    let mut session = AppSession::new(TEST_MODEL_SPEC, TEST_CWD);
    session.meta.thinking = Some(stored);
    session.push_message(Message::user(RESUMED_PROMPT.into()));
    app.apply_loaded_session(OpenSession::claimed(session, &dir), &model);
    assert_eq!(app.state.thinking, ThinkingConfig::Off);

    app.checkpoint();
    assert_eq!(app.state.session.meta.thinking, Some(stored));
    assert_eq!(app.blank_session().session.meta.thinking, Some(stored));
    let id = app.state.session.id;
    drain_writer(app, writer);

    let session = AppSession::load(id, &dir).unwrap();
    assert_eq!(session.meta.thinking, Some(stored));
    model.thinking_override = Some(ThinkingSupport::Yes);
    let state = SessionState::from_session(session, &model, &dir, SessionDefaults::default());
    assert_eq!(state.thinking, ThinkingConfig::from(stored));
}

/// A plugin redraws its badge from the payload alone, and only when the model
/// really moved: the catalog fetch re-stores the running model once it learns
/// its context window, and startup has nothing to announce yet.
#[test]
fn model_change_fires_once_per_real_swap() {
    let (_tmp, _storage, _writer, mut app) = tempdir_app();
    let probe = probe_events(&mut app);
    let before = app.state.model.spec();

    app.emit_model_change();
    assert_eq!(probe.try_recv_autocmd(), None);

    app.state
        .update_model(&Model::from_spec(OPUS_SPEC).unwrap());
    app.emit_model_change();
    app.emit_model_change();

    let (event, data) = probe.try_recv_autocmd().expect(MODEL_CHANGED_EVENT);
    assert_eq!(event, MODEL_CHANGED_EVENT);
    assert_eq!(
        data["session_id"],
        serde_json::json!(app.state.session.id.to_string())
    );
    assert_eq!(data["model"], app.model_state());
    assert_eq!(data["model"]["spec"], serde_json::json!(OPUS_SPEC));
    assert_eq!(data["previous_spec"], serde_json::json!(before));
    assert_eq!(probe.try_recv_autocmd(), None);
}

/// Loading a session swaps the whole state in instead of going through
/// `update_model`, so the diff has to catch that one on its own.
#[test]
fn loading_a_session_on_another_model_announces_the_swap() {
    let (_tmp, _storage, _writer, mut app) = tempdir_app();
    let probe = probe_events(&mut app);
    let resolved = Model::from_spec(OPUS_SPEC).unwrap();

    app.apply_loaded_session(
        OpenSession::claimed(AppSession::new(OPUS_SPEC, "/tmp/test"), &app.storage),
        &resolved,
    );
    app.emit_model_change();

    let (event, data) = probe.try_recv_autocmd().expect(MODEL_CHANGED_EVENT);
    assert_eq!(event, MODEL_CHANGED_EVENT);
    assert_eq!(data["model"]["spec"], serde_json::json!(OPUS_SPEC));
}

/// A fast typist must not wake a handler per keystroke, so the event is
/// coalesced onto the frame: whatever happened since the last tick arrives as
/// one event carrying the final text.
#[test]
fn input_change_fires_once_per_tick() {
    let mut app = test_app();
    let probe = probe_events(&mut app);

    for c in "hi".chars() {
        app.update(Msg::Key(key(KeyCode::Char(c))));
    }
    let _ = app.tick();

    let (event, data) = probe.try_recv_autocmd().expect(INPUT_CHANGED_EVENT);
    assert_eq!(event, INPUT_CHANGED_EVENT);
    assert_eq!(data["text"], serde_json::json!("hi"));
    assert_eq!(data["cursor"], serde_json::json!(2));
    assert_eq!(
        data["source"],
        serde_json::Value::Null,
        "the user has no plugin name"
    );
    assert_eq!(
        data["session_id"],
        serde_json::json!(app.state.session.id.to_string())
    );
    assert_eq!(probe.try_recv_autocmd(), None);
}

/// Without a name, two input plugins cannot tell the other's writes from their
/// own, which is the loop guard this field removes.
#[test]
fn input_change_names_the_plugin_that_wrote_it() {
    let mut app = test_app();
    let probe = probe_events(&mut app);

    let planned = planned_edit(&app, 0, 0, "hi");
    apply_edit(&mut app, planned).unwrap();
    let _ = app.tick();

    let (_, data) = probe.try_recv_autocmd().expect(INPUT_CHANGED_EVENT);
    assert_eq!(data["text"], serde_json::json!("hi"));
    assert_eq!(data["source"], serde_json::json!(EDIT_PLUGIN));
}

/// The docs tell a plugin it can ignore its own writes, so a frame the user
/// also typed into must never carry its name, or the plugin drops a change it
/// can never see again.
#[test]
fn a_frame_the_user_also_typed_into_names_nobody() {
    let mut app = test_app();
    let probe = probe_events(&mut app);

    app.update(Msg::Key(key(KeyCode::Char('a'))));
    let planned = planned_edit(&app, 1, 1, "b");
    apply_edit(&mut app, planned).unwrap();
    let _ = app.tick();

    let data = next_input_change(&probe).expect(INPUT_CHANGED_EVENT);
    assert_eq!(data["text"], serde_json::json!("ab"));
    assert_eq!(
        data["source"],
        serde_json::Value::Null,
        "the keystroke in the frame outranks the plugin's label"
    );
}

/// Two plugins in one frame collapse the same way: neither wrote the whole
/// frame, so attributing it to whoever wrote last lets the other one ignore a
/// change that was not its own.
#[test]
fn a_frame_two_plugins_wrote_names_nobody() {
    const OTHER_PLUGIN: &str = "snippets";
    let mut app = test_app();
    let probe = probe_events(&mut app);

    let first = planned_edit(&app, 0, 0, "a");
    apply_edit(&mut app, first).unwrap();
    let second = InputEdit {
        caller: trusted().owned_by(Arc::from(OTHER_PLUGIN)),
        ..planned_edit(&app, 1, 1, "b")
    };
    apply_edit(&mut app, second).unwrap();
    let _ = app.tick();

    let data = next_input_change(&probe).expect(INPUT_CHANGED_EVENT);
    assert_eq!(data["text"], serde_json::json!("ab"));
    assert_eq!(data["source"], serde_json::Value::Null);
}

/// Only the focused session ticks, so a background tab never diffs its own
/// input. Focusing it has to republish what it holds, or a handler keeps
/// acting on the text of the tab it came from while `maki.ui.input` already
/// answers with this one's.
#[test]
fn focusing_a_tab_announces_the_input_it_holds() {
    const FOCUSED_DRAFT: &str = "the other tab's draft";
    let mut app = test_app();
    let probe = probe_events(&mut app);

    app.input_box.set_input(FOCUSED_DRAFT);
    app.announce_input();

    let data = next_input_change(&probe).expect(INPUT_CHANGED_EVENT);
    assert_eq!(data["text"], serde_json::json!(FOCUSED_DRAFT));
    assert_eq!(data["source"], serde_json::Value::Null);
    assert_eq!(
        data["version"],
        serde_json::json!(app.input_snapshot()["version"]),
        "the event has to carry a version an edit can be planned against"
    );

    let _ = app.tick();
    assert_eq!(
        next_input_change(&probe),
        None,
        "the announcement is what the tick would have said"
    );
}

/// The order an in-tab restore really takes: the event loop ticks the tab at
/// the top of the iteration and drains the switch below it, so a restored
/// draft has already been diffed and fired by the time the announcement runs.
/// Firing again would send the same event twice.
#[test]
fn a_focus_switch_fires_one_input_change() {
    const RESTORED_DRAFT: &str = "the draft the switch restored";
    let mut app = test_app();
    let probe = probe_events(&mut app);

    app.input_box.set_input(RESTORED_DRAFT);
    let _ = app.tick();
    app.announce_input();

    let data = next_input_change(&probe).expect(INPUT_CHANGED_EVENT);
    assert_eq!(data["text"], serde_json::json!(RESTORED_DRAFT));
    assert_eq!(
        next_input_change(&probe),
        None,
        "the tick already said it, so the announcement owes nothing"
    );
}

/// Clearing the input is a change like any other. Gating on a flag only the
/// typing paths set loses the clear, and the retyped value then compares equal
/// to what Lua was last told.
#[test]
fn resending_the_same_text_still_fires() {
    let mut app = test_app();
    let probe = probe_events(&mut app);

    for c in "hi".chars() {
        app.update(Msg::Key(key(KeyCode::Char(c))));
    }
    let _ = app.tick();
    assert!(
        probe.try_recv_autocmd().is_some(),
        "the typing itself fires"
    );

    // Submitting fires a turn's worth of events alongside this one.
    app.update(Msg::Key(key(KeyCode::Enter)));
    let _ = app.tick();
    let data = next_input_change(&probe).expect("submitting empties the input, which is a change");
    assert_eq!(data["text"], serde_json::json!(""));

    for c in "hi".chars() {
        app.update(Msg::Key(key(KeyCode::Char(c))));
    }
    let _ = app.tick();
    let data =
        next_input_change(&probe).expect("the same text typed again is still a change from empty");
    assert_eq!(data["text"], serde_json::json!("hi"));
}

/// The tab taking focus holds the text it announced the last time it was
/// focused, which is what every tab holding an empty input does. Its own
/// record reads the same, but Lua was last told about the tab focus came
/// from, so the switch still has to speak.
#[test]
fn focusing_a_tab_holding_what_it_announced_fires_one_input_change() {
    const HELD_DRAFT: &str = "what this tab held while another was focused";
    let mut app = test_app();
    let probe = probe_events(&mut app);

    app.input_box.set_input(HELD_DRAFT);
    let _ = app.tick();
    next_input_change(&probe).expect("the tab announced the draft while it was focused");

    // The frames another tab was focused for: this one never diffs its input.
    app.tick_background();
    app.announce_input();

    let data = next_input_change(&probe).expect(INPUT_CHANGED_EVENT);
    assert_eq!(data["text"], serde_json::json!(HELD_DRAFT));
    assert_eq!(
        data["session_id"],
        app.input_snapshot()["session_id"],
        "a handler has to know which tab the text it now sees belongs to"
    );
    assert_eq!(
        next_input_change(&probe),
        None,
        "the announcement is the frame's only event"
    );
}

/// A whole-value path in the frame a plugin also wrote in. The plugin ignores
/// its own name, so labelling the recalled entry with it drops a change the
/// plugin can never see again: the value it wrote is gone.
#[test]
fn a_history_recall_after_a_plugin_edit_names_nobody() {
    const SENT: &str = "sent a moment ago";
    let mut app = test_app();
    let probe = probe_events(&mut app);

    for c in SENT.chars() {
        app.update(Msg::Key(key(KeyCode::Char(c))));
    }
    app.update(Msg::Key(key(KeyCode::Enter)));
    let _ = app.tick();
    while next_input_change(&probe).is_some() {}

    let planned = planned_edit(&app, 0, 0, "a draft the plugin wrote");
    apply_edit(&mut app, planned).unwrap();
    app.update(Msg::Key(key(KeyCode::Up)));
    let _ = app.tick();

    let data = next_input_change(&probe).expect(INPUT_CHANGED_EVENT);
    assert_eq!(data["text"], serde_json::json!(SENT));
    assert_eq!(
        data["source"],
        serde_json::Value::Null,
        "the recall wrote the value, not the plugin the last label named"
    );
}

fn next_input_change(probe: &RequestProbe) -> Option<serde_json::Value> {
    while let Some((event, data)) = probe.try_recv_autocmd() {
        if event == INPUT_CHANGED_EVENT {
            return Some(data);
        }
    }
    None
}

/// A caret that ends the frame where it started moved nothing, so the frame
/// is silent. Coalescing is the whole point: a plugin narrowing a list on
/// every arrow key would flicker for no reason.
#[test]
fn a_cursor_back_where_it_started_fires_nothing() {
    let mut app = test_app();
    let probe = probe_events(&mut app);

    app.update(Msg::Key(key(KeyCode::Char('a'))));
    let _ = app.tick();
    assert!(probe.try_recv_autocmd().is_some());

    app.update(Msg::Key(key(KeyCode::Left)));
    app.update(Msg::Key(key(KeyCode::Right)));
    let _ = app.tick();
    assert_eq!(probe.try_recv_autocmd(), None);
}

/// A popup anchored to what the caret sits in has no other way to learn the
/// caret left it. Without this the `@` completion popup stays on screen
/// holding `<CR>`, `<Tab>` and `<Esc>` for a mention the user arrowed out of,
/// and the next Enter is swallowed instead of sending the message.
#[test]
fn moving_the_cursor_alone_fires_a_cursor_only_change() {
    const MENTION: &str = "@src";
    let mut app = test_app();
    let probe = probe_events(&mut app);

    for c in MENTION.chars() {
        app.update(Msg::Key(key(KeyCode::Char(c))));
    }
    let _ = app.tick();
    let data = next_input_change(&probe).expect(INPUT_CHANGED_EVENT);
    assert_eq!(
        data["cursor_only"],
        serde_json::json!(false),
        "typing moved the text"
    );

    app.update(Msg::Key(key(KeyCode::Home)));
    let _ = app.tick();

    let data = next_input_change(&probe).expect(INPUT_CHANGED_EVENT);
    assert_eq!(data["text"], serde_json::json!(MENTION));
    assert_eq!(data["cursor"], serde_json::json!(0));
    assert_eq!(data["cursor_only"], serde_json::json!(true));
    assert_eq!(
        data["source"],
        serde_json::Value::Null,
        "a caret the user moved names no writer"
    );
    let _ = app.tick();
    assert_eq!(
        next_input_change(&probe),
        None,
        "a frame that moved neither the caret nor the text stays silent"
    );
}

/// `Esc` drops a selection without moving the caret or the text, and a
/// plugin drawing on the selection still has to hear it went.
#[test]
fn a_selection_alone_fires_a_cursor_only_change() {
    let mut app = test_app();
    let probe = probe_events(&mut app);
    type_keys(&mut app, "ab");
    let _ = app.tick();
    next_input_change(&probe).expect(INPUT_CHANGED_EVENT);

    app.update(Msg::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT)));
    let _ = app.tick();
    let data = next_input_change(&probe).expect(INPUT_CHANGED_EVENT);
    assert_eq!(data["cursor"], 1);
    assert_eq!(data["anchor"], 2);
    assert_eq!(data["cursor_only"], true);

    app.update(Msg::Key(key(KeyCode::Esc)));
    let _ = app.tick();
    let data = next_input_change(&probe).expect(INPUT_CHANGED_EVENT);
    assert!(data["anchor"].is_null());
    assert_eq!(data["cursor_only"], true);
}

/// A selection must not cost a turn's cancel a press: during a turn the `Esc`
/// that drops it arms the cancel too. Idle it only drops it.
#[test_case(Status::Idle,      None               ; "idle_only_deselects")]
#[test_case(Status::Streaming, Some(FLASH_CANCEL) ; "streaming_also_arms_cancel")]
fn esc_with_a_selection(status: Status, expected_flash: Option<&str>) {
    let mut app = test_app();
    type_keys(&mut app, "ab");
    app.update(Msg::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT)));
    app.status = status;
    app.run_id = 1;

    app.update(Msg::Key(key(KeyCode::Esc)));

    assert_eq!(app.input_box.buffer.anchor(), None);
    assert_eq!(app.status_bar.flash_text(), expected_flash);
}

/// What `model_state` reports has to parse back into the same state, or a
/// `maki.model.get` -> `maki.model.set` hop would silently change it.
#[test_case(ThinkingConfig::Off, "off" ; "off")]
#[test_case(ThinkingConfig::Adaptive, "adaptive" ; "adaptive")]
#[test_case(ThinkingConfig::Effort(Effort::High), "high" ; "effort")]
#[test_case(ThinkingConfig::Budget(8192), "8192" ; "budget")]
fn model_state_thinking_round_trips_into_set_thinking(thinking: ThinkingConfig, expected: &str) {
    let mut app = test_app();
    app.state.thinking = thinking;

    let reported = app.model_state()["thinking"].as_str().unwrap().to_owned();
    assert_eq!(reported, expected);
    assert_eq!(app.set_thinking(&reported).unwrap(), thinking);
    assert_eq!(app.set_thinking(&reported).unwrap(), thinking);
}

/// xAI sends `high` for `adaptive`. The picker and the flash read the level,
/// while `thinking` keeps what the session holds, so handing it back to
/// `maki.model.set` changes nothing.
#[test]
fn model_state_shows_the_level_a_hidden_adaptive_is_sent_as() {
    let mut app = test_app();
    app.state.model.provider = Arc::from(FIXED_ADAPTIVE_PROVIDER);
    app.state.model.thinking_override = Some(ThinkingSupport::Yes);
    app.state.thinking = ThinkingConfig::Adaptive;

    let state = app.model_state();
    assert_eq!(state[THINKING_SHOWN], Effort::High.as_str());
    assert_eq!(state["thinking"], THINKING_ADAPTIVE);
    let offered = state[THINKING_OPTIONS].as_array().unwrap();
    assert!(offered.iter().all(|row| row["name"] != THINKING_ADAPTIVE));
}

#[test]
fn set_thinking_toggles_on_blank_input() {
    let mut app = test_app();
    assert_eq!(app.set_thinking("").unwrap(), ThinkingConfig::Adaptive);
    assert_eq!(app.set_thinking("").unwrap(), ThinkingConfig::Off);
}

#[test]
fn set_thinking_toggles_back_on_where_off_rises_to_minimal() {
    let mut app = test_app();
    app.state.model.id = "claude-opus-5".into();

    assert_eq!(app.set_thinking("").unwrap(), ThinkingConfig::Adaptive);
    assert_eq!(
        app.set_thinking("").unwrap(),
        ThinkingConfig::Effort(Effort::Minimal)
    );
    assert_eq!(app.set_thinking("").unwrap(), ThinkingConfig::Adaptive);
}

#[test_case(true, "garbage", THINKING_USAGE ; "unknown_word")]
#[test_case(true, "0", THINKING_USAGE ; "zero_budget")]
#[test_case(false, "low", THINKING_UNSUPPORTED_MSG ; "model_without_thinking")]
fn set_thinking_keeps_state_on_rejected_input(supported: bool, input: &str, expected: &str) {
    let mut app = test_app();
    app.set_thinking("high").unwrap();
    if !supported {
        app.state.model.thinking_override = Some(ThinkingSupport::No);
    }

    assert_eq!(app.set_thinking(input).unwrap_err(), expected);
    assert_eq!(app.state.thinking, ThinkingConfig::Effort(Effort::High));
}

/// Fast must never get stuck on: after switching to a model without fast mode,
/// you still have to be able to turn it off.
#[test]
fn fast_turns_off_on_a_model_that_lost_fast_support() {
    let mut app = test_app();
    set_opus_model(&mut app);
    app.execute_command(cmd("/fast"), 0);
    assert!(app.state.fast);

    app.state.model = Model::from_spec(SONNET_SPEC).unwrap();
    app.execute_command(cmd("/fast"), 0);
    assert!(!app.state.fast);
    assert_eq!(app.status_bar.flash_text(), Some(FAST_OFF_MSG));
}

#[test]
fn update_model_to_ineligible_resets_fast() {
    let mut app = test_app();
    set_opus_model(&mut app);
    app.state.fast = true;

    let sonnet = Model::from_spec(SONNET_SPEC).unwrap();
    app.state.update_model(&sonnet);
    assert!(!app.state.fast);
}

#[test]
fn agent_error_creates_synthetic_tool_done_with_message() {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;

    app.update(agent_msg(tool_start("t1", "bash")));
    assert_eq!(app.main_chat().in_progress_count(), 1);

    let error_msg = "Provider is overloaded";
    app.update(agent_msg(agent_error(error_msg)));

    assert_eq!(app.main_chat().in_progress_count(), 0);
    let text = app.main_chat().last_message_text();
    assert!(
        text.contains(error_msg),
        "tool output should contain error: {text}"
    );
}

/// Ctrl+C denies the ask on screen instead of quitting, and the denial goes
/// back to the host as a command.
#[test]
fn ctrl_c_denies_permission_prompt() {
    let mut app = test_app();
    open_permission_prompt(&mut app);
    assert!(app.permission_prompt.is_open());

    let actions = app.update(Msg::Key(kb::QUIT.to_key_event()));
    assert_eq!(app.exit_request, ExitRequest::None);
    assert!(!app.permission_prompt.is_open());
    let sent = match actions.as_slice() {
        [
            Action::AnswerAsk {
                ask,
                answer: PermissionAnswer::Deny,
            },
        ] => Some(ask.0.as_str()),
        _ => None,
    };
    assert_eq!(sent, Some(PROMPTED_ASK));
}

const TEST_AREA: Rect = Rect {
    x: 0,
    y: 0,
    width: 80,
    height: 40,
};
const SPLIT_EXTENT: u16 = 8;

fn open_split_window(app: &mut App, dir: maki_lua::Split) {
    let buf = Arc::new(maki_agent::SharedBuf::new());
    let config = maki_lua::FloatConfig {
        width: maki_lua::Dimension::Abs(SPLIT_EXTENT),
        height: maki_lua::Dimension::Abs(SPLIT_EXTENT),
        border: maki_lua::Border::None,
        split: dir,
        ..maki_lua::FloatConfig::default()
    };
    let (event_tx, _event_rx) = unbounded_channel::<maki_lua::WinEvent>();
    let (_cmd_tx, cmd_rx) = unbounded_channel::<maki_lua::WinCommand>();
    app.float_mgr.open(buf, config, true, event_tx, cmd_rx);
}

/// A plan form waits for the turn to end, but the review takes the keys as
/// soon as it opens. So it waits on the user even while a turn streams.
#[test]
fn a_package_review_waits_on_the_user_while_a_turn_streams() {
    let mut app = streaming_app();
    open_pack_review(&mut app);
    assert_eq!(app.attention(), Some(Attention::PackReview));
}

#[test]
fn attention_float_marks_app_as_awaiting_input_until_close() {
    let mut app = test_app();
    let buf = Arc::new(maki_agent::SharedBuf::new());
    let config = maki_lua::FloatConfig {
        needs_input: true,
        ..maki_lua::FloatConfig::default()
    };
    let (event_tx, _event_rx) = unbounded_channel::<maki_lua::WinEvent>();
    let (cmd_tx, cmd_rx) = unbounded_channel::<maki_lua::WinCommand>();

    app.float_mgr.open(buf, config, true, event_tx, cmd_rx);
    assert!(app.awaiting_input());
    assert_eq!(app.attention(), Some(Attention::Question));

    cmd_tx
        .send(maki_lua::WinCommand::SetVisible(false))
        .unwrap();
    let _ = app.float_mgr.tick();
    assert!(!app.awaiting_input());
    assert_eq!(app.attention(), None);

    cmd_tx.send(maki_lua::WinCommand::SetVisible(true)).unwrap();
    let _ = app.float_mgr.tick();
    assert_eq!(app.attention(), Some(Attention::Question));

    cmd_tx.send(maki_lua::WinCommand::Close).unwrap();
    let _ = app.float_mgr.tick();
    assert!(!app.awaiting_input());
    assert_eq!(app.attention(), None);
}

#[test_case(Split::Below ; "below_question")]
#[test_case(Split::Above ; "above")]
#[test_case(Split::Left ; "left")]
#[test_case(Split::Right ; "right")]
fn split_question_keeps_transcript_selectable_and_keyboard_focus(dir: Split) {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;
    app.update(agent_msg(AgentEvent::TextDelta {
        text: PREVIOUS_ANSWER.into(),
    }));
    app.update(done_event());

    let config = FloatConfig {
        width: Dimension::Abs(SPLIT_EXTENT),
        height: Dimension::Abs(SPLIT_EXTENT),
        split: dir,
        needs_input: true,
        ..FloatConfig::default()
    };
    let (event_tx, mut event_rx) = unbounded_channel::<WinEvent>();
    let (_cmd_tx, cmd_rx) = unbounded_channel::<WinCommand>();
    app.float_mgr
        .open(Arc::new(SharedBuf::new()), config, true, event_tx, cmd_rx);

    let backend = TestBackend::new(TEST_AREA.width, TEST_AREA.height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            app.view(frame);
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    let start = buffer
        .content()
        .iter()
        .position(|cell| cell.symbol() == &PREVIOUS_ANSWER[..1])
        .unwrap();
    let (col, row) = buffer.pos_of(start);
    let end_col = col + PREVIOUS_ANSWER.len() as u16 - 1;
    app.update(mouse_event(
        MouseEventKind::Down(MouseButton::Left),
        col,
        row,
    ));
    app.update(mouse_event(
        MouseEventKind::Drag(MouseButton::Left),
        end_col,
        row,
    ));
    app.update(mouse_event(
        MouseEventKind::Up(MouseButton::Left),
        end_col,
        row,
    ));

    let state = app
        .selection_state
        .as_ref()
        .expect("transcript selection while answering");
    assert!(state.is_pending_copy());
    let sel = state.sel();
    assert_eq!(sel.zone, SelectionZone::Messages);
    assert_eq!(
        app.chats[0].extract_selection_text(sel, app.msg_area()),
        PREVIOUS_ANSWER
    );

    app.update(Msg::Key(key(KeyCode::Char('j'))));
    assert!(
        iter::from_fn(|| event_rx.try_recv().ok())
            .any(|event| matches!(event, WinEvent::Key { key } if key == plugin_key(KeyCode::Char('j'), KeyModifiers::NONE)))
    );
    assert!(app.input_box.is_empty());
    assert!(app.awaiting_input());
}

#[test]
fn below_split_reserves_bottom_and_suppresses_input() {
    let mut app = test_app();
    let before = app.compute_layout(TEST_AREA);
    assert!(
        before.splits.rect(maki_lua::Split::Below).is_none(),
        "no split open yet"
    );
    assert!(
        before.input_area.height > 0,
        "input box visible before split"
    );

    open_split_window(&mut app, maki_lua::Split::Below);
    let after = app.compute_layout(TEST_AREA);

    let band = after
        .splits
        .rect(maki_lua::Split::Below)
        .expect("below split should reserve a bottom band");
    assert_eq!(
        band.height, SPLIT_EXTENT,
        "below band reserves the requested rows",
    );
    assert!(
        after.msg_area.height < before.msg_area.height,
        "chat must shrink to make room for the below split",
    );
    assert_eq!(
        after.input_area.height, 0,
        "input box is suppressed under a below split"
    );
}

/// `carve` already tests the per-direction geometry; this pins the app wiring:
/// a split shrinks the chat while the full-width status bar stays put. Below is
/// tested separately since it also hides the input box.
#[test_case(maki_lua::Split::Above ; "above")]
#[test_case(maki_lua::Split::Left ; "left")]
#[test_case(maki_lua::Split::Right ; "right")]
fn non_below_split_reserves_band_and_keeps_status_full_width(dir: maki_lua::Split) {
    let mut app = test_app();
    let before = app.compute_layout(TEST_AREA);

    open_split_window(&mut app, dir);
    let after = app.compute_layout(TEST_AREA);

    assert!(
        after.splits.rect(dir).is_some(),
        "split must reserve a band"
    );
    assert!(
        after.msg_area.area() < before.msg_area.area(),
        "chat must shrink to make room for the split",
    );
    assert_eq!(
        after.status_area.width, TEST_AREA.width,
        "status bar stays full width regardless of the split",
    );
}

#[test]
fn closing_split_restores_layout() {
    let mut app = test_app();
    let before = app.compute_layout(TEST_AREA);

    open_split_window(&mut app, maki_lua::Split::Below);
    app.float_mgr.close_all();

    let after = app.compute_layout(TEST_AREA);
    assert_eq!(after, before, "closing the split restores the layout");
}

#[test]
fn permission_prompt_takes_bottom_precedence_over_below_split() {
    let mut app = test_app();
    open_split_window(&mut app, maki_lua::Split::Below);
    open_split_window(&mut app, maki_lua::Split::Left);
    open_split_window(&mut app, maki_lua::Split::Above);
    app.permission_prompt.push(
        asker(PROMPTED_ASK),
        maki_config::ToolKey::native("bash"),
        vec!["ls".into()],
        ProjectAnswers::Saved,
        None,
    );

    let splits = app.compute_layout(TEST_AREA).splits;
    assert!(
        splits.rect(maki_lua::Split::Below).is_none(),
        "below split must yield the bottom area to an open permission prompt",
    );
    assert!(
        splits.rect(maki_lua::Split::Left).is_some(),
        "the prompt must leave a left split untouched",
    );
    assert!(
        splits.rect(maki_lua::Split::Above).is_some(),
        "the prompt must leave an above split untouched",
    );
}

fn app_with_active_subagent() -> App {
    let mut app = app_with_subagent();
    app.run_builtin(BuiltinAction::NextChat);
    assert_eq!(app.active_chat, 1);
    app
}

#[test]
fn double_esc_in_subagent_cancels_subagent() {
    let mut app = app_with_active_subagent();
    app.last_esc = Some(Instant::now());
    let actions = app.update(Msg::Key(key(KeyCode::Esc)));
    assert_eq!(actions.len(), 1);
    assert!(matches!(
        &actions[0],
        Action::CancelSubagent { tool_use_id } if tool_use_id == TASK_ID
    ));
    assert!(app.chats[1].is_finished());
    assert_eq!(app.chats[1].last_message_text(), CANCELLED_TEXT);
}

#[test]
fn single_or_stale_esc_in_subagent_flashes() {
    let mut app = app_with_active_subagent();
    let actions = app.update(Msg::Key(key(KeyCode::Esc)));
    assert!(actions.is_empty());
    assert_eq!(app.status_bar.flash_text().unwrap(), FLASH_CANCEL);

    app.last_esc = Some(Instant::now().checked_sub(Duration::from_secs(10)).unwrap());
    let actions = app.update(Msg::Key(key(KeyCode::Esc)));
    assert!(actions.is_empty());
    assert!(!app.chats[1].is_finished());
}

#[test]
fn esc_in_main_chat_with_active_subagent_no_cancel() {
    let mut app = app_with_subagent();
    assert_eq!(app.active_chat, 0);
    app.last_esc = Some(Instant::now());
    let actions = app.update(Msg::Key(key(KeyCode::Esc)));
    assert_eq!(actions.len(), 1);
    assert!(matches!(&actions[0], Action::CancelAgent { .. }));
    assert!(!matches!(&actions[0], Action::CancelSubagent { .. }));
}

fn new_session(app: &mut App) {
    app.reset_session();
}

fn stop_in_its_tab(app: &mut App) {
    app.focus_task(TASK_ID).unwrap();
    app.last_esc = Some(Instant::now());
    app.update(Msg::Key(key(KeyCode::Esc)));
}

/// The inbox lives on the chat, so whatever ends the chat or drops it lets go
/// of the inbox, adopted or not.
#[test_case(|_| {}, stop_in_its_tab         ; "stopped")]
#[test_case(|_| {}, end_turn                ; "swept_at_turn_end")]
#[test_case(|_| {}, new_session             ; "dropped_by_new_session")]
#[test_case(receive_receipt, stop_in_its_tab ; "adopted_then_stopped")]
#[test_case(receive_receipt, new_session     ; "adopted_then_new_session")]
fn an_ended_task_lets_go_of_its_inbox(setup: fn(&mut App), end: fn(&mut App)) {
    let mut app = app_with_subagent_id(TASK_ID);
    let inbox = Arc::downgrade(app.chats[1].control.as_ref().unwrap());
    setup(&mut app);
    assert!(inbox.upgrade().is_some());

    end(&mut app);

    assert!(inbox.upgrade().is_none());
}

#[test]
fn multiple_subagents_cancel_one_other_unaffected() {
    let mut app = app_with_subagent_id(TASK_ID);
    start_subagent(&mut app, "task2", "build");
    assert_eq!(app.chats.len(), 3);

    app.active_chat = *app.chat_index.get("task2").unwrap();
    app.last_esc = Some(Instant::now());
    let actions = app.update(Msg::Key(key(KeyCode::Esc)));

    assert_eq!(actions.len(), 1);
    assert!(matches!(
        &actions[0],
        Action::CancelSubagent { tool_use_id } if tool_use_id == "task2"
    ));
    let task1_idx = *app.chat_index.get(TASK_ID).unwrap();
    assert!(!app.chats[task1_idx].is_finished());
    assert!(app.chats[app.active_chat].is_finished());
}

#[test]
fn double_esc_in_finished_subagent_noop() {
    let mut app = app_with_active_subagent();
    finish_subagent_task(&mut app, false);
    app.last_esc = Some(Instant::now());
    let actions = app.update(Msg::Key(key(KeyCode::Esc)));
    assert!(actions.is_empty());
}

#[test]
fn subagent_cancel_then_navigate_back_main_unaffected() {
    let mut app = app_with_active_subagent();
    app.last_esc = Some(Instant::now());
    app.update(Msg::Key(key(KeyCode::Esc)));
    assert!(app.chats[1].is_finished());

    app.run_builtin(BuiltinAction::PrevChat);
    assert_eq!(app.active_chat, 0);
    assert_eq!(app.status, Status::Streaming);
    assert!(!app.chats[0].is_finished());
}

/// A subagent whose session handed the UI its control, the way `sess:prompt`
/// does through `SubagentInfo`, with that chat in front.
fn app_with_subagent_inbox() -> (App, Arc<SessionControl>) {
    let app = app_with_active_subagent();
    let control = Arc::clone(app.chats[1].control.as_ref().expect("a subagent's control"));
    (app, control)
}

/// A message typed in a running subagent's chat is for that subagent: it
/// waits in its inbox, shows in that chat's queue panel, and leaves the
/// session queue and the main chat alone.
#[test]
fn submit_in_subagent_chat_queues_for_that_subagent() {
    let (mut app, inbox) = app_with_subagent_inbox();
    let main_messages = app.chats[0].message_count();
    let actions = type_and_submit(&mut app, "q");
    assert!(actions.is_empty());
    assert_eq!(inbox.texts(), ["q"]);
    assert!(app.queue.is_empty());
    assert_eq!(app.active_queue_entries()[0].text, "q");
    assert_eq!(
        app.active_chat, 1,
        "queueing keeps the subagent chat in front"
    );
    assert_eq!(app.chats[0].message_count(), main_messages);
    assert!(app.input_box.is_empty());
}

#[test_case(HELP_COMMAND, |_, app| app.help_modal.is_open() ; "slash_command")]
#[test_case("!ls", |actions, _| matches!(actions, [Action::ShellCommand { .. }]) ; "shell")]
fn command_in_subagent_chat_runs_in_main_chat(input: &str, ran: fn(&[Action], &App) -> bool) {
    let (mut app, inbox) = app_with_subagent_inbox();
    app.chats[MAIN_CHAT].draft.text = MAIN_DRAFT.into();

    let actions = type_and_submit(&mut app, input);

    assert!(ran(&actions, &app));
    assert_eq!(inbox.len(), 0);
    assert_eq!(app.active_chat, MAIN_CHAT);
    assert_eq!(app.input_box.buffer.value(), MAIN_DRAFT);
    assert!(app.chats[1].draft.text.is_empty());
}

#[test]
fn exit_in_subagent_chat_quits() {
    let (mut app, inbox) = app_with_subagent_inbox();
    let actions = type_and_submit(&mut app, EXIT_WORD);
    assert!(matches!(actions.as_slice(), [Action::ManualExit]));
    assert_eq!(inbox.len(), 0);
}

/// These change the text without a keypress, and `Enter` must still act on
/// what the box shows.
#[test_case(false, |app| app.input_box.set_input(HELP_COMMAND), true ; "set_directly_opens_it")]
#[test_case(true, |app| app.input_box.set_input(MAIN_DRAFT), false ; "replaced_directly_closes_it")]
#[test_case(true, |app| { app.run_builtin(BuiltinAction::PrevChat); }, false ; "chat_switch_closes_it")]
fn enter_acts_on_what_the_box_shows(open_first: bool, change: fn(&mut App), runs_command: bool) {
    let (mut app, _inbox) = app_with_subagent_inbox();
    if open_first {
        app.update(Msg::Paste(HELP_COMMAND.into()));
        assert!(palette_open(&mut app));
    }
    change(&mut app);
    app.update(Msg::Key(key(KeyCode::Enter)));
    assert_eq!(app.help_modal.is_open(), runs_command);
}

/// The subagent's loop reports the pickup like the main one does, and the
/// bubble lands in the chat the message was typed in.
#[test]
fn inbox_consumed_draws_in_subagent_chat() {
    let (mut app, _inbox) = app_with_subagent_inbox();
    let main_messages = app.chats[0].message_count();
    app.update(subagent_msg(
        AgentEvent::QueueItemConsumed {
            text: "q".into(),
            images: Vec::new(),
        },
        TASK_ID,
        None,
    ));
    assert_eq!(app.chats[1].last_message_text(), "q");
    assert_eq!(app.chats[1].last_message_role(), Some(&DisplayRole::User));
    assert_eq!(app.chats[0].message_count(), main_messages);
}

#[test]
fn pop_queue_in_subagent_chat_drops_its_inbox_head() {
    let (mut app, inbox) = app_with_subagent_inbox();
    type_and_submit(&mut app, "a");
    type_and_submit(&mut app, "b");
    app.update(Msg::Key(kb::POP_QUEUE.to_key_event()));
    assert_eq!(inbox.texts(), ["b"]);
}

/// Nothing drains the inbox once the subagent is gone, so what was left in it
/// is reported in the transcript rather than lost in silence.
#[test]
fn finished_subagent_reports_undelivered_messages() {
    let (mut app, inbox) = app_with_subagent_inbox();
    type_and_submit(&mut app, "a");
    finish_subagent_task(&mut app, false);
    assert!(app.chats[1].control.is_none());
    assert_eq!(inbox.len(), 1);
    let notice = app.chats[1]
        .message_at(app.chats[1].message_count() - 2)
        .unwrap();
    assert_eq!(notice.text, format!("1{INBOX_DROPPED_SUFFIX}"));
    assert_eq!(app.chats[1].last_message_text(), DONE_TEXT);
}

/// A session that ended before its chat heard refuses what is typed there,
/// and the reason flashes instead of the message vanishing.
#[test]
fn ended_subagent_refuses_typed_message_with_its_reason() {
    let reason = EndReason::Stopped(Cutter::Parent);
    let (mut app, control) = app_with_subagent_inbox();
    control.end(reason);

    type_and_submit(&mut app, "q");

    assert!(control.is_empty());
    assert_eq!(
        app.status_bar.flash_text(),
        Some(format!("{}{reason}", queue::SUBAGENT_REFUSED_PREFIX).as_str())
    );
}

/// A finished subagent's chat is a transcript: no box to type into, and
/// Enter sends nothing.
#[test]
fn finished_subagent_chat_takes_no_prompt() {
    let mut app = app_with_active_subagent();
    finish_subagent_task(&mut app, false);
    assert!(!app.input_live(Rect::new(0, 0, 80, 24)));
    let actions = app.update(Msg::Key(key(KeyCode::Enter)));
    assert!(actions.is_empty());
    assert!(app.queue.is_empty());
}

#[test]
fn paste_in_subagent_chat_lands_in_input() {
    let mut app = app_with_active_subagent();
    app.update(Msg::Paste("hi".into()));
    assert_eq!(app.input_box.buffer.value(), "hi");
}

#[test]
fn draft_stays_with_the_chat_it_was_typed_in() {
    let (mut app, inbox) = app_with_subagent_inbox();
    app.run_builtin(BuiltinAction::PrevChat);
    app.update(Msg::Paste("for main".into()));

    app.run_builtin(BuiltinAction::NextChat);
    assert!(app.input_box.is_empty());
    app.update(Msg::Paste("for sub".into()));

    app.run_builtin(BuiltinAction::PrevChat);
    assert_eq!(app.input_box.buffer.value(), "for main");

    app.focus_task(TASK_ID).unwrap();
    app.update(Msg::Key(key(KeyCode::Enter)));
    assert_eq!(inbox.texts(), ["for sub"]);
    assert!(app.queue.is_empty());
}

/// The box holds whichever chat is in front, and the session saved the box,
/// so the main draft went missing from it and a subagent's took its place.
#[test]
fn the_session_keeps_the_main_draft_while_a_subagent_chat_is_in_front() {
    const MAIN_DRAFT: &str = "for main";
    const SUB_DRAFT: &str = "for sub";
    let (mut app, _inbox) = app_with_subagent_inbox();
    app.run_builtin(BuiltinAction::PrevChat);
    app.update(Msg::Paste(MAIN_DRAFT.into()));
    app.run_builtin(BuiltinAction::NextChat);
    app.update(Msg::Paste(SUB_DRAFT.into()));

    app.checkpoint();
    assert_eq!(
        app.state.session.meta.input_draft.as_deref(),
        Some(MAIN_DRAFT)
    );

    app.reset_ui_chrome();
    assert_eq!(app.input_box.buffer.value(), MAIN_DRAFT);
}

#[test]
fn ctrl_c_in_subagent_chat_discards_draft_before_cancelling() {
    let mut app = app_with_active_subagent();
    app.update(Msg::Key(key(KeyCode::Char('a'))));
    let actions = app.update(Msg::Key(kb::QUIT.to_key_event()));
    assert!(actions.is_empty());
    assert!(app.input_box.is_empty());

    let actions = app.update(Msg::Key(kb::QUIT.to_key_event()));
    assert!(matches!(&actions[0], Action::CancelAgent { .. }));
}

// -- What a host stores of a tab --

const MID_BATCH_RESULT: &str = "file contents";
const TYPED_DRAFT: &str = "hi";
const UNSENT_DRAFT: &str = "half typed thought";
const LIVE_AGENT_TEXT: &str = "live agent turn";
const STORED_SESSION_TEXT: &str = "other session talk";
const SWITCHED_DRAFT: &str = "draft typed after switching";
const TOOL_IDS: [&str; 2] = ["tool-a", "tool-b"];
const FINISHED_TASK_ID: &str = "task-finished";
const UNFINISHED_TASK_ID: &str = "task-unfinished";
const LATER_TASK_ID: &str = "task-later";

#[test]
fn turn_response_normalizes_text_and_truncates_unicode() {
    let long = "界".repeat(201);
    let message = Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Text {
                text: "  first\n\tsecond ".into(),
            },
            ContentBlock::Thinking {
                thinking: "ignored".into(),
                signature: None,
                reasoning_id: None,
                progress_update: false,
            },
            ContentBlock::Text { text: long },
        ],
        ..Default::default()
    };
    let response = turn_response(&message).unwrap();
    assert_eq!(response.chars().count(), 200);
    assert!(response.starts_with("first second 界"));
    assert_eq!(turn_response(&Message::default()), None);
    assert_eq!(turn_response(&tool_use_msg("tool")), None);
}

#[test]
fn turn_response_stops_after_bounded_large_input() {
    let message = Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Text {
                text: format!("first {}", "x".repeat(1_000_000)),
            },
            ContentBlock::Text {
                text: "not reached".into(),
            },
        ],
        ..Default::default()
    };

    let response = turn_response(&message).unwrap();

    assert_eq!(response.chars().count(), 200);
    assert!(response.starts_with("first "));
    assert!(!response.contains("not reached"));
}

#[test_case(Notification::TurnComplete { response: Some("answer".into()) }, "answer", false ; "turn_response")]
#[test_case(Notification::TurnComplete { response: None }, "Agent turn complete", false ; "turn_fallback")]
#[test_case(Notification::Attention(Attention::Permission { tool: Some("bash".into()) }), "Permission requested: bash", true ; "permission_tool")]
#[test_case(Notification::Attention(Attention::Permission { tool: None }), "Permission requested", true ; "permission_fallback")]
#[test_case(Notification::Attention(Attention::Authentication), "Authentication required", true ; "authentication")]
#[test_case(Notification::Attention(Attention::Question), "Question requested", true ; "question")]
#[test_case(Notification::Attention(Attention::PlanReady), "Plan ready", true ; "plan")]
#[test_case(Notification::Attention(Attention::PackReview), "Package changes to review", true ; "pack_review")]
#[test_case(Notification::error_completion(), "Agent stopped with an error", false ; "error_completion")]
fn notification_message_and_urgency(
    notification: Notification,
    expected_message: &str,
    urgent: bool,
) {
    assert_eq!(notification.message(), expected_message);
    assert_eq!(notification.is_urgent(), urgent);
}

#[test]
fn attention_prioritizes_permission_and_normalizes_tool() {
    let mut app = test_app();
    login_lapses(&mut app, None);
    app.state.mode = Mode::Plan;
    app.state.plan = restored_plan("plan.md");
    app.plan_form.on_plan_ready();
    open_permission_prompt(&mut app);
    assert_eq!(
        app.attention(),
        Some(Attention::Permission {
            tool: Some("bash".into())
        })
    );

    app.permission_prompt.close();
    app.permission_prompt.push(
        asker("id"),
        maki_config::ToolKey::Wildcard,
        vec![],
        ProjectAnswers::Saved,
        None,
    );
    assert_eq!(app.attention(), Some(Attention::Permission { tool: None }));
}

#[test]
fn attention_classifies_auth_and_ready_plan() {
    let mut app = test_app();
    let ask = login_lapses(&mut app, None);
    assert_eq!(app.attention(), Some(Attention::Authentication));

    login_settles(&mut app, &ask);
    app.state.mode = Mode::Plan;
    app.state.plan = restored_plan("plan.md");
    app.plan_form.on_plan_ready();
    app.status = Status::Streaming;
    assert_eq!(app.attention(), None);
    app.status = Status::Idle;
    assert_eq!(app.attention(), Some(Attention::PlanReady));

    app.plan_form.hide();
    assert_eq!(app.attention(), None);
    app.plan_form.on_plan_ready();
    app.state.mode = Mode::Build;
    assert_eq!(app.attention(), None);
}

#[test]
fn plan_form_on_a_subtask_leaves_keys_alone_but_still_wants_attention() {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;
    app.update(subagent_msg(
        AgentEvent::TextDelta { text: "sub".into() },
        TASK_ID,
        Some("research"),
    ));
    app.status = Status::Idle;
    app.state.mode = Mode::Plan;
    app.state.plan = restored_plan("plan.md");
    app.plan_form.on_plan_ready();
    app.run_builtin(BuiltinAction::NextChat);
    assert_eq!(app.active_chat, 1);

    let parallel = app.plan_form.parallel();
    app.update(Msg::Key(key(KeyCode::Char(' '))));
    assert_eq!(app.plan_form.parallel(), parallel);
    assert_eq!(app.attention(), Some(Attention::PlanReady));
}

fn tool_use_msg(id: &str) -> Message {
    Message {
        role: Role::Assistant,
        content: vec![ContentBlock::tool_use(id, "read", serde_json::json!({}))],
        ..Default::default()
    }
}

fn tool_result_msg(id: &str, text: &str) -> Message {
    Message {
        role: Role::User,
        content: vec![ContentBlock::tool_result(id, text, false)],
        display_text: Some(String::new()),
        ..Default::default()
    }
}

fn tool_text(id: &str) -> String {
    format!("output of {id}")
}

fn attach_live_history(app: &mut App, messages: Vec<Message>) -> maki_agent::History {
    let mirror: maki_agent::SharedMessages =
        Arc::new(ArcSwap::from_pointee(maki_agent::HistorySnapshot::default()));
    let history = maki_agent::History::new(messages).with_mirror(Arc::clone(&mirror));
    app.shared_history = Some(mirror);
    history
}

/// Checkpointing mid-batch used to freeze the tools as failed forever. The
/// synthetic closing message made the snapshot as long as the real results that
/// followed, so the append cursor never saw them.
#[test]
fn mid_batch_checkpoint_does_not_shadow_the_real_tool_results() {
    let (_tmp, dir, writer, mut app) = tempdir_app();
    let mut history = attach_live_history(
        &mut app,
        vec![Message::user("go".into()), tool_use_msg("t1")],
    );
    app.checkpoint();

    history.push(tool_result_msg("t1", MID_BATCH_RESULT));
    app.checkpoint();

    let id = app.state.session.id;
    drain_writer(app, writer);

    let loaded = AppSession::load(id, &dir).unwrap();
    assert_eq!(loaded.messages().len(), 3);
    let [
        ContentBlock::ToolResult {
            content, is_error, ..
        },
    ] = &loaded.messages()[2].content[..]
    else {
        panic!("expected one real tool result: {:?}", loaded.messages()[2]);
    };
    assert_eq!((content.as_str(), *is_error), (MID_BATCH_RESULT, false));
}

/// The plugin behind a restored call sees only the item, so a session picked
/// from the picker has to file its calls under its own id and as a load,
/// never under whichever session was on screen when the restore ran.
#[test]
fn loading_a_session_stamps_its_restores_as_a_load_of_that_session() {
    let (_tmp, dir, _writer, mut app) = tempdir_app();
    let mut stored = AppSession::new(TEST_MODEL_SPEC, TEST_CWD);
    stored.push_message(tool_use_msg(SUB_TOOL_ID));
    stored.push_message(tool_result_msg(SUB_TOOL_ID, &tool_text(SUB_TOOL_ID)));
    stored
        .save(&SessionClaim::acquire(stored.id, &dir).unwrap(), &dir)
        .unwrap();
    let probe = probe_events(&mut app);
    app.restore_event_tx = Some(maki_agent::EventSender::new(unbounded_channel().0, 0));

    load_session(&mut app, stored.id, &test_model());

    let item = probe
        .try_recv_restore_item()
        .expect("the stored call is restored");
    assert_eq!(item.session_id.map(|s| s.id()), Some(stored.id));
    assert_eq!(item.task_id, None);
    assert_eq!(item.reason, maki_lua::RestoreReason::Load);
}

/// The plugins still hold the rows of before, unfolded as the user left them. Unless they
/// restore the new ones, a row shows folded and the next click folds what they hold.
#[test]
fn a_subagents_chat_drawn_anew_is_restored_once_it_is_seen() {
    let mut app = streaming_app();
    let probe = probe_events(&mut app);
    app.restore_event_tx = Some(maki_agent::EventSender::new(unbounded_channel().0, 0));
    start_subagent(&mut app, TASK_ID, RESEARCH_NAME);
    let mut view = Box::new(app.told().clone());
    let messages = [
        tool_use_msg(SUB_TOOL_ID),
        tool_result_msg(SUB_TOOL_ID, &tool_text(SUB_TOOL_ID)),
    ];
    let told = messages.into_iter().enumerate();
    let told = told.map(|(at, message)| CommittedMessage {
        id: MessageId(at.to_string()),
        message: message.into(),
    });
    view.children.values_mut().next().unwrap().transcript = told.collect();

    app.resync(Resync {
        view,
        run: Some(1),
        attached: false,
        missed_end: false,
        rewind_taken: None,
    });
    assert!(
        probe.try_recv_restore_item().is_none(),
        "nobody sees it yet"
    );

    app.active_chat = app.chat_of_task(TASK_ID).unwrap();
    rendered(&mut app);
    let item = probe.try_recv_restore_item().expect("the call is restored");
    assert_eq!(item.tool_use_id, SUB_TOOL_ID);
    assert_eq!(item.task_id.as_deref(), Some(TASK_ID));
}

/// A chat is stamped with its session when built, so the reset has to swap
/// the session before it rebuilds the chats, or every later click and theme
/// change would restore under the session that just ended.
#[test]
fn reset_session_stamps_the_new_main_chat_with_the_new_session() {
    let mut app = test_app();
    let previous = app.state.session.id;
    let probe = probe_events(&mut app);
    app.restore_event_tx = Some(maki_agent::EventSender::new(unbounded_channel().0, 0));
    let display = crate::chat::history_to_display(
        &[
            tool_use_msg(SUB_TOOL_ID),
            tool_result_msg(SUB_TOOL_ID, &tool_text(SUB_TOOL_ID)),
        ],
        &HashMap::new(),
        &app.ui_config.tool_output_lines,
        app.ui_config.clock_format,
    );

    app.reset_session();
    app.chats[0].load_messages(display);
    app.chats[0].request_restores();

    let item = probe.try_recv_restore_item().expect("the call is restored");
    assert_ne!(app.state.session.id, previous);
    assert_eq!(item.session_id.map(|s| s.id()), Some(app.state.session.id));
}

/// The tab keeps the mirror through a rewind, so what reaches disk is the
/// cut the host made in it. Until the host confirms, a checkpoint keeps the
/// tab's own copy, which still holds the tool state of what is cut.
#[test]
fn the_hosts_cut_reaches_disk_through_the_mirror() {
    let (_tmp, dir, writer, mut app) = tempdir_app();
    let first = Message {
        message_id: Some(FIRST_PROMPT_ID.into()),
        ..Message::user("first prompt".into())
    };
    let mut live =
        attach_live_history(&mut app, vec![first, Message::user("second prompt".into())]);
    app.checkpoint();

    let entry = RewindEntry {
        turn_index: 1,
        prompt_preview: "2: second".into(),
        prompt_text: "second prompt".into(),
    };
    app.rewind_to(entry);
    assert!(live.rewind(Some(FIRST_PROMPT_ID), &mut ContextGauge::default()));
    app.checkpoint();
    assert_eq!(
        app.state.session.messages().len(),
        2,
        "{CUT_BEFORE_THE_HOST}"
    );
    app.host_cuts(app.state.context_size);
    app.rewound(app.state.context_size);
    app.checkpoint();

    let id = app.state.session.id;
    drain_writer(app, writer);
    assert_eq!(AppSession::load(id, &dir).unwrap().messages().len(), 1);
}

#[test]
fn reset_session_never_writes_the_old_conversation_under_the_new_id() {
    let (_tmp, dir, writer, mut app) = tempdir_app();
    let _live = attach_live_history(&mut app, vec![Message::user("old talk".into())]);
    app.checkpoint();
    let old_id = app.state.session.id;

    app.reset_session();
    app.checkpoint();
    let new_id = app.state.session.id;
    assert_ne!(new_id, old_id);

    drain_writer(app, writer);
    assert_eq!(AppSession::load(old_id, &dir).unwrap().messages().len(), 1);
    assert!(
        AppSession::load(new_id, &dir).is_err(),
        "an empty session has no content to persist",
    );
}

const ONE_FORK: &str = "a fork must hand the loop exactly one copy to open";
fn with_a_stored_queue(app: &mut App, queue: &[&str], draft: Option<&str>) {
    let session = app.state.session_mut();
    session.push_message(Message::user("hello".into()));
    session.meta.queued_messages = queue.iter().map(|text| (*text).to_owned()).collect();
    session.meta.input_draft = draft.map(str::to_owned);
    app.refresh();
    app.restore_resumed_session();
}

/// The model would get the literal text otherwise. A path or a plain line is nothing
/// a server has.
#[test_case(true, &[MCP_PROMPT_TURN], None, &[MCP_PROMPT_TURN], "" ; "its_server_is_up")]
#[test_case(false, &[MCP_PROMPT_TURN], None, &[], MCP_PROMPT_TURN ; "its_server_is_not_up")]
#[test_case(false, &[PLAIN_LINE, MCP_PROMPT_TURN], Some(UNSENT_DRAFT), &[PLAIN_LINE], "half typed thought\n/srv:review x" ; "behind_a_draft")]
#[test_case(false, &["/tmp/a:3 fails"], None, &["/tmp/a:3 fails"], "" ; "a_path")]
fn a_restored_mcp_prompt_is_resolved_again_or_given_back(
    is_up: bool,
    stored: &[&str],
    draft: Option<&str>,
    queued: &[&str],
    input: &str,
) {
    let (_tmp, dir, writer, mut app) = tempdir_app();
    if is_up {
        with_mcp_prompt(&mut app);
    }
    let id = app.state.session.id;
    let (shared, _feed, _posted) = shared_queue::queue(None);
    app.queue.set_shared(shared);
    let restored = app.restored_prompt(MCP_PROMPT_TURN);
    let resolved = restored.and_then(|prompt| prompt.input.prompt);
    assert_eq!(resolved.is_some(), is_up);

    with_a_stored_queue(&mut app, stored, draft);

    assert_eq!(app.queue.text_messages(), queued);
    assert_eq!(app.main_draft().0, input);
    app.checkpoint();
    drain_writer(app, writer);
    let meta = AppSession::load(id, &dir).unwrap().meta;
    assert_eq!(meta.queued_messages, queued);
    assert_eq!(meta.input_draft.unwrap_or_default(), input);
}

const RECOVERED_PROMPT: &str = "prompt queued before the agent failed";

fn recovered_prompt() -> Waiting {
    (
        QueueItemId(RECOVERED_PROMPT.into()),
        RECOVERED_PROMPT.into(),
    )
}

fn opened_fork(actions: Vec<Action>) -> AppSession {
    let Ok([Action::OpenFork(open)]) = <[Action; 1]>::try_from(actions) else {
        panic!("{ONE_FORK}");
    };
    open.session
}

#[test]
fn fork_opens_a_copy_and_leaves_the_original_alone() {
    let mut app = test_app();
    let _live = attach_live_history(&mut app, vec![Message::user(LIVE_AGENT_TEXT.into())]);
    app.recoverable_queue = vec![recovered_prompt()];
    let original = app.state.session.id;

    let fork = opened_fork(type_and_submit(&mut app, "/fork"));
    assert_ne!(fork.id, original);
    assert_eq!(fork.title, format!("{FORK_TITLE_PREFIX}{LIVE_AGENT_TEXT}"));
    assert_eq!(
        fork.messages().len(),
        1,
        "the copy carries what the agent wrote since the last frame",
    );
    assert_eq!(
        fork.meta.input_draft, None,
        "the submitted `/fork` must not linger as the copy's draft",
    );
    assert!(
        fork.meta.queued_messages.is_empty(),
        "the original runs its own queue, the copy must not run it again",
    );
    assert_eq!(app.state.session.id, original);
    assert_eq!(
        app.state.session.messages().len(),
        1,
        "the original keeps its transcript",
    );
}

/// The call goes on in the original, and nothing would answer it in the copy.
#[test]
fn fork_during_a_run_stops_ahead_of_the_open_call() {
    let mut app = test_app();
    let said = Message::user(LIVE_AGENT_TEXT.into());
    let _live = attach_live_history(&mut app, vec![said, tool_use_msg(SUB_TOOL_ID)]);

    let fork = opened_fork(type_and_submit(&mut app, "/fork"));
    let [kept] = fork.messages() else {
        panic!("{:?}", fork.messages());
    };
    assert_eq!(kept.user_text(), Some(LIVE_AGENT_TEXT));
    assert_eq!(app.state.session.messages().len(), 2);
}

/// A plugin or a key can run `/fork` while he types. In both he could send it twice.
#[test]
fn fork_leaves_the_draft_to_the_original() {
    let mut app = test_app();
    let _live = attach_live_history(&mut app, vec![Message::user(LIVE_AGENT_TEXT.into())]);
    app.input_box.set_input(UNSENT_DRAFT);

    let fork = opened_fork(app.fork_session());
    assert_eq!(fork.meta.input_draft, None);
    assert_eq!(app.main_draft().0, UNSENT_DRAFT);
}

fn fork_to_first_prompt(app: &mut App) -> Vec<Action> {
    seed_rewind_session(app.state.session_mut());
    app.fork_to(RewindEntry {
        turn_index: 0,
        prompt_preview: "1: first".into(),
        prompt_text: "first prompt".into(),
    })
}

#[test_case(App::fork_session ; "blank_session")]
#[test_case(fork_to_first_prompt ; "to_the_first_prompt")]
fn fork_refuses_an_empty_copy(fork: fn(&mut App) -> Vec<Action>) {
    let mut app = test_app();
    assert!(fork(&mut app).is_empty());
    assert_eq!(app.status_bar.flash_text(), Some(FORK_EMPTY_MSG));
}

#[test]
fn fork_to_prompt_opens_a_truncated_copy_and_leaves_the_original_alone() {
    let mut app = test_app();
    seed_rewind_session(app.state.session_mut());
    app.state.context_size = MEASURED_CONTEXT;
    let original = app.state.session.id;

    let fork = opened_fork(app.fork_to(rewind_to_second_turn()));
    assert_eq!(
        fork.messages().len(),
        2,
        "the copy ends right before the selected prompt",
    );
    assert_eq!(
        fork.meta.input_draft.as_deref(),
        Some("second prompt"),
        "the dropped prompt rides along as the copy's draft",
    );
    assert!(
        fork.meta.context_size < MEASURED_CONTEXT,
        "the copy's gauge must drop the turns it left behind",
    );
    assert_eq!(app.state.session.id, original);
    assert_eq!(
        app.state.session.messages().len(),
        5,
        "the original keeps its transcript",
    );
    assert_eq!(app.state.context_size, MEASURED_CONTEXT);
}

const DROPPED_RECEIPT_ID: &str = "toolu_after_the_cut";

/// The copy keeps only the receipts its history still holds: a lost notice
/// for a call it never made would confuse its model.
#[test]
fn fork_to_prompt_keeps_only_the_pending_receipts_it_still_holds() {
    let mut app = test_app();
    seed_rewind_session(app.state.session_mut());
    app.state
        .session_mut()
        .push_message(tool_use_msg(DROPPED_RECEIPT_ID));
    let mailbox = hold_mailbox(&mut app);
    mailbox.track(RECEIPT_TURN_ID);
    mailbox.track(DROPPED_RECEIPT_ID);

    let fork = opened_fork(app.fork_to(rewind_to_second_turn()));
    assert_eq!(fork.meta.pending_background, [RECEIPT_TURN_ID]);
    assert_eq!(
        app.state.session.meta.pending_background,
        [RECEIPT_TURN_ID, DROPPED_RECEIPT_ID],
    );
}

/// The seeded session with the answer to its receipt behind the second prompt.
fn app_with_an_answered_receipt() -> App {
    let mut app = build_rewind_app();
    let session = app.state.session_mut();
    let mut messages = session.messages().to_vec();
    messages[1].receipts = vec![RECEIPT_TURN_ID.into()];
    messages.push(Message {
        answers: Some(TaskAnswer::Settles(TaskSettled {
            task: RECEIPT_TURN_ID.into(),
            end: TaskEnd::Finished,
        })),
        ..Message::observation(RECEIPT_TURN_ID.into())
    });
    session.replace_messages(messages);
    app
}

/// The copy keeps the receipt and cuts its answer, so its model must hear that
/// the result is lost.
#[test]
fn fork_to_prompt_is_owed_the_answers_it_cut() {
    let mut app = app_with_an_answered_receipt();

    let fork = opened_fork(app.fork_to(rewind_to_second_turn()));
    assert_eq!(fork.meta.pending_background, [RECEIPT_TURN_ID]);
}

const ONE_NEW_SESSION: &str = "`/new` must hand the loop exactly one new session";
const ATTACHED_MATCHES_SESSION: &str =
    "the attached session must run on the history the tab now holds";
const MIRROR_SURVIVED: &str = "a session the host does not serve must drop the mirror with it";
const MIRROR_DROPPED: &str = "a rewind is the served session's own, so its mirror stays";

/// A tab mid-conversation with the agent's mirror attached, the only state in
/// which these gestures have anything to leak.
fn live_conversation(app: &mut App) -> maki_agent::History {
    let history = attach_live_history(
        app,
        vec![
            Message::user(LIVE_AGENT_TEXT.into()),
            tool_use_msg(SUB_TOOL_ID),
            tool_result_msg(SUB_TOOL_ID, &tool_text(SUB_TOOL_ID)),
        ],
    );
    app.checkpoint();
    history
}

fn reset_gesture(app: &mut App) -> Vec<Message> {
    let Ok([Action::NewSession(claimed)]) = <[Action; 1]>::try_from(app.reset_session()) else {
        panic!("{ONE_NEW_SESSION}");
    };
    assert_eq!(claimed.claim.id(), app.state.session.id);
    app.state.session.messages().to_vec()
}

fn load_gesture(app: &mut App) -> Vec<Message> {
    let mut stored = AppSession::new(TEST_MODEL_SPEC, TEST_CWD);
    stored.push_message(Message::user(STORED_SESSION_TEXT.into()));
    let claimed =
        app.apply_loaded_session(OpenSession::claimed(stored, &app.storage), &test_model());
    assert_eq!(claimed.claim.id(), app.state.session.id);
    app.state.session.messages().to_vec()
}

/// The two gestures that swap in a session the host does not serve yet.
/// Each attaches it on whatever the tab holds right then, so the payload is
/// the whole contract. Get it wrong and `/new` runs on the talk the user just
/// walked away from. The mirror has to go in the same breath, or the next
/// checkpoint hands the old session's copy back and writes it to disk.
#[test_case(reset_gesture, 0, None                      ; "reset")]
#[test_case(load_gesture,  1, Some(STORED_SESSION_TEXT) ; "load")]
fn swapping_a_session_in_installs_a_local_history(
    gesture: fn(&mut App) -> Vec<Message>,
    kept: usize,
    first_prompt: Option<&str>,
) {
    let (_tmp, _dir, _writer, mut app) = tempdir_app();
    let _live = live_conversation(&mut app);
    let before = app.state.session.messages().len();

    let history = gesture(&mut app);

    assert!(app.shared_history.is_none(), "{MIRROR_SURVIVED}");
    assert_eq!(
        serde_json::to_value(&history).unwrap(),
        serde_json::to_value(app.state.session.messages()).unwrap(),
        "{ATTACHED_MATCHES_SESSION}"
    );
    assert_eq!(history.len(), kept);
    assert!(
        kept < before,
        "the gesture dropped nothing, so this proves nothing"
    );
    assert_eq!(history.first().and_then(|m| m.user_text()), first_prompt);
}

/// The host serves the session a rewind cuts, so the tab keeps reading its
/// mirror, which shows the cut once the host made it, and asks for the cut
/// by the host's name for the prompt.
#[test]
fn a_rewind_asks_the_host_to_cut_the_session_it_serves() {
    let (_tmp, _dir, _writer, mut app) = tempdir_app();
    let _live = live_conversation(&mut app);
    let before = app.state.session.messages().len();

    let actions = app.rewind_to(RewindEntry {
        turn_index: 1,
        prompt_preview: LIVE_AGENT_TEXT.into(),
        prompt_text: LIVE_AGENT_TEXT.into(),
    });

    assert!(app.shared_history.is_some(), "{MIRROR_DROPPED}");
    assert_eq!(*rewind_cursor(&actions), cursor_before(&app, 1));
    assert_eq!(
        app.state.session.messages().len(),
        before,
        "{CUT_BEFORE_THE_HOST}"
    );
}

const RELOAD_ENDS_NOTHING: &str =
    "only a switch to another session ends the one that was on screen";

/// Plugins tear down whatever belonged to the session that ended, so firing
/// this when the picker reopens the session already on screen would wipe the
/// state out from under the user still sitting in it.
#[test_case(true  ; "same_session_reopened")]
#[test_case(false ; "switched_session")]
fn loading_ends_the_previous_session_only_when_the_id_changes(same: bool) {
    let mut app = test_app();
    let previous = app.state.session.id;
    let probe = probe_events(&mut app);
    let tab = if same {
        app.refresh();
        OpenSession::from(app.saved.take().unwrap())
    } else {
        OpenSession::claimed(AppSession::new(TEST_MODEL_SPEC, TEST_CWD), &app.storage)
    };

    app.apply_loaded_session(tab, &test_model());

    assert_eq!(
        probe.try_recv_end_session(),
        (!same).then_some((previous, SessionEndReason::Load)),
        "{RELOAD_ENDS_NOTHING}"
    );
}

const LOADED_MODEL_IGNORED: &str =
    "a load runs on the model the caller resolved, and records it on the session";

const STORED_SPEND: TokenUsage = TokenUsage {
    input: 4_000,
    output: 500,
    cache_creation: 0,
    cache_read: 0,
    cost: None,
};
const STORED_COST: f64 = 1.5;
const NEXT_TURN: TokenUsage = TokenUsage {
    input: 100,
    output: 20,
    cache_creation: 0,
    cache_read: 0,
    cost: None,
};
const NEXT_TURN_COST: f64 = 0.25;

/// The session's events count from zero, on top of what its file says and
/// without what the session before it spent.
#[test]
fn a_loaded_session_goes_on_from_its_stored_spend() {
    let (_tmp, dir, _writer, mut app) = tempdir_app();
    let turn = || turn_complete(NEXT_TURN, TEST_MODEL_SPEC, Some(NEXT_TURN_COST));
    let mut stored = AppSession::new(TEST_MODEL_SPEC, TEST_CWD);
    stored.push_message(Message::user(STORED_SESSION_TEXT.into()));
    stored.token_usage = STORED_SPEND;
    stored.add_model_usage(
        TEST_MODEL_SPEC,
        "",
        STORED_SPEND.billed_with_subsidised_list_cost(Some(STORED_COST), None),
    );
    stored
        .save(&SessionClaim::acquire(stored.id, &dir).unwrap(), &dir)
        .unwrap();
    app.update(agent_msg_with_run_id(turn(), app.run_id));

    load_session(&mut app, stored.id, &test_model());
    assert_eq!(app.state.token_usage, STORED_SPEND);
    assert_eq!(app.state.cost, Some(STORED_COST));

    app.update(agent_msg_with_run_id(turn(), app.run_id));
    let mut spent = STORED_SPEND;
    spent += NEXT_TURN;
    assert_eq!(app.state.token_usage, spent);
    assert_eq!(app.state.cost, Some(STORED_COST + NEXT_TURN_COST));
}

/// `drop_live_history` has to drop the mirror handle, or the old agent's messages land
/// under the freshly loaded id. The draft of the session left goes into its file.
#[test]
fn load_session_persists_the_new_session_and_leaks_no_history_into_it() {
    let (_tmp, dir, writer, mut app) = tempdir_app();
    let mut stored = AppSession::new("test-model", "/tmp/test");
    stored.push_message(Message::user(STORED_SESSION_TEXT.into()));
    stored
        .save(&SessionClaim::acquire(stored.id, &dir).unwrap(), &dir)
        .unwrap();

    let _live = attach_live_history(&mut app, vec![Message::user(LIVE_AGENT_TEXT.into())]);
    app.input_box.set_input(UNSENT_DRAFT);
    app.checkpoint();
    let live_id = app.state.session.id;

    let resolved = Model::from_spec(OPUS_SPEC).unwrap();
    load_session(&mut app, stored.id, &resolved);
    assert_eq!(app.state.session.id, stored.id);
    assert_eq!(app.state.model.spec(), OPUS_SPEC, "{LOADED_MODEL_IGNORED}");
    app.input_box.set_input(SWITCHED_DRAFT);
    app.checkpoint();
    assert_eq!(app.state.session.model, OPUS_SPEC, "{LOADED_MODEL_IGNORED}");

    drain_writer(app, writer);
    let loaded = AppSession::load(stored.id, &dir).unwrap();
    assert_eq!(loaded.meta.input_draft.as_deref(), Some(SWITCHED_DRAFT));
    assert_eq!(loaded.messages().len(), 1);
    assert_eq!(loaded.messages()[0].user_text(), Some(STORED_SESSION_TEXT));
    let previous = AppSession::load(live_id, &dir).unwrap();
    assert_eq!(previous.messages()[0].user_text(), Some(LIVE_AGENT_TEXT));
    assert_eq!(previous.meta.input_draft.as_deref(), Some(UNSENT_DRAFT));
}

#[test]
fn idle_checkpoint_changes_nothing() {
    let mut app = test_app();
    app.state
        .session_mut()
        .push_message(Message::user("hello".into()));
    app.checkpoint();
    let (revision, updated_at) = (app.state.session.revision(), app.state.session.updated_at);

    app.checkpoint();
    app.checkpoint();

    assert_eq!(app.state.session.revision(), revision);
    assert_eq!(app.state.session.updated_at, updated_at);
}

#[test]
fn a_draft_in_plan_mode_is_not_saved_without_a_message() {
    let (_tmp, dir, writer, mut app) = tempdir_app();
    for c in TYPED_DRAFT.chars() {
        app.update(Msg::Key(key(KeyCode::Char(c))));
    }
    app.update(Msg::Key(key(KeyCode::Tab)));
    app.checkpoint();

    drain_writer(app, writer);
    assert!(AppSession::list_all(&dir).unwrap().is_empty());
}

/// The file goes once the host cut the session to nothing and every client
/// heard of it.
#[test]
fn rewinding_to_the_first_prompt_takes_the_session_off_disk() {
    let (_tmp, dir, writer, mut app) = tempdir_app();
    let mut live = attach_live_history(&mut app, vec![Message::user(LIVE_AGENT_TEXT.into())]);
    app.checkpoint();
    let id = app.state.session.id;

    app.rewind_to(RewindEntry {
        turn_index: 0,
        prompt_preview: LIVE_AGENT_TEXT.into(),
        prompt_text: LIVE_AGENT_TEXT.into(),
    });
    assert!(live.rewind(None, &mut ContextGauge::default()));
    app.host_cuts(0);
    app.rewound(0);

    drain_writer(app, writer);
    assert!(AppSession::load(id, &dir).is_err());
}

/// The second result goes through the append cursor the first one opened, so a
/// stale cursor would quietly drop or duplicate it.
#[test]
fn two_tool_results_checkpointed_separately_both_reach_disk() {
    let (_tmp, dir, writer, mut app) = tempdir_app();
    app.state
        .session_mut()
        .push_message(Message::user("prompt".into()));
    app.status = Status::Streaming;
    app.run_id = 1;

    for tool_id in TOOL_IDS {
        app.update(agent_msg(AgentEvent::ToolDone(Box::new(ToolDoneEvent {
            call: None,
            id: tool_id.into(),
            tool: "bash".into(),
            output: Arc::new(ToolOutput::Plain(tool_text(tool_id).into())),
            is_error: false,
            annotation: None,
            written_path: None,
            backgrounded: false,
        }))));
        app.checkpoint();
    }

    let id = app.state.session.id;
    drain_writer(app, writer);
    let loaded = AppSession::load(id, &dir).unwrap();
    for tool_id in TOOL_IDS {
        match loaded.tool_outputs().get(tool_id).map(Arc::as_ref) {
            Some(ToolOutput::Plain(out)) => assert_eq!(out.text, tool_text(tool_id)),
            other => panic!("missing plain output for {tool_id}: {other:?}"),
        }
    }
}

/// The `Done` path clears `chat_index` right after pruning it, so the meta
/// has to be rebuilt from the chats: the child the turn end terminalized is
/// still a tab, and a child a later turn spawns must not push the earlier
/// ones out.
#[test]
fn turn_end_keeps_every_subagent_tab_in_the_meta() {
    let mut app = test_app();
    app.status = Status::Streaming;
    app.run_id = 1;
    for (task_id, name) in [
        (FINISHED_TASK_ID, "finished child"),
        (UNFINISHED_TASK_ID, "open child"),
    ] {
        app.update(subagent_msg(
            AgentEvent::TextDelta { text: "x".into() },
            task_id,
            Some(name),
        ));
    }
    finish_subagent(&mut app, FINISHED_TASK_ID, false);
    app.checkpoint();
    assert_eq!(app.state.session.subagents().len(), 2);

    app.update(done_event());
    assert!(app.chat_index.is_empty());
    start_subagent(&mut app, LATER_TASK_ID, "later child");
    app.checkpoint();

    let ids: Vec<_> = app
        .state
        .session
        .subagents()
        .iter()
        .map(|sa| sa.tool_use_id.as_str())
        .collect();
    assert_eq!(ids, [FINISHED_TASK_ID, UNFINISHED_TASK_ID, LATER_TASK_ID]);
}

/// The question a start in `project` would pose, with no stored answer.
fn question_about_a_folder(project: &Path) -> TrustQuestion {
    TrustQuestion::for_folder(&CanonicalFolder::resolve(project).unwrap())
}

/// A folder that ships exactly one gated file, plus the question a start in it
/// would pose. Written into a tempdir so the grant is about a path nothing else
/// on the machine owns.
fn question_about_a_gated_folder(project: &Path) -> TrustQuestion {
    let gated = project.join(GatedFile::InitLua.to_string());
    fs::create_dir_all(gated.parent().unwrap()).unwrap();
    fs::write(&gated, GATED_INIT_SOURCE).unwrap();
    question_about_a_folder(project)
}

/// `/trust` is `maki trust add --yes` from inside the TUI, so it has to leave
/// the same record on disk. The reload is the other half: the project config it
/// just granted only loads on a fresh start. A folder with nothing to load gets
/// the same yes, which is what lets its project answers be saved.
#[test_case(true ; "gated_folder")]
#[test_case(false ; "vacant_folder")]
fn trust_command_records_the_folder_and_reloads(gated: bool) {
    let (_state, storage, _writer, mut app) = tempdir_app();
    let project = TempDir::new().unwrap();
    let (state, expected_flash) = if gated {
        (
            TrustState::Unanswered(question_about_a_gated_folder(project.path())),
            format!("{TRUSTED_PREFIX}{}", GatedFile::InitLua),
        )
    } else {
        (
            TrustState::Vacant(question_about_a_folder(project.path())),
            TRUSTED_VACANT_MSG.to_owned(),
        )
    };
    let folder = state.grantable().unwrap().folder.clone();
    app.trust = state;

    app.execute_command(cmd(TRUST), 0);

    assert!(
        TrustedFolders::new(&storage).contains(&folder).unwrap(),
        "the grant must outlive the process"
    );
    assert_eq!(app.exit_request, ExitRequest::Reload);
    assert_eq!(app.status_bar.flash_text().unwrap(), expected_flash);
}

/// Nothing to grant is not a reason to tear the session down: the user would
/// lose the chat to a no-op.
#[test_case(TrustState::Inert, NOTHING_TO_TRUST_MSG ; "nothing_to_trust")]
#[test_case(TrustState::Trusted, ALREADY_TRUSTED_MSG ; "already_trusted")]
fn trust_command_without_a_question_flashes_and_stays(state: TrustState, expected_flash: &str) {
    let (_state, _storage, _writer, mut app) = tempdir_app();
    app.trust = state;

    let actions = app.execute_command(cmd(TRUST), 0);

    assert!(actions.is_empty());
    assert_eq!(app.status_bar.flash_text(), Some(expected_flash));
    assert_eq!(app.exit_request, ExitRequest::None);
}

#[test]
fn run_builtin_file_picker_opens_modal() {
    let mut app = test_app();
    assert!(app.run_builtin(BuiltinAction::FilePicker).is_empty());
    assert!(app.file_picker.is_open());
}

#[test]
fn run_builtin_model_picker_opens_and_refreshes() {
    let mut app = test_app();
    let actions = app.run_builtin(BuiltinAction::ModelPicker);
    assert!(app.model_picker.is_open());
    assert!(matches!(&actions[..], [Action::RefreshModels]));
}

/// A provider row that cannot serve models hands Enter to its login, and the
/// keys page goes out as an `Action` so a test never opens a browser.
#[test]
fn enter_on_a_keyless_provider_row_opens_its_login() {
    let (mut app, models) = app_with_model_slot();
    models.store(Some(Arc::new(ModelList {
        specs: Vec::new(),
        providers: HashMap::from([("anthropic".into(), ProviderStatus::MissingKey)]),
        loading: false,
    })));
    app.run_builtin(BuiltinAction::ModelPicker);

    let actions = app.update(Msg::Key(key(KeyCode::Enter)));
    assert!(!app.model_picker.is_open());
    assert!(app.login_picker.is_open());
    let keys_page = maki_config::providers::resolve_login_url("anthropic", None).unwrap();
    assert!(
        matches!(&actions[..], [Action::OpenUrl(url)] if url == &keys_page),
        "Enter must emit the keys page as an action"
    );
}

#[test]
fn ctrl_l_opens_model_picker() {
    let mut app = test_app();
    let key = KeyEvent {
        code: KeyCode::Char('l'),
        modifiers: KeyModifiers::CONTROL,
        kind: crossterm::event::KeyEventKind::Press,
        state: crossterm::event::KeyEventState::NONE,
    };
    app.update(Msg::Key(key));
    assert!(app.model_picker.is_open());
}

pub(crate) const MOVED_ID: &str = "toolu_moved";
pub(crate) const SLOW_TOOL: &str = "slow_build";
pub(crate) const MOVE_RECEIPT: &str = "Running in the background.";
const SECOND_CALL_ID: &str = "toolu_second";

pub(crate) fn moved_done(id: &str) -> AgentEvent {
    slow_tool_done(id, true)
}

fn slow_tool_done(id: &str, backgrounded: bool) -> AgentEvent {
    AgentEvent::ToolDone(Box::new(ToolDoneEvent {
        call: None,
        id: id.into(),
        tool: SLOW_TOOL.into(),
        output: Arc::new(ToolOutput::Plain(MOVE_RECEIPT.into())),
        is_error: false,
        annotation: None,
        written_path: None,
        backgrounded,
    }))
}

/// A call of the running turn that streamed into {buf}, then moved.
pub(crate) fn move_call(app: &mut App, id: &str, buf: &Arc<SharedBuf>) {
    app.update(agent_msg(tool_start(id, SLOW_TOOL)));
    app.update(agent_msg(AgentEvent::LiveToolBuf {
        id: id.into(),
        body: Arc::clone(buf),
    }));
    app.update(agent_msg(moved_done(id)));
}

pub(crate) fn app_with_moved_call() -> (App, Arc<SharedBuf>) {
    let mut app = streaming_app();
    let buf = Arc::new(SharedBuf::new());
    move_call(&mut app, MOVED_ID, &buf);
    (app, buf)
}

const RAN_BEFORE_MOVE: Duration = Duration::from_secs(40);

/// A moved call's task counts from the call's start, as its stop marker
/// ("cancelled by user after 40s") does, not from the move.
#[test]
fn a_moved_call_task_counts_from_the_call_start() {
    let mut app = streaming_app();
    app.update(agent_msg(tool_start(MOVED_ID, SLOW_TOOL)));
    let AgentEvent::ToolDone(mut receipt) = moved_done(MOVED_ID) else {
        unreachable!()
    };
    receipt.call = Some(Box::new(CallRecord {
        input: serde_json::json!({}),
        duration: RAN_BEFORE_MOVE,
    }));
    app.update(agent_msg(AgentEvent::ToolDone(receipt)));

    let after = SystemTime::now();
    let tasks = serde_json::to_value(app.tasks()).unwrap();
    let started = UNIX_EPOCH + Duration::from_secs(tasks[1][STARTED_AT_KEY].as_u64().unwrap());
    let ran = after.duration_since(started).unwrap();
    assert!(ran >= RAN_BEFORE_MOVE, "{ran:?}");
    let badge = app.chats[MAIN_CHAT]
        .tool_message(MOVED_ID)
        .and_then(|row| row.background)
        .and_then(|badge| badge.started_at)
        .expect("a ticking badge");
    assert!(badge.elapsed() >= RAN_BEFORE_MOVE);
}

fn press_background(app: &mut App) -> Vec<Action> {
    app.update(Msg::Key(kb::BACKGROUND.to_key_event()))
}

#[test]
fn background_key_without_running_calls_does_nothing() {
    let mut app = streaming_app();
    assert!(press_background(&mut app).is_empty());
    assert!(app.background_moves.pending.is_empty());
    assert_eq!(app.tick_background_moves(), Dirty::NO);
    assert_eq!(app.status_bar.flash_text(), None);
}

/// A moved call's tab runs no calls of its own, so a press there asks the
/// main chat's. A call already moved is not asked again.
#[test]
fn background_key_asks_the_main_chats_running_calls_from_any_tab() {
    let (mut app, _buf) = app_with_moved_call();
    app.update(agent_msg(tool_start(TASK_ID, SLOW_TOOL)));
    app.update(agent_msg(tool_start(SECOND_CALL_ID, SLOW_TOOL)));
    app.focus_task(MOVED_ID).unwrap();

    press_background(&mut app);

    assert_eq!(app.background_moves.pending.len(), 2);
    assert_eq!(app.tick_background_moves(), Dirty::YES);
    assert_eq!(
        app.status_bar.flash_text(),
        Some(tasks::NOTHING_TO_MOVE_MSG),
        "a host that went away moved nothing"
    );
}

/// One plugin host serves every tab, and another tab can run a call of the
/// same id.
#[test]
fn background_key_names_its_own_session() {
    let mut app = streaming_app();
    let (handle, mut probe) = move_probed_event_handle();
    app.lua_event_handle = handle;
    app.update(agent_msg(tool_start(TASK_ID, SLOW_TOOL)));

    press_background(&mut app);

    assert_eq!(
        probe.try_recv(),
        Some((app.state.session.id, TASK_ID.to_owned()))
    );
}

#[test]
fn clicking_a_calls_hint_asks_that_call_alone() {
    let mut app = streaming_app();
    app.update(agent_msg(tool_start(TASK_ID, SLOW_TOOL)));
    app.update(agent_msg(tool_start(SECOND_CALL_ID, SLOW_TOOL)));

    app.handle_click_outcome(ClickOutcome::MoveCall(SECOND_CALL_ID.into()));

    assert_eq!(app.background_moves.pending.len(), 1);
}

#[test]
fn clicking_a_moved_row_opens_its_task() {
    let (mut app, _buf) = app_with_moved_call();
    app.handle_click_outcome(ClickOutcome::OpenTask(MOVED_ID.into()));
    assert_eq!(app.active_task_id().as_ref(), MOVED_ID);
}

#[test_case(true  ; "gains_a_hook")]
#[test_case(false ; "loses_it")]
fn tool_movable_sets_the_rows_flag(movable: bool) {
    let mut app = streaming_app();
    app.update(agent_msg(tool_start(TASK_ID, SLOW_TOOL)));
    app.update(agent_msg(AgentEvent::ToolMovable {
        id: TASK_ID.into(),
        movable: !movable,
    }));
    app.update(agent_msg(AgentEvent::ToolMovable {
        id: TASK_ID.into(),
        movable,
    }));
    assert_eq!(
        app.chats[0].tool_message(TASK_ID).map(|row| row.movable),
        Some(movable)
    );
}

/// A quit ends every open session, so it asks twice, the way Esc does, and
/// counts the tasks of the other sessions with this one's.
#[test_case(true,  0, QUIT_ONE_RUNNING.to_owned()                  ; "only_here")]
#[test_case(false, 2, format!("2{QUIT_MANY_RUNNING_SUFFIX}")        ; "only_elsewhere")]
#[test_case(true,  2, format!("3{QUIT_MANY_RUNNING_SUFFIX}")        ; "here_and_elsewhere")]
fn quit_with_running_background_tasks_takes_a_second_press(
    here: bool,
    elsewhere: usize,
    flash: String,
) {
    let mut app = if here {
        app_with_moved_call().0
    } else {
        streaming_app()
    };
    end_turn(&mut app);
    app.background_elsewhere = elsewhere;

    let first = app.update(Msg::Key(kb::QUIT.to_key_event()));
    assert!(first.is_empty());
    assert_eq!(app.exit_request, ExitRequest::None);
    assert_eq!(app.status_bar.flash_text(), Some(flash.as_str()));

    let second = app.update(Msg::Key(kb::QUIT.to_key_event()));
    assert!(matches!(second.as_slice(), [Action::ManualExit]));
    assert_eq!(app.exit_request, ExitRequest::Success);
}

/// `/reload` replaces the Lua host the tasks run in and `/new` ends their
/// session. Retyping a command is not a second press, so going ahead takes
/// the bang.
#[test_case("/reload", false, RELOAD_ONE_RUNNING ; "reload_refused")]
#[test_case("/reload", true,  RELOAD_ONE_RUNNING ; "reload_bang")]
#[test_case("/new",    false, NEW_ONE_RUNNING    ; "new_refused")]
#[test_case("/new",    true,  NEW_ONE_RUNNING    ; "new_bang")]
fn ending_running_background_tasks_by_command_needs_the_bang(
    command: &str,
    bang: bool,
    refusal: &str,
) {
    let (mut app, _buf) = app_with_moved_call();
    end_turn(&mut app);
    let session = app.state.session.id;

    let actions = app.execute_command(
        ParsedCommand {
            bang,
            ..cmd(command)
        },
        0,
    );

    assert_eq!(actions.is_empty(), !bang);
    assert_eq!(app.status_bar.flash_text(), (!bang).then_some(refusal));
    if !bang {
        assert_eq!(app.exit_request, ExitRequest::None);
        assert_eq!(app.state.session.id, session);
    }
}

#[test]
fn esc_says_background_tasks_keep_running() {
    let (mut app, _buf) = app_with_moved_call();
    app.update(Msg::Key(key(KeyCode::Esc)));
    assert_eq!(
        app.status_bar.flash_text(),
        Some(format!("{FLASH_CANCEL} {ESC_ONE_RUNNING}").as_str())
    );
}

/// A moved call keeps the agent waiting after its turn. While the agent
/// streams, queuing a prompt is what the box is for.
#[test_case(Status::Idle,      Some(2) ; "idle_says_what_it_waits_on")]
#[test_case(Status::Streaming, None    ; "streaming_queues")]
fn the_main_input_tells_what_the_agent_waits_on(status: Status, waiting: Option<usize>) {
    let mut app = test_app();
    tell_background(&mut app, &[MOVED_ID, LOST_ID], false);
    app.status = status;

    let shown = match app.input_placeholder() {
        Placeholder::Background(count) => Some(count),
        _ => None,
    };

    assert_eq!(shown, waiting);
}

/// The tab has no inbox, so it has no input box either, the way a finished
/// tab has none: Esc goes back, and `/tasks` is where the stop is. Its
/// borders dim while it runs, since the chat in front is busy.
#[test]
fn a_moved_calls_tab_is_a_transcript_while_it_runs() {
    let (mut app, _buf) = app_with_moved_call();
    app.status = Status::Idle;
    app.focus_task(MOVED_ID).unwrap();
    assert!(!app.chat_accepts_input());
    assert!(!app.input_focused());
    assert!(app.active_chat_working());
    assert!(rendered(&mut app).contains(NO_INPUT_TAB_HINT.trim()));

    let actions = app.update(Msg::Key(key(KeyCode::Esc)));

    assert!(actions.is_empty());
    assert_eq!(app.active_chat, MAIN_CHAT);
}

/// The borders follow the chat in front: dim while its agent works, whatever
/// the main chat is doing.
#[test_case(Status::Idle,      true  => true  ; "a_working_subagent_dims_under_an_idle_main")]
#[test_case(Status::Streaming, false => false ; "a_finished_subagent_does_not_under_a_streaming_main")]
fn the_chat_in_front_decides_whether_the_borders_dim(status: Status, running: bool) -> bool {
    let mut app = app_with_subagent();
    if !running {
        finish_subagent(&mut app, TASK_ID, false);
    }
    app.status = status;
    app.focus_task(TASK_ID).unwrap();
    app.active_chat_working()
}

#[test_case(false ; "plain")]
#[test_case(true ; "markdown")]
fn a_notice_keeps_its_detail_live_and_on_restore(markdown: bool) {
    let notice = Message {
        markdown,
        ..labelled_notice(NOTICE_LINE)
    };
    let mut app = test_app();
    wake(&mut app);
    app.update(agent_msg_with_run_id(
        AgentEvent::ObservationLine {
            text: NOTICE_LINE.into(),
            detail: Some(NOTICE_BODY.into()),
            markdown,
            end: None,
        },
        app.run_id,
    ));
    let chat = app.main_chat();
    let live = chat
        .message_at(chat.message_count() - 1)
        .and_then(|row| row.detail.clone());

    let restored = crate::chat::history_to_display(
        &[notice],
        &HashMap::new(),
        &app.ui_config.tool_output_lines,
        app.ui_config.clock_format,
    );
    let restored = restored
        .into_iter()
        .find(|row| row.role == DisplayRole::Notice)
        .and_then(|row| row.detail);

    let expected = NoticeDetail {
        text: NOTICE_BODY.into(),
        markdown,
    };
    assert_eq!(live.as_ref(), Some(&expected));
    assert_eq!(restored, Some(expected));
}

const RECEIPT_TURN_ID: &str = "tool-1";
const CUT_TURN_ID: &str = "tool-2";

/// The seeded history names [`RECEIPT_TURN_ID`] in its first turn, so a
/// rewind to that turn drops the receipt and one to the second keeps it. A
/// dropped receipt is forgotten first, so no result can answer it.
#[test_case(0, true  ; "dropping_the_receipt_stops_the_task")]
#[test_case(2, false ; "keeping_the_receipt_keeps_the_task")]
fn rewind_stops_the_tasks_whose_receipt_it_drops(turn_index: usize, stops: bool) {
    let mut app = build_rewind_app();
    let mailbox = hold_mailbox(&mut app);
    app.status = Status::Streaming;
    app.run_id = 1;
    move_call(&mut app, RECEIPT_TURN_ID, &Arc::new(SharedBuf::new()));
    mailbox.track(RECEIPT_TURN_ID);
    end_turn(&mut app);

    let actions = rewind_confirmed(
        &mut app,
        RewindEntry {
            turn_index,
            prompt_preview: String::new(),
            prompt_text: String::new(),
        },
    );

    let cancelled = actions.iter().any(|action| {
        matches!(action, Action::CancelPluginTask { id, plugin }
            if id == RECEIPT_TURN_ID && &**plugin == SLOW_TOOL)
    });
    assert_eq!(
        cancelled, stops,
        "the stop names the task's plugin, its tab is gone by then"
    );
    assert!(matches!(actions.first(), Some(Action::Rewind(_))));
    assert_eq!(app.chat_of_task(RECEIPT_TURN_ID).is_ok(), !stops);
    assert_eq!(
        app.chats[MAIN_CHAT].has_background_badge(RECEIPT_TURN_ID),
        !stops,
        "a kept receipt row still leads to its running task"
    );
    assert_eq!(mailbox.unsettled().is_empty(), stops);
}

fn move_receipt_turn_call(app: &mut App, subagent: bool) {
    app.status = Status::Streaming;
    app.run_id = 1;
    if subagent {
        app.update(agent_msg(tool_start(RECEIPT_TURN_ID, SLOW_TOOL)));
        start_subagent(app, RECEIPT_TURN_ID, RESEARCH_NAME);
        app.update(agent_msg(moved_done(RECEIPT_TURN_ID)));
    } else {
        move_call(app, RECEIPT_TURN_ID, &Arc::new(SharedBuf::new()));
    }
    end_turn(app);
}

fn receipt_outcome(app: &App) -> Option<BackgroundOutcome> {
    app.chats[MAIN_CHAT]
        .tool_message(RECEIPT_TURN_ID)
        .and_then(|row| row.background)
        .and_then(|badge| badge.outcome)
}

/// A rewind that keeps the receipt keeps its task as it was: one the user
/// stopped still reads as cancelled, in its tab and on its receipt row.
#[test_case(false ; "moved_call")]
#[test_case(true  ; "moved_subagent")]
fn rewind_keeps_a_stopped_task_whose_receipt_stays(subagent: bool) {
    let mut app = build_rewind_app();
    move_receipt_turn_call(&mut app, subagent);
    app.stop_task(RECEIPT_TURN_ID).unwrap();

    rewind_confirmed(&mut app, rewind_to_second_turn());

    let idx = app
        .chat_of_task(RECEIPT_TURN_ID)
        .expect("a kept receipt keeps its tab");
    assert_eq!(app.chats[idx].task_status(), TaskStatus::Cancelled);
    assert_eq!(receipt_outcome(&app), Some(BackgroundOutcome::Cancelled));
}

/// The receipts a stored session left unanswered died with the maki that
/// ran them, so neither their row nor their tab may read as a success.
#[test]
fn a_restored_receipt_nobody_answered_reads_lost() {
    let mut app = build_rewind_app();
    let session = app.state.session_mut();
    session.meta.pending_background = vec![RECEIPT_TURN_ID.into()];
    session.set_subagents(vec![stored_task(RECEIPT_TURN_ID, Some(SLOW_TOOL), None)]);
    session.set_subagent_messages(RECEIPT_TURN_ID.into(), vec![], |_: &Message| Vec::new());

    app.restore_resumed_session();

    assert_eq!(receipt_outcome(&app), Some(BackgroundOutcome::Lost));
    let chat = &app.chats[app.chat_of_task(RECEIPT_TURN_ID).unwrap()];
    assert_eq!(chat.task_status(), TaskStatus::Error);
    assert_eq!(chat.last_message_text(), LOST_TEXT);
}

const MOVED_SUMMARY: &str = "Long background task";

/// A stored session where `bash` call [`MOVED_ID`] got a result, a receipt
/// when {receipt}, then {notice} (`failed`, `stopped`) answered it.
fn moved_call_history(receipt: bool, notice: Option<(bool, bool)>) -> Vec<Message> {
    let mut messages = vec![
        Message::user("first prompt".into()),
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_use(
                MOVED_ID,
                "bash",
                serde_json::json!({}),
            )],
            ..Default::default()
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::tool_result(MOVED_ID, MOVE_RECEIPT, false)],
            receipts: receipt.then(|| MOVED_ID.into()).into_iter().collect(),
            ..Default::default()
        },
    ];
    if let Some((failed, stopped)) = notice {
        let (text, display, end) = result_notice(
            &TaskLabel::new("bash", Some(MOVED_SUMMARY)),
            MOVED_ID,
            failed,
            stopped,
            "output",
        );
        let mut message = Message::observation(text);
        message.display_text = Some(display);
        message.answers = Some(TaskAnswer::Settles(TaskSettled {
            task: MOVED_ID.into(),
            end,
        }));
        messages.push(message);
    }
    messages.push(Message::user("second prompt".into()));
    messages
}

/// A restored history draws every receipt as a success, so each moved row
/// gets its ending back from the history: the notice that answered it, the
/// stored receipts nobody answered, or a receipt `task_stop` answered.
#[test_case(true,  Some((false, false)), false, Some(BackgroundOutcome::Done)      ; "finished")]
#[test_case(true,  Some((true,  false)), false, Some(BackgroundOutcome::Error)     ; "failed")]
#[test_case(true,  Some((true,  true)),  false, Some(BackgroundOutcome::Cancelled) ; "cancelled_by_the_user")]
#[test_case(true,  None,                 true,  Some(BackgroundOutcome::Lost)      ; "never_answered")]
#[test_case(true,  None,                 false, Some(BackgroundOutcome::Cancelled) ; "output_taken_by_task_stop")]
#[test_case(false, None,                 false, None                               ; "an_ordinary_result")]
fn a_restored_moved_row_tells_how_its_task_ended(
    receipt: bool,
    notice: Option<(bool, bool)>,
    pending: bool,
    expected: Option<BackgroundOutcome>,
) {
    let mut app = test_app();
    let session = app.state.session_mut();
    session.replace_messages(moved_call_history(receipt, notice));
    if pending {
        session.meta.pending_background = vec![MOVED_ID.into()];
    }

    app.restore_resumed_session();

    let badge = app.chats[MAIN_CHAT]
        .tool_message(MOVED_ID)
        .expect("the call's row")
        .background;
    assert_eq!(badge.map(|badge| badge.outcome), expected.map(Some));
}

/// A `/reload` hands the mailbox over with every result no run took yet, and
/// the model reads that result next, so the row tells the same ending. Only a
/// receipt with nothing queued reads lost.
#[test_case(Some((false, false)), BackgroundOutcome::Done      ; "finished_before_the_reload")]
#[test_case(Some((true,  true)),  BackgroundOutcome::Cancelled ; "stopped_before_the_reload")]
#[test_case(None,                 BackgroundOutcome::Lost      ; "nothing_queued")]
fn a_reloaded_moved_row_tells_the_ending_its_queued_result_gives(
    notice: Option<(bool, bool)>,
    expected: BackgroundOutcome,
) {
    let mut app = test_app();
    let mailbox = hold_mailbox(&mut app);
    mailbox.track(MOVED_ID);
    if let Some((failed, stopped)) = notice {
        let (text, display, end) = result_notice(
            &TaskLabel::new("bash", Some(MOVED_SUMMARY)),
            MOVED_ID,
            failed,
            stopped,
            "output",
        );
        let notice = BackgroundNotice {
            markdown: false,
            text,
            display: Some(&display),
            wake: false,
            end,
        };
        mailbox.settle(MOVED_ID, Some(notice));
    }
    let session = app.state.session_mut();
    session.replace_messages(moved_call_history(true, None));
    session.meta.pending_background = mailbox.unsettled();

    app.restore_resumed_session();

    let badge = app.chats[MAIN_CHAT]
        .tool_message(MOVED_ID)
        .expect("the call's row")
        .background;
    assert_eq!(badge.and_then(|badge| badge.outcome), Some(expected));
}

/// A finished tab has no input box, so Esc is the way back, and the tab
/// says so.
#[test]
fn esc_in_a_finished_tab_goes_back_to_the_main_chat() {
    let mut app = app_with_subagent();
    finish_subagent(&mut app, TASK_ID, false);
    app.focus_task(TASK_ID).unwrap();
    assert!(rendered(&mut app).contains(NO_INPUT_TAB_HINT.trim()));

    app.update(Msg::Key(key(KeyCode::Esc)));

    assert_eq!(app.active_chat, MAIN_CHAT);
}

/// Nothing in a finished tab takes text, so a typed message, or a `/`
/// command, starts in the main chat rather than going nowhere.
#[test_case(false ; "typed")]
#[test_case(true ; "pasted")]
fn text_for_a_finished_tab_lands_in_the_main_chat(pasted: bool) {
    let mut app = app_with_subagent();
    finish_subagent(&mut app, TASK_ID, false);
    app.focus_task(TASK_ID).unwrap();

    if pasted {
        app.update(Msg::Paste("hi".into()));
    } else {
        app.update(Msg::Key(key(KeyCode::Char('h'))));
        app.update(Msg::Key(key(KeyCode::Char('i'))));
    }

    assert_eq!(app.active_chat, MAIN_CHAT);
    assert_eq!(app.input_box.buffer.value(), "hi");
}

/// Normal mode belongs to a vim plugin, so its keys never type, even after
/// they hop to the main chat.
#[test]
fn a_key_from_a_finished_tab_in_normal_mode_types_nothing() {
    let mut app = app_with_subagent();
    finish_subagent(&mut app, TASK_ID, false);
    app.focus_task(TASK_ID).unwrap();
    set_mode(&app.keymap_reader, InputMode::Normal);

    app.update(Msg::Key(key(KeyCode::Char('x'))));

    assert!(app.input_box.is_empty());
}

/// A stopped batch takes the subagents it started down with it, and a
/// subagent that already finished keeps its ending.
#[test]
fn stopping_a_task_cancels_the_subagents_it_started() {
    const CHILD_ID: &str = "toolu_child";
    const DONE_CHILD_ID: &str = "toolu_done_child";
    let (mut app, _buf) = app_with_moved_call();
    for id in [CHILD_ID, DONE_CHILD_ID] {
        start_subagent(&mut app, id, id);
        let idx = app.chat_of_task(id).unwrap();
        app.chats[idx].parent = Some(TaskParent::Started(MOVED_ID.into()));
    }
    finish_subagent(&mut app, DONE_CHILD_ID, false);

    app.stop_task(MOVED_ID).unwrap();

    let status = |app: &App, id| app.chats[app.chat_of_task(id).unwrap()].task_status();
    assert_eq!(status(&app, CHILD_ID), TaskStatus::Cancelled);
    assert_eq!(status(&app, DONE_CHILD_ID), TaskStatus::Done);
}

pub(crate) const NESTED_ID: &str = "toolu_batch_child";
const LATE_SUB_TOOL_ID: &str = "sub_t2";
const NEXT_RUN_PROMPT: &str = "meanwhile";

/// What a subagent's relay sends once its call moved, still under the run the
/// call left.
pub(crate) fn moved_subagent_event(app: &mut App, id: &str, event: AgentEvent) {
    let info = subagent_info(id, RESEARCH_NAME);
    task_event(app, info, SLOW_TOOL, event, MOVED_RUN);
}

/// A running call of the turn whose subagent already spoke the run's way.
pub(crate) fn app_with_subagent_call(id: &str) -> App {
    let mut app = streaming_app();
    app.update(agent_msg(tool_start(id, SLOW_TOOL)));
    start_subagent(&mut app, id, RESEARCH_NAME);
    app
}

fn receive_receipt(app: &mut App) {
    app.update(agent_msg(moved_done(TASK_ID)));
}

fn receive_moved_event(app: &mut App) {
    moved_subagent_event(app, TASK_ID, AgentEvent::TextDelta { text: "x".into() });
}

/// The subagent switches to the background on its own task and the receipt
/// comes from the dispatcher, so either can land first. The receipt adopts
/// the chat, once, and the turn's end leaves it running.
#[test_case(receive_receipt, receive_moved_event ; "receipt_first")]
#[test_case(receive_moved_event, receive_receipt ; "moved_event_first")]
fn a_moved_subagents_chat_is_adopted_once_in_either_order(
    first: fn(&mut App),
    second: fn(&mut App),
) {
    let mut app = app_with_subagent_call(TASK_ID);
    first(&mut app);
    second(&mut app);
    first(&mut app);
    end_turn(&mut app);

    assert_eq!(app.chats.len(), 2);
    let chat = &app.chats[1];
    assert_eq!(chat.plugin.as_deref(), Some(SLOW_TOOL));
    assert_eq!(chat.task_status(), TaskStatus::Working);
    assert!(!app.chat_index.contains_key(TASK_ID));
    assert!(
        app.chats[0]
            .tool_message(TASK_ID)
            .is_some_and(|row| row.background.is_some())
    );
}

/// Neither what the subagent sends after its move nor what it sent the
/// run's way before is dropped once the next run started.
#[test]
fn an_adopted_subagents_events_outlive_its_run() {
    let mut app = app_with_subagent_call(TASK_ID);
    receive_receipt(&mut app);
    end_turn(&mut app);
    let moved_run = app.run_id;
    type_and_submit(&mut app, NEXT_RUN_PROMPT);
    assert_ne!(app.run_id, moved_run);

    moved_subagent_event(&mut app, TASK_ID, tool_start(SUB_TOOL_ID, SLOW_TOOL));
    app.update(subagent_msg_with_run_id(
        tool_start(LATE_SUB_TOOL_ID, SLOW_TOOL),
        TASK_ID,
        Some(RESEARCH_NAME),
        moved_run,
    ));

    assert_eq!(app.chats.len(), 2);
    assert_eq!(app.chats[1].in_progress_count(), 2);
}

/// The host raises the ask of a moved subagent like any other, after its turn
/// ended too. The tab asks once, however often it hears of it, and answers
/// the host alone.
#[test]
fn a_moved_subagent_asking_after_its_turn_ended_gets_its_answer() {
    let mut app = app_with_subagent_id(TASK_ID);
    receive_receipt(&mut app);
    end_turn(&mut app);

    ask_as_the_moved_subagent(&mut app);
    let actions = app.update(Msg::Key(key(KeyCode::Char('y'))));

    assert_allowed(&actions, FIRST_ASK);
    assert!(!app.permission_prompt.is_open());
}

/// The agent's own request reaches the tab too, and only the host's ask of it
/// may open a prompt.
fn ask_as_the_moved_subagent(app: &mut App) {
    moved_subagent_event(
        app,
        TASK_ID,
        AgentEvent::PermissionRequest {
            id: FIRST_ASK.into(),
            tool: ToolKey::native(ASKED_TOOL),
            scopes: vec!["ls".into()],
            reason: None,
        },
    );
    assert!(!app.permission_prompt.is_open());
    host_asks(app, FIRST_ASK, ASKED_TOOL, Some(TASK_ID));
    assert!(app.permission_prompt.is_open());
}

/// Cancelling the turn and the rewind picker both clear every queued ask, so
/// neither may be reachable while a moved subagent, which outlives both, waits
/// on one: the prompt takes the keys first, Esc included.
#[test]
fn esc_cannot_cancel_the_turn_over_a_moved_subagents_ask() {
    let mut app = app_with_subagent_id(TASK_ID);
    receive_receipt(&mut app);
    ask_as_the_moved_subagent(&mut app);

    app.last_esc = Some(Instant::now());
    let actions = app.update(Msg::Key(key(KeyCode::Esc)));

    assert!(actions.is_empty());
    assert_eq!(app.status, Status::Streaming);
    let actions = app.update(Msg::Key(key(KeyCode::Char('y'))));
    assert_allowed(&actions, FIRST_ASK);
}

/// A subagent nested in a moved batch has no receipt of its own. It names the
/// batch from its first word, so the batch's receipt adopts its tab too, which
/// keeps a quiet one from failing at the turn's end. Esc there stops it by its
/// own id, not the batch's.
#[test_case(|_| {} ; "a_quiet_one")]
#[test_case(|app: &mut App| nested_event(app, AgentEvent::TextDelta { text: "y".into() }) ; "one_that_goes_on")]
fn esc_in_an_adopted_nested_subagents_tab_stops_it_by_its_own_id(after_the_move: fn(&mut App)) {
    let mut app = streaming_app();
    app.update(agent_msg(tool_start(MOVED_ID, SLOW_TOOL)));
    nested_event(&mut app, AgentEvent::TextDelta { text: "x".into() });
    app.update(agent_msg(moved_done(MOVED_ID)));
    after_the_move(&mut app);
    end_turn(&mut app);

    app.focus_task(NESTED_ID).unwrap();
    assert_eq!(
        app.chats[app.active_chat].task_status(),
        TaskStatus::Working
    );
    app.last_esc = Some(Instant::now());
    let actions = app.update(Msg::Key(key(KeyCode::Esc)));

    assert!(matches!(
        actions.as_slice(),
        [Action::CancelPluginTask { id, .. }] if id == NESTED_ID
    ));
    assert_eq!(
        app.chats[app.active_chat].task_status(),
        TaskStatus::Cancelled
    );
}

/// What a subagent the call [`MOVED_ID`] started says.
pub(crate) fn nested_event(app: &mut App, event: AgentEvent) {
    let info = SubagentInfo {
        parent_call: Some(MOVED_ID.into()),
        ..subagent_info(NESTED_ID, RESEARCH_NAME)
    };
    task_event(app, info, SLOW_TOOL, event, MOVED_RUN);
}

const NESTED_TASK_ID: &str = "toolu_nested_task";

/// A `task` call inside a moved subagent's session names a task of its own
/// when it ends, but it is that session's row, not a moved call's result.
#[test]
fn a_nested_calls_result_in_an_adopted_session_finishes_its_row() {
    let mut app = app_with_subagent_call(MOVED_ID);
    start_subagent(&mut app, NESTED_TASK_ID, RESEARCH_NAME);
    app.update(agent_msg(moved_done(MOVED_ID)));
    moved_subagent_event(&mut app, MOVED_ID, tool_start(NESTED_TASK_ID, SLOW_TOOL));
    let session = app.chat_of_task(MOVED_ID).unwrap();
    assert_eq!(app.chats[session].in_progress_count(), 1);

    moved_subagent_event(&mut app, MOVED_ID, slow_tool_done(NESTED_TASK_ID, false));

    assert_eq!(app.chats[session].in_progress_count(), 0);
    assert_eq!(app.chats[session].task_status(), TaskStatus::Working);
}

const MOVED_MODEL: &str = "anthropic/claude-haiku";
const SUBAGENT_PROMPT: &str = "find the auth middleware";
const MOVED_OPTS: RequestOptions = RequestOptions {
    thinking: ThinkingConfig::Effort(Effort::High),
    fast: true,
    display: ThinkingDisplay::Summarized,
};

fn speak_after_the_move(app: &mut App, info: SubagentInfo) {
    let event = AgentEvent::TextDelta { text: "x".into() };
    task_event(app, info, SLOW_TOOL, event, MOVED_RUN);
}

/// A `task` call that moved before its subagent spoke got a tab copied from
/// its row. The first event of the session completes the tab: it takes
/// messages, and shows the prompt the subagent was given, once, the way a tab
/// the subagent opened itself does.
#[test]
fn a_task_call_moved_before_its_subagent_spoke_gets_a_full_tab() {
    let mut app = streaming_app();
    app.update(agent_msg(tool_start(MOVED_ID, SLOW_TOOL)));
    app.update(agent_msg(moved_done(MOVED_ID)));
    let control = Arc::new(SessionControl::default());
    let mut info = subagent_info(MOVED_ID, RESEARCH_NAME);
    info.model = Some(MOVED_MODEL.into());
    info.opts = Some(MOVED_OPTS);
    info.control = Arc::clone(&control);
    info.prompt = Some(SUBAGENT_PROMPT.into());

    speak_after_the_move(&mut app, info.clone());
    speak_after_the_move(&mut app, info);

    assert_eq!(app.chats.len(), 2);
    let tab = &app.chats[1];
    assert!(
        tab.control
            .as_ref()
            .is_some_and(|tab_control| Arc::ptr_eq(tab_control, &control))
    );
    assert_eq!(tab.model_id.as_deref(), Some(MOVED_MODEL));
    assert_eq!(tab.opts, Some(MOVED_OPTS));
    assert_eq!(tab.task_status(), TaskStatus::Working);
    let prompts = (0..tab.message_count())
        .filter_map(|i| tab.message_at(i))
        .filter(|m| m.role == DisplayRole::User)
        .count();
    assert_eq!(prompts, 1, "shown once");
    assert_eq!(
        tab.message_at(1).map(|m| m.text.as_str()),
        Some(SUBAGENT_PROMPT),
        "right after the call's row"
    );
}

/// A call of the running turn that streams into the buf it hands back.
fn running_call(app: &mut App) -> Option<Arc<SharedBuf>> {
    let buf = Arc::new(SharedBuf::new());
    app.update(agent_msg(tool_start(MOVED_ID, SLOW_TOOL)));
    app.update(agent_msg(AgentEvent::LiveToolBuf {
        id: MOVED_ID.into(),
        body: Arc::clone(&buf),
    }));
    Some(buf)
}

fn running_subagent_call(app: &mut App) -> Option<Arc<SharedBuf>> {
    app.update(agent_msg(tool_start(MOVED_ID, SLOW_TOOL)));
    start_subagent(app, MOVED_ID, RESEARCH_NAME);
    None
}

/// What the plugin that took the call says when it ends, under the run the
/// call left.
pub(crate) fn end_moved_call(app: &mut App, id: &str, end: TaskEnd, output: Option<&str>) {
    let ended = moved_call_ended(id, end, output);
    app.update(agent_msg_with_run_id(ended, MOVED_RUN));
}

pub(crate) fn moved_call_ended(id: &str, end: TaskEnd, output: Option<&str>) -> AgentEvent {
    let done = output.map(|text| {
        let output = ToolOutput::Plain(text.into());
        Box::new(ToolDoneEvent::new(
            id.into(),
            SLOW_TOOL.into(),
            output,
            end == TaskEnd::Failed,
        ))
    });
    AgentEvent::MovedCallEnded {
        id: id.into(),
        end,
        done,
    }
}

fn deliver_moved_result(app: &mut App) {
    end_moved_call(app, MOVED_ID, TaskEnd::Finished, Some(TOOL_OUTPUT_LINE));
}

fn moved_badge_outcome(app: &App) -> Option<Option<BackgroundOutcome>> {
    app.chats[MAIN_CHAT]
        .tool_message(MOVED_ID)
        .and_then(|row| row.background)
        .map(|badge| badge.outcome)
}

fn assert_shows_what_it_writes(app: &mut App, tab: usize, id: &str, buf: &SharedBuf) {
    buf.append(SnapshotLine::plain(TOOL_OUTPUT_LINE.into()));
    let _ = app.tick();
    let body = drawn_body(app, tab, id);
    assert_eq!(body.as_deref(), Some(TOOL_OUTPUT_LINE));
}

fn drawn_body(app: &App, tab: usize, id: &str) -> Option<String> {
    let row = app.chats[tab].tool_message(id)?;
    row.render_snapshot.map(|body| body.text())
}

/// A move racing Esc lands after the run it left was cancelled. The task
/// lives on, so its receipt still opens its tab, which shows its body, and
/// takes back what Esc did to a subagent's. The tab runs until the call's
/// result ends it.
#[test_case(running_call          ; "call")]
#[test_case(running_subagent_call ; "subagent")]
fn a_receipt_landing_after_esc_still_opens_its_task(start: fn(&mut App) -> Option<Arc<SharedBuf>>) {
    let mut app = streaming_app();
    let buf = start(&mut app);
    cancel_app(&mut app);
    app.update(agent_msg(moved_done(MOVED_ID)));

    let tab = app.chat_of_task(MOVED_ID).unwrap();
    assert_eq!(app.chats[tab].task_status(), TaskStatus::Working);
    assert_eq!(app.running_background_tasks().count(), 1);
    assert_eq!(moved_badge_outcome(&app), Some(None));
    if let Some(buf) = buf {
        assert_eq!(app.chats[tab].in_progress_count(), 1);
        assert_shows_what_it_writes(&mut app, tab, MOVED_ID, &buf);
    }

    deliver_moved_result(&mut app);

    assert_eq!(app.chats[tab].task_status(), TaskStatus::Done);
    assert_eq!(
        moved_badge_outcome(&app),
        Some(Some(BackgroundOutcome::Done))
    );
}

/// Esc's ending took the tab's inbox, and the receipt that reopened the tab brought
/// it back. The subagent's next word does not show the prompt a second time: the
/// transcript already opens with it.
#[test]
fn a_reopened_tab_does_not_show_its_prompt_again() {
    let mut app = streaming_app();
    app.update(agent_msg(tool_start(MOVED_ID, SLOW_TOOL)));
    let mut info = subagent_info(MOVED_ID, RESEARCH_NAME);
    info.prompt = Some(SUBAGENT_PROMPT.into());
    speak_after_the_move(&mut app, info.clone());
    cancel_app(&mut app);
    app.update(agent_msg(moved_done(MOVED_ID)));

    speak_after_the_move(&mut app, info);

    let tab = &app.chats[app.chat_of_task(MOVED_ID).unwrap()];
    assert!(tab.control.is_some());
    let prompts = (0..tab.message_count())
        .filter_map(|i| tab.message_at(i))
        .filter(|m| m.role == DisplayRole::User)
        .count();
    assert_eq!(prompts, 1);
}

/// The result can come between Esc and the receipt. It waits for the
/// receipt, so Esc's ending of a subagent's tab is not taken for its own.
#[test_case(running_call          ; "call")]
#[test_case(running_subagent_call ; "subagent")]
fn a_result_landing_between_esc_and_its_receipt_still_ends_the_task(
    start: fn(&mut App) -> Option<Arc<SharedBuf>>,
) {
    let mut app = streaming_app();
    start(&mut app);
    cancel_app(&mut app);
    deliver_moved_result(&mut app);
    app.update(agent_msg(moved_done(MOVED_ID)));

    let tab = app.chat_of_task(MOVED_ID).unwrap();
    assert_eq!(app.chats[tab].task_status(), TaskStatus::Done);
    assert_eq!(app.running_background_tasks().count(), 0);
    assert_eq!(
        moved_badge_outcome(&app),
        Some(Some(BackgroundOutcome::Done))
    );
}

const SUB_MOVED_ID: &str = "toolu_sub_moved";
const SUB_MOVED_RESULT: &str = "what the model reads of it";

/// A call moved out of a subagent gets a task of its own beside the
/// subagent's tab, which stays on its turn and carries the badge. The call's
/// final result ends the task and the badge, and the tab goes on to draw the
/// body the call wrote, as the row of any call does.
#[test]
fn a_call_moved_out_of_a_subagent_gets_its_own_task() {
    let mut app = app_with_subagent_call(TASK_ID);
    let buf = Arc::new(SharedBuf::new());
    for event in [
        tool_start(SUB_MOVED_ID, SLOW_TOOL),
        AgentEvent::LiveToolBuf {
            id: SUB_MOVED_ID.into(),
            body: Arc::clone(&buf),
        },
        moved_done(SUB_MOVED_ID),
    ] {
        app.update(subagent_msg(event, TASK_ID, Some(RESEARCH_NAME)));
    }

    let subagent = app.chat_of_task(TASK_ID).unwrap();
    let tab = app.chat_of_task(SUB_MOVED_ID).unwrap();
    assert_ne!(tab, subagent);
    assert_eq!(app.chats[tab].task_status(), TaskStatus::Working);
    assert_shows_what_it_writes(&mut app, tab, SUB_MOVED_ID, &buf);
    assert!(app.chats[subagent].plugin.is_none());
    assert_eq!(app.chat_index.get(TASK_ID), Some(&subagent));
    assert_eq!(app.running_background_tasks().count(), 1);
    let badge_outcome = |app: &App| {
        app.chats[subagent]
            .tool_message(SUB_MOVED_ID)
            .and_then(|row| row.background)
            .map(|badge| badge.outcome)
    };
    assert_eq!(badge_outcome(&app), Some(None));

    let ended = moved_call_ended(SUB_MOVED_ID, TaskEnd::Finished, Some(SUB_MOVED_RESULT));
    app.update(subagent_msg(ended, TASK_ID, Some(RESEARCH_NAME)));

    assert_eq!(app.chats[tab].task_status(), TaskStatus::Done);
    let body = drawn_body(&app, tab, SUB_MOVED_ID);
    assert_eq!(body.as_deref(), Some(TOOL_OUTPUT_LINE));
    let shown = app.chats[tab].tool_message(SUB_MOVED_ID).unwrap();
    assert_eq!(shown.tool_output.unwrap().as_text(), SUB_MOVED_RESULT);
    assert_eq!(badge_outcome(&app), Some(Some(BackgroundOutcome::Done)));
    assert_eq!(app.chats[subagent].task_status(), TaskStatus::Working);
}

/// `--exit-on-done` holds its exit while a moved call is out. A quit by
/// hand never waits.
#[test_case(true,  false, true  ; "outstanding")]
#[test_case(false, false, false ; "settled")]
#[test_case(true,  true,  false ; "quit_by_hand")]
fn exit_on_done_awaits_background_work(outstanding: bool, quit: bool, awaits: bool) {
    let mut app = exit_on_done_app(Some(BACKGROUND_WAIT));
    if !outstanding {
        tell_background(&mut app, &[], false);
    }
    end_turn(&mut app);
    if quit {
        app.update(Msg::Key(kb::QUIT.to_key_event()));
    }

    assert_eq!(app.exit_request, ExitRequest::Success);
    assert_eq!(app.awaits_background(Instant::now()), awaits);
}

const BACKGROUND_WAIT: Duration = Duration::from_secs(600);

/// An `--exit-on-done` app whose run holds a receipt for [`MOVED_ID`].
fn exit_on_done_app(background_wait: Option<Duration>) -> App {
    let mut app = test_app();
    start_turn(&mut app);
    app.exit_when_done(background_wait);
    tell_background(&mut app, &[MOVED_ID], false);
    app
}

/// The result is in, so its run goes first, however long the wait was meant to be. Nobody
/// may be there to answer what else is open.
#[test_case(Some(BACKGROUND_WAIT), |_| {}, true ; "in_time")]
#[test_case(None, |_| {}, true ; "without_any_wait")]
#[test_case(Some(BACKGROUND_WAIT), open_pack_review, false ; "a_form_is_open")]
fn exit_on_done_waits_for_a_wake_that_is_due(
    background_wait: Option<Duration>,
    meanwhile: fn(&mut App),
    awaits: bool,
) {
    let mut app = exit_on_done_app(background_wait);
    tell_background(&mut app, &[], true);
    end_turn(&mut app);
    meanwhile(&mut app);

    assert_eq!(app.exit_request, ExitRequest::Success);
    assert_eq!(app.awaits_background(Instant::now()), awaits);
}

/// A plugin can ask for one as the turn ends. Its start says nothing of a result that waits
/// behind it, only its end does. How it went is not how the turn went.
#[test_case(ran_well() ; "that_went_well")]
#[test_case(ran_into_an_error() ; "that_failed")]
fn exit_on_done_waits_for_what_is_behind_a_compaction(outcome: RunOutcome) {
    let mut app = exit_on_done_app(Some(BACKGROUND_WAIT));
    tell_background(&mut app, &[], true);
    end_turn(&mut app);

    let item = QueueItemId(HOSTS_RUN.into());
    host_starts(&mut app, RunCause::Compact { item });
    assert!(app.awaits_background(Instant::now()));

    tell_background(&mut app, &[], true);
    end_hosts_run(&mut app, outcome);
    assert_eq!(app.exit_request, ExitRequest::Success);
    assert!(app.awaits_background(Instant::now()));

    tell_background(&mut app, &[], false);
    assert!(!app.awaits_background(Instant::now()));
}

/// A failed turn exits with its error. The background wait must not hold it
/// until a woken run turns it into a success.
#[test]
fn exit_on_done_exits_a_failed_turn_without_waiting() {
    let mut app = exit_on_done_app(Some(BACKGROUND_WAIT));
    app.update(agent_msg(agent_error(AGENT_ERROR_MSG)));

    assert_eq!(app.exit_request, ExitRequest::Error);
    assert!(!app.awaits_background(Instant::now()));
}

/// One deadline from the first held exit covers the whole wait, so a woken
/// run does not extend it. No wait at all exits at once.
#[test_case(Some(BACKGROUND_WAIT) ; "lapses")]
#[test_case(None ; "zero_timeout_does_not_wait")]
fn exit_on_done_stops_waiting_for_background_work(background_wait: Option<Duration>) {
    let mut app = exit_on_done_app(background_wait);
    end_turn(&mut app);
    let first_exit = Instant::now();
    assert_eq!(app.awaits_background(first_exit), background_wait.is_some());

    app.status = Status::Streaming;
    end_turn(&mut app);
    let lapsed = first_exit + background_wait.unwrap_or_default();
    assert_eq!(app.exit_request, ExitRequest::Success);
    assert!(!app.awaits_background(lapsed));
}

/// The final result comes from the Lua thread and the receipt from the
/// dispatcher, so a call that ends right after its move can report first.
/// The task must still end, or its tab would run forever.
#[test]
fn a_final_result_that_beats_its_receipt_still_ends_the_task() {
    let mut app = streaming_app();
    let buf = Arc::new(SharedBuf::new());
    app.update(agent_msg(tool_start(MOVED_ID, SLOW_TOOL)));
    app.update(agent_msg(AgentEvent::LiveToolBuf {
        id: MOVED_ID.into(),
        body: Arc::clone(&buf),
    }));
    deliver_moved_result(&mut app);

    app.update(agent_msg(moved_done(MOVED_ID)));

    let tab = app.chat_of_task(MOVED_ID).unwrap();
    assert_eq!(app.chats[tab].task_status(), TaskStatus::Done);
    assert_eq!(app.running_background_tasks().count(), 0);
    assert_eq!(
        app.chats[MAIN_CHAT]
            .tool_message(MOVED_ID)
            .and_then(|row| row.background)
            .and_then(|badge| badge.outcome),
        Some(BackgroundOutcome::Done)
    );
}

/// The user stopped the task and deleted its tab before the call honoured
/// the stop: the badge settles at the stop, and the late final is dropped.
#[test]
fn a_final_result_after_its_tab_was_deleted_is_dropped() {
    let (mut app, _buf) = app_with_moved_call();
    end_turn(&mut app);
    app.stop_task(MOVED_ID).unwrap();
    app.remove_task(MOVED_ID).unwrap();

    deliver_moved_result(&mut app);

    assert!(app.chat_of_task(MOVED_ID).is_err());
    assert_eq!(
        app.chats[MAIN_CHAT]
            .tool_message(MOVED_ID)
            .and_then(|row| row.background)
            .and_then(|badge| badge.outcome),
        Some(BackgroundOutcome::Cancelled)
    );
}

/// A moved row whose tab was deleted has no task to open, so a click takes
/// the row's own click rather than flashing an unknown task.
#[test]
fn clicking_a_moved_row_whose_tab_is_gone_takes_the_rows_own_click() {
    let (mut app, _buf) = app_with_moved_call();
    end_turn(&mut app);
    deliver_moved_result(&mut app);
    app.remove_task(MOVED_ID).unwrap();
    let zone = Rect::new(0, 0, 80, 20);
    set_zone(&mut app, SelectionZone::Messages, zone);
    let mut terminal = Terminal::new(TestBackend::new(zone.width, zone.bottom())).unwrap();
    terminal
        .draw(|frame| app.active_chat().view(frame, zone, false, true, &[]))
        .unwrap();
    app.active_chat().scroll_to_top();
    let area = app.msg_area();
    assert_eq!(
        app.chats[MAIN_CHAT].handle_click(0, 0, area),
        ClickOutcome::OpenTask(MOVED_ID.into()),
        "the click lands on the moved row"
    );

    app.update(mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 0));
    app.update(mouse_event(MouseEventKind::Up(MouseButton::Left), 0, 0));

    assert_eq!(app.status_bar.flash_text(), None);
    assert_eq!(app.active_chat, MAIN_CHAT);
}

/// A `task` call moved off its turn, whose subagent spoke since.
fn app_with_moved_subagent() -> App {
    let mut app = streaming_app();
    app.update(agent_msg(tool_start(MOVED_ID, SLOW_TOOL)));
    app.update(agent_msg(moved_done(MOVED_ID)));
    speak_after_the_move(&mut app, subagent_info(MOVED_ID, RESEARCH_NAME));
    app
}

/// Every run that parked gets the retry: one left out would wait forever.
/// Esc ends the turn's run, not the task moved off it, so the task keeps its.
#[test_case(false ; "enter")]
#[test_case(true  ; "esc_then_enter")]
fn one_enter_retries_every_run_parked_on_auth(esc_first: bool) {
    let mut app = app_with_moved_subagent();
    let of_the_turn = login_lapses(&mut app, None);
    let of_the_task = login_lapses(&mut app, Some(MOVED_ID));
    let mut parked = vec![of_the_turn, of_the_task];

    if esc_first {
        cancel_app(&mut app);
        parked.remove(0);
    }

    assert_retries(&auth_retry_enter(&mut app), &parked);
    assert_retries(&auth_retry_enter(&mut app), &[]);
}

/// What happens before the receipt of a call lands.
enum BeforeReceipt {
    Esc,
    LoginLapses,
    LoginSettles,
}

/// Esc sweeps the chat ahead of the receipt that adopts it, and a chat that was
/// swept waits on no login. The subagent says nothing more until the login is
/// retried, so the receipt has to bring it back.
#[test_case(&[BeforeReceipt::Esc, BeforeReceipt::LoginLapses], true ; "lapsed_after_esc")]
#[test_case(&[BeforeReceipt::LoginLapses, BeforeReceipt::Esc], true ; "lapsed_before_esc")]
#[test_case(&[BeforeReceipt::Esc, BeforeReceipt::LoginLapses, BeforeReceipt::LoginSettles], false ; "settled_by_then")]
fn a_login_that_lapsed_as_esc_hit_is_retried_once_its_call_moved(
    steps: &[BeforeReceipt],
    parked: bool,
) {
    let mut app = streaming_app();
    app.update(agent_msg(tool_start(MOVED_ID, SLOW_TOOL)));
    speak_after_the_move(&mut app, subagent_info(MOVED_ID, RESEARCH_NAME));
    let ask = AskId(MOVED_ID.into());
    for step in steps {
        match step {
            BeforeReceipt::Esc => cancel_app(&mut app),
            BeforeReceipt::LoginLapses => {
                login_lapses(&mut app, Some(MOVED_ID));
            }
            BeforeReceipt::LoginSettles => login_settles(&mut app, &ask),
        }
    }
    app.update(agent_msg(moved_done(MOVED_ID)));

    let tab = &app.chats[app.chat_of_task(MOVED_ID).unwrap()];
    let mut rows = (0..tab.message_count()).filter_map(|row| tab.message_at(row));
    assert_eq!(rows.any(|row| row.text == AUTH_EXPIRED_MSG), parked);
    let asks = Vec::from_iter(parked.then_some(ask));
    assert_retries(&auth_retry_enter(&mut app), &asks);
}

/// A task off the turn waiting on auth holds nothing of the main session:
/// no needs-input status to block its wakes, and the next message is the
/// user's, sent as usual on top of the retry.
#[test]
fn a_task_awaiting_auth_lets_the_main_chat_go_on() {
    let mut app = app_with_moved_subagent();
    end_turn(&mut app);
    let ask = login_lapses(&mut app, Some(MOVED_ID));

    assert!(!app.awaiting_input());
    assert_eq!(app.attention(), None);

    let actions = type_and_submit(&mut app, QUEUED_PROMPT);

    assert_retries(&actions, &[ask]);
    assert!(matches!(&actions[..], [_, Action::SendMessage(s)] if s.message == QUEUED_PROMPT));
}

/// A task that ended while parked, or whose login another client renewed, has no
/// retry left to wait for, and the next message reaches the main chat untouched.
#[test_case(|app: &mut App| { app.stop_task(MOVED_ID).unwrap(); } ; "stopped")]
#[test_case(|app: &mut App| moved_subagent_event(app, MOVED_ID, AgentEvent::StreamClosed) ; "session_closed")]
#[test_case(|app: &mut App| login_settles(app, &AskId(MOVED_ID.into())) ; "renewed_elsewhere")]
fn a_task_auth_park_never_goes_stale(lift: fn(&mut App)) {
    let mut app = app_with_moved_subagent();
    end_turn(&mut app);
    login_lapses(&mut app, Some(MOVED_ID));

    lift(&mut app);
    let actions = type_and_submit(&mut app, QUEUED_PROMPT);

    assert!(matches!(&actions[..], [Action::SendMessage(s)] if s.message == QUEUED_PROMPT));
}

/// An auth ask still in flight when its subagent ended has no run to retry.
#[test]
fn a_finished_subagent_late_auth_ask_never_parks() {
    let mut app = app_with_subagent_id("sub1");
    app.stop_task("sub1").unwrap();

    login_lapses(&mut app, Some("sub1"));

    assert!(!app.awaiting_input());
    assert_retries(&auth_retry_enter(&mut app), &[]);
}

/// A moved subagent's run can end while its call is out: a woken run follows,
/// or its handler prompts again. Until the call's final result it works, so
/// quitting warns of it and a rewind stops it.
#[test]
fn a_moved_subagent_works_until_its_call_ends() {
    let mut app = app_with_moved_subagent();
    let tab = app.chat_of_task(MOVED_ID).unwrap();

    moved_subagent_event(&mut app, MOVED_ID, done());

    assert_eq!(app.chats[tab].task_status(), TaskStatus::Working);
    assert_eq!(app.running_background_tasks().count(), 1);
}

/// A session a plugin opened on its own shows up idle, and no prompt of it says
/// so when it starts. Its run's own events are what mark it working.
#[test]
fn a_plugins_own_session_works_once_it_runs() {
    let mut app = test_app();
    open_plugin_task(&mut app, MONITOR_ID, MONITOR_NAME);
    let tab = app.chat_of_task(MONITOR_ID).unwrap();
    assert_eq!(app.chats[tab].task_status(), TaskStatus::Idle);

    plugin_event(&mut app, AgentEvent::TextDelta { text: "x".into() });

    assert_eq!(app.chats[tab].task_status(), TaskStatus::Working);
}

const OWNER_MISMATCH: &str = "the wrong state holds the keyboard";
const OWNER_NOT_OPENED: &str = "the later owner has to be open for the earlier one to beat it";
const OWNER_INPUT_MISMATCH: &str = "the chat input is focused only when the chat owns the keyboard";
const OWNER_OVERLAY_MISMATCH: &str =
    "an overlay is open exactly when a state with its own Overlay holds the keyboard";
const OWNER_SUBAGENT_QUEUE: &str = "the session queue has no focus left to hold on a subagent tab";
const OWNER_NOT_CLOSED: &str = "closing every overlay leaves the owner's overlay open";

fn open_file_picker(app: &mut App) {
    app.file_picker.open(env!("CARGO_MANIFEST_DIR"));
}

fn open_host_form(app: &mut App) {
    let questions = vec![Question {
        question: OWNER_MISMATCH.into(),
        header: String::new(),
        options: Vec::new(),
        multi_select: false,
    }];
    let asked = Ask::Question {
        questions,
        tool_call: None,
    };
    app.host_form(AskId(MONITOR_ID.into()), asked);
}

const QUESTION_LEFT: &str = "nobody would hear the answer to a session that is gone";
const NOTICE: &str = "Question waiting";

/// `/new` and a session that loads into the tab.
#[test]
fn a_question_goes_with_its_session() {
    let mut app = test_app();
    open_host_form(&mut app);
    assert_eq!(app.attention(), Some(Attention::Question));

    app.reset_session();

    assert!(!app.awaiting_input(), "{QUESTION_LEFT}");
}

/// The tab of a finished task has no input box to show it above.
#[test]
fn a_question_put_aside_says_so_in_every_tab() {
    let mut app = app_with_subagent();
    finish_subagent(&mut app, TASK_ID, false);
    open_host_form(&mut app);
    app.close_all_overlays();
    assert!(rendered(&mut app).contains(NOTICE));

    app.focus_task(TASK_ID).unwrap();

    let screen = rendered(&mut app);
    assert!(screen.contains(NOTICE), "{screen}");
    assert!(screen.contains(NO_INPUT_TAB_HINT.trim()), "{screen}");
}

/// The question of a moved call can come once the turn is over.
#[test]
fn a_question_takes_the_keys_of_a_plan_form() {
    let (_dir, mut app) = plan_app();
    open_host_form(&mut app);
    assert_eq!(app.keyboard_owner(), KeyboardOwner::HostForm);

    app.update(Msg::Key(key(KeyCode::Esc)));

    assert_eq!(app.keyboard_owner(), KeyboardOwner::PlanForm);
}

/// Exhaustive on purpose: a new owner does not build until it can be opened.
fn open_owner(app: &mut App, owner: KeyboardOwner) {
    match owner {
        KeyboardOwner::Alert => open_alert(app),
        KeyboardOwner::Permission => open_permission_prompt(app),
        KeyboardOwner::HostForm => open_host_form(app),
        KeyboardOwner::PackReview => open_pack_review(app),
        KeyboardOwner::PlanForm => open_plan_form(app),
        KeyboardOwner::Help => open_help(app),
        KeyboardOwner::Usage => open_usage(app),
        KeyboardOwner::Btw => open_btw(app),
        KeyboardOwner::FocusedFloat => open_cursor_float(app),
        KeyboardOwner::FocusedSplit => open_split_window(app, Split::Below),
        KeyboardOwner::Search => open_search(app),
        KeyboardOwner::FilePicker => open_file_picker(app),
        KeyboardOwner::SessionPicker => app.session_picker.open(),
        KeyboardOwner::TaskPicker => app.open_tasks(),
        KeyboardOwner::Queue => focus_queue(app),
        KeyboardOwner::RewindPicker => open_rewind(app),
        KeyboardOwner::ThemePicker => open_theme(app),
        KeyboardOwner::ModelPicker => open_model_picker(app),
        KeyboardOwner::LoginPicker => open_login_provider_list(app),
        KeyboardOwner::McpPicker => open_mcp(app),
        KeyboardOwner::Permissions => open_permissions(app),
        KeyboardOwner::Chat => {}
    }
}

#[test_case(KeyboardOwner::Alert ; "alert")]
#[test_case(KeyboardOwner::FocusedFloat ; "focused_float")]
#[test_case(KeyboardOwner::Permission ; "permission")]
#[test_case(KeyboardOwner::HostForm ; "host_form")]
#[test_case(KeyboardOwner::PackReview ; "pack_review")]
#[test_case(KeyboardOwner::PlanForm ; "plan_form")]
#[test_case(KeyboardOwner::Help ; "help")]
#[test_case(KeyboardOwner::Usage ; "usage")]
#[test_case(KeyboardOwner::Btw ; "btw")]
#[test_case(KeyboardOwner::FocusedSplit ; "focused_split")]
#[test_case(KeyboardOwner::Search ; "search")]
#[test_case(KeyboardOwner::FilePicker ; "file_picker")]
#[test_case(KeyboardOwner::SessionPicker ; "session_picker")]
#[test_case(KeyboardOwner::TaskPicker ; "task_picker")]
#[test_case(KeyboardOwner::Queue ; "queue")]
#[test_case(KeyboardOwner::RewindPicker ; "rewind_picker")]
#[test_case(KeyboardOwner::ThemePicker ; "theme_picker")]
#[test_case(KeyboardOwner::ModelPicker ; "model_picker")]
#[test_case(KeyboardOwner::LoginPicker ; "login_picker")]
#[test_case(KeyboardOwner::McpPicker ; "mcp_picker")]
#[test_case(KeyboardOwner::Permissions ; "permissions")]
#[test_case(KeyboardOwner::Chat ; "chat")]
fn each_owner_alone_holds_the_keyboard(owner: KeyboardOwner) {
    let mut app = test_app();
    open_owner(&mut app, owner);

    assert_eq!(app.keyboard_owner(), owner, "{OWNER_MISMATCH}: {owner:?}");
    assert_eq!(
        app.input_focused(),
        owner == KeyboardOwner::Chat,
        "{OWNER_INPUT_MISMATCH}: {owner:?}"
    );
    assert_eq!(
        app.any_overlay_open(),
        !matches!(
            owner,
            KeyboardOwner::PlanForm | KeyboardOwner::Queue | KeyboardOwner::Chat
        ),
        "{OWNER_OVERLAY_MISMATCH}: {owner:?}"
    );

    app.close_all_overlays();

    assert!(!app.any_overlay_open(), "{OWNER_NOT_CLOSED}: {owner:?}");
}

#[test_case(KeyboardOwner::Alert, KeyboardOwner::FocusedFloat ; "alert_over_focused_float")]
#[test_case(KeyboardOwner::FocusedFloat, KeyboardOwner::Permission ; "focused_float_over_permission")]
#[test_case(KeyboardOwner::Permission, KeyboardOwner::PackReview ; "permission_over_pack_review")]
#[test_case(KeyboardOwner::Permission, KeyboardOwner::HostForm ; "permission_over_host_form")]
#[test_case(KeyboardOwner::PackReview, KeyboardOwner::HostForm ; "pack_review_over_host_form")]
#[test_case(KeyboardOwner::Btw, KeyboardOwner::HostForm ; "btw_over_host_form")]
#[test_case(KeyboardOwner::HostForm, KeyboardOwner::FocusedSplit ; "host_form_over_focused_split")]
#[test_case(KeyboardOwner::PackReview, KeyboardOwner::PlanForm ; "pack_review_over_plan_form")]
#[test_case(KeyboardOwner::PlanForm, KeyboardOwner::Help ; "plan_form_over_help")]
#[test_case(KeyboardOwner::Help, KeyboardOwner::Usage ; "help_over_usage")]
#[test_case(KeyboardOwner::Usage, KeyboardOwner::Btw ; "usage_over_btw")]
#[test_case(KeyboardOwner::Btw, KeyboardOwner::FocusedSplit ; "btw_over_focused_split")]
#[test_case(KeyboardOwner::FocusedSplit, KeyboardOwner::Search ; "focused_split_over_search")]
#[test_case(KeyboardOwner::Search, KeyboardOwner::FilePicker ; "search_over_file_picker")]
#[test_case(KeyboardOwner::FilePicker, KeyboardOwner::SessionPicker ; "file_picker_over_session_picker")]
#[test_case(KeyboardOwner::SessionPicker, KeyboardOwner::TaskPicker ; "session_picker_over_task_picker")]
#[test_case(KeyboardOwner::TaskPicker, KeyboardOwner::Queue ; "task_picker_over_queue")]
#[test_case(KeyboardOwner::Queue, KeyboardOwner::RewindPicker ; "queue_over_rewind_picker")]
#[test_case(KeyboardOwner::RewindPicker, KeyboardOwner::ThemePicker ; "rewind_picker_over_theme_picker")]
#[test_case(KeyboardOwner::ThemePicker, KeyboardOwner::ModelPicker ; "theme_picker_over_model_picker")]
#[test_case(KeyboardOwner::ModelPicker, KeyboardOwner::LoginPicker ; "model_picker_over_login_picker")]
#[test_case(KeyboardOwner::LoginPicker, KeyboardOwner::McpPicker ; "login_picker_over_mcp_picker")]
fn the_earlier_owner_holds_the_keyboard_over_the_next(
    earlier: KeyboardOwner,
    later: KeyboardOwner,
) {
    let mut app = test_app();
    open_owner(&mut app, earlier);
    open_owner(&mut app, later);

    assert!(app.holds_keyboard(later), "{OWNER_NOT_OPENED}: {later:?}");
    assert_eq!(
        app.keyboard_owner(),
        earlier,
        "{OWNER_MISMATCH}: {earlier:?} over {later:?}"
    );
}

#[test]
fn a_focused_queue_on_a_subagent_tab_does_not_hold_the_keyboard() {
    let mut app = app_with_subagent();
    focus_queue(&mut app);
    assert_eq!(
        app.keyboard_owner(),
        KeyboardOwner::Queue,
        "{OWNER_MISMATCH}"
    );

    app.run_builtin(BuiltinAction::NextChat);

    assert_eq!(
        app.keyboard_owner(),
        KeyboardOwner::Chat,
        "{OWNER_SUBAGENT_QUEUE}"
    );
}

const OWNER_LEAKED_A_KEY: &str = "a key the holder of the keyboard answers must not reach the chat";

/// `<C-h>` opens the help from the chat, so a holder that does not answer it
/// lets the help open. Left out is the help itself, which closes on `<C-h>`,
/// so a leak would look the same.
#[test_case(KeyboardOwner::Alert ; "alert")]
#[test_case(KeyboardOwner::FocusedFloat ; "focused_float")]
#[test_case(KeyboardOwner::Permission ; "permission")]
#[test_case(KeyboardOwner::HostForm ; "host_form")]
#[test_case(KeyboardOwner::PackReview ; "pack_review")]
#[test_case(KeyboardOwner::PlanForm ; "plan_form")]
#[test_case(KeyboardOwner::Usage ; "usage")]
#[test_case(KeyboardOwner::Btw ; "btw")]
#[test_case(KeyboardOwner::FocusedSplit ; "focused_split")]
#[test_case(KeyboardOwner::Search ; "search")]
#[test_case(KeyboardOwner::FilePicker ; "file_picker")]
#[test_case(KeyboardOwner::SessionPicker ; "session_picker")]
#[test_case(KeyboardOwner::TaskPicker ; "task_picker")]
#[test_case(KeyboardOwner::Queue ; "queue")]
#[test_case(KeyboardOwner::RewindPicker ; "rewind_picker")]
#[test_case(KeyboardOwner::ThemePicker ; "theme_picker")]
#[test_case(KeyboardOwner::ModelPicker ; "model_picker")]
#[test_case(KeyboardOwner::LoginPicker ; "login_picker")]
#[test_case(KeyboardOwner::McpPicker ; "mcp_picker")]
fn the_holder_of_the_keyboard_keeps_a_shortcut_from_the_chat(owner: KeyboardOwner) {
    let mut app = test_app();
    open_owner(&mut app, owner);

    app.update(Msg::Key(kb::HELP.to_key_event()));

    assert!(!app.help_modal.is_open(), "{OWNER_LEAKED_A_KEY}: {owner:?}");
}

const PALETTE_ESC_LEAKED: &str = "the Esc that closes the palette is the palette's, not the chat's";

#[test]
fn the_escape_that_closes_the_palette_stays_out_of_the_chat() {
    let mut app = test_app();
    type_slash(&mut app);
    assert!(palette_open(&mut app));

    press(&mut app, KeyCode::Esc);

    assert!(!palette_open(&mut app));
    assert_eq!(app.status_bar.flash_text(), None, "{PALETTE_ESC_LEAKED}");
}
