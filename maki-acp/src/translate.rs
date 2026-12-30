use std::borrow::Cow;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use agent_client_protocol_schema::v1::{
    ClientCapabilities, ContentBlock, ContentChunk, Cost, Diff, EmbeddedResourceResource,
    EnvVariable, HttpHeader, ImageContent, Implementation, McpServer, SessionInfo as ListedSession,
    SessionUpdate, StopReason, TextContent, ToolCall, ToolCallContent, ToolCallId,
    ToolCallLocation, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind, UsageUpdate,
};
use maki_agent::tools::ToolRegistry;
use maki_agent::types::append_instruction_file;
use maki_agent::{Cutter, DisplayItem, display_order};
use maki_protocol::{
    AskKinds, CallState, ClientInfo, ClientKind, DoneReason, Image,
    ImageMediaType as PromptMediaType, McpServerConfig, NameValue, PermissionAsk, PromptInput,
    SessionSummary, Subscriber, ThreadView, TokenUsage, ToolCall as HostToolCall,
    ToolCallId as HostToolCallId, ToolContent, ToolOutput, ToolStatus,
};
use maki_providers::{ContentBlock as MsgBlock, ImageMediaType, Message, Role as MsgRole};
use serde::Deserialize;
use serde_json::Value;
use tokio::fs;

use crate::elicitation;

const MIN_FENCE_LEN: usize = 3;
/// What a client that never said its name is listed as.
const UNNAMED_CLIENT: &str = "acp";
const WRITE_TOOL: &str = "write";
/// Nobody reads the diff of a giant file.
const MAX_DIFF_OLD_TEXT_BYTES: u64 = 256 * 1024;
const CONTENT_FIELD: &str = "content";
const APPEND_FIELD: &str = "append";
const MCP_SERVERS_FIELD: &str = "mcpServers";
const TYPE_FIELD: &str = "type";
const NAME_FIELD: &str = "name";
/// What separates a cut-off reply from the note history adds after it.
const CUT_NOTE_SEPARATOR: &str = "\n\n";
const CUTTERS: [Cutter; 2] = [Cutter::User, Cutter::Parent];
/// Model pricing is quoted in US dollars, so that is the reported currency.
const CURRENCY: &str = "USD";
const NOTICE_ID_PREFIX: &str = "notice-";

/// File-level tools report a location so the client can follow along. Directory
/// scoped tools (glob, grep, list) and commands (bash) target no single file.
const FILE_TOOLS: &[&str] = &[
    "read",
    "write",
    "edit",
    "multiedit",
    "edit_lines",
    "insert_lines",
    "index",
    "view_image",
];

/// Zed renders tool output as markdown, so bare text loses its newlines.
/// We wrap it in a backtick fence (longer than any run inside the text)
/// to keep the original formatting.
fn fenced(text: &str) -> String {
    let longest_backtick_run = text
        .split(|c: char| c != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat(MIN_FENCE_LEN.max(longest_backtick_run + 1));
    format!("{fence}\n{text}\n{fence}")
}

pub fn tool_kind(name: &str) -> ToolKind {
    ToolRegistry::global()
        .get(name)
        .and_then(|entry| entry.tool.tool_kind().map(parse_tool_kind))
        .unwrap_or(ToolKind::Other)
}

fn parse_tool_kind(s: &str) -> ToolKind {
    match s {
        "read" => ToolKind::Read,
        "edit" => ToolKind::Edit,
        "delete" => ToolKind::Delete,
        "move" => ToolKind::Move,
        "search" => ToolKind::Search,
        "execute" => ToolKind::Execute,
        "think" => ToolKind::Think,
        "fetch" => ToolKind::Fetch,
        "switch_mode" => ToolKind::SwitchMode,
        _ => ToolKind::Other,
    }
}

pub fn text_delta(text: &str) -> SessionUpdate {
    SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
        text.to_string(),
    ))))
}

/// An accepted observation's line, such as a background result, as a
/// finished card, so it stands apart from the reply. The card has no
/// content: the body the model read is never shown.
pub fn notice(id: &str, line: &str) -> SessionUpdate {
    SessionUpdate::ToolCall(
        ToolCall::new(
            ToolCallId::from(format!("{NOTICE_ID_PREFIX}{id}")),
            line.to_owned(),
        )
        .kind(ToolKind::Other)
        .status(ToolCallStatus::Completed),
    )
}

pub fn thinking_delta(text: &str) -> SessionUpdate {
    SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
        text.to_string(),
    ))))
}

pub fn tool_pending(id: &str, name: &str) -> SessionUpdate {
    let kind = tool_kind(name);
    SessionUpdate::ToolCall(
        ToolCall::new(ToolCallId::from(id.to_string()), name.to_string())
            .kind(kind)
            .status(ToolCallStatus::Pending),
    )
}

/// A call's update as its status moves: announced, started, then ended.
/// `before` is the call as the client last heard of it, `None` for one it
/// never did. A call that moved to the background ended with its receipt, and
/// ends again with its result, maybe after its turn: v1 lets an update come at
/// any time and replaces the fields it names. Anything else about a call is
/// not something v1 says.
pub fn tool_call(
    call: &HostToolCall,
    before: Option<&HostToolCall>,
    cwd: &Path,
    home: Option<&Path>,
) -> Option<SessionUpdate> {
    let status = before.map(|before| &before.status);
    let was_open = status
        .is_none_or(|status| matches!(status, ToolStatus::Pending | ToolStatus::Running))
        || before.is_some_and(|before| before.backgrounded && !call.backgrounded);
    match (&call.status, status) {
        (ToolStatus::Pending, None) => Some(tool_pending(&call.id.0, &call.tool)),
        (ToolStatus::Running, None | Some(ToolStatus::Pending)) => {
            Some(tool_start(call, cwd, home))
        }
        (ToolStatus::Done | ToolStatus::Error | ToolStatus::Cancelled, _) if was_open => {
            Some(tool_done(call, cwd, home))
        }
        _ => None,
    }
}

fn tool_start(call: &HostToolCall, cwd: &Path, home: Option<&Path>) -> SessionUpdate {
    let mut fields = ToolCallUpdateFields::new()
        .status(ToolCallStatus::InProgress)
        .title(call.summary.clone())
        .raw_input(call.raw_input.clone());

    let locations = tool_locations(&call.tool, call.raw_input.as_ref(), cwd, home);
    if !locations.is_empty() {
        fields = fields.locations(locations);
    }

    SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        ToolCallId::from(call.id.0.clone()),
        fields,
    ))
}

/// Zed merges a permission request into the `tool_call_update` we sent a
/// moment earlier, so it already shows the file. JetBrains renders the request
/// on its own, which is why we repeat the context here. Without a raw input
/// (the host never saw the call start) the dialog stays what it always was: a
/// title built from the permission scopes.
pub async fn permission_update(
    ask: &PermissionAsk,
    title: String,
    cwd: &Path,
    home: Option<&Path>,
) -> ToolCallUpdate {
    let mut fields = ToolCallUpdateFields::new().title(title);
    let raw_input = &ask.raw_input;

    if !raw_input.is_null() {
        fields = fields
            .kind(tool_kind(&ask.tool))
            .raw_input(raw_input.clone());

        let locations = tool_locations(&ask.tool, Some(raw_input), cwd, home);
        if !locations.is_empty() {
            fields = fields.locations(locations);
        }

        if let Some(diff) = write_diff(&ask.tool, raw_input, cwd, home).await {
            fields = fields.content(vec![ToolCallContent::Diff(diff)]);
        }
    }

    ToolCallUpdate::new(ToolCallId::from(ask.tool_call.0.clone()), fields)
}

/// `write` replaces the whole file, so its input is the new text and the disk
/// still holds the old one: the write lock is only taken once permission is
/// granted. With `append` the input is only the tail, so the new text is old
/// plus tail, or the user would approve what looks like wiping the file. `edit`
/// gets no diff on purpose, applying its old_string/new_string here would be a
/// second copy of the plugin's logic, free to drift.
///
/// A file that cannot be read whole gives no diff, or it would pass for a new
/// one.
async fn write_diff(
    tool: &str,
    raw_input: &Value,
    cwd: &Path,
    home: Option<&Path>,
) -> Option<Diff> {
    if tool != WRITE_TOOL {
        return None;
    }
    let content = raw_input.get(CONTENT_FIELD)?.as_str()?;
    let append = raw_input.get(APPEND_FIELD).and_then(Value::as_bool) == Some(true);
    let path = resolve_path(input_path(raw_input)?, cwd, home)?;
    let old_text = match fs::metadata(&path).await {
        // A FIFO reports a length of zero and would block the read.
        Ok(meta) if meta.len() > MAX_DIFF_OLD_TEXT_BYTES || !meta.is_file() => return None,
        Ok(_) => Some(fs::read_to_string(&path).await.ok()?),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(_) => return None,
    };
    let new_text = match (&old_text, append) {
        (Some(old), true) => format!("{old}{content}"),
        _ => content.to_owned(),
    };
    Some(Diff::new(path, new_text).old_text(old_text))
}

/// Where in a file a call is at, as its input says.
struct FileSpot {
    path: PathBuf,
    /// 1-based.
    line: Option<u32>,
}

/// A file change a finished call reports.
struct FileChange<'a> {
    path: &'a Path,
    /// `None` when the call created the file.
    old_text: Option<&'a str>,
    new_text: &'a str,
}

/// File locations the tool call touches, per ACP "Following the Agent". v1
/// lines are 0-based.
fn tool_locations(
    tool: &str,
    raw_input: Option<&serde_json::Value>,
    cwd: &Path,
    home: Option<&Path>,
) -> Vec<ToolCallLocation> {
    input_spot(tool, raw_input, cwd, home)
        .map(|spot| ToolCallLocation::new(spot.path).line(spot.line.map(|line| line - 1)))
        .into_iter()
        .collect()
}

/// The file a file tool's input names. The client expects absolute paths,
/// so `~` and relative paths are resolved against the session's home and
/// cwd.
fn input_spot(
    tool: &str,
    raw_input: Option<&serde_json::Value>,
    cwd: &Path,
    home: Option<&Path>,
) -> Option<FileSpot> {
    if !FILE_TOOLS.contains(&tool) {
        return None;
    }
    let raw = raw_input?;
    let path = resolve_path(input_path(raw)?, cwd, home)?;
    Some(FileSpot {
        path,
        line: input_line(tool, raw),
    })
}

/// The target file: `path`, or its schema alias `file_path` when the model
/// used that spelling.
fn input_path(raw_input: &serde_json::Value) -> Option<&str> {
    raw_input
        .get("path")
        .or_else(|| raw_input.get("file_path"))?
        .as_str()
        .filter(|s| !s.is_empty())
}

/// `~`, `~/x`, and relative paths become absolute. Other `~` spellings
/// (`~user`) have no expansion. ACP clients require absolute paths in
/// locations, so anything unresolvable yields None instead of a bogus path.
fn resolve_path(raw: &str, cwd: &Path, home: Option<&Path>) -> Option<PathBuf> {
    if raw.starts_with('~') {
        if raw == "~" {
            return home.map(Path::to_path_buf);
        }
        let rest = raw.strip_prefix("~/")?;
        return home.map(|h| h.join(rest));
    }
    let p = Path::new(raw);
    Some(if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    })
}

/// The 1-based line a tool call focuses on, when its input says so. ACP's
/// `line` is 0-based (Zed uses it as a buffer row).
fn input_line(tool: &str, raw_input: &serde_json::Value) -> Option<u32> {
    let key = match tool {
        "read" => "offset",
        "edit_lines" => "start",
        // insert_lines writes *after* `line`, so the new text starts on the
        // next one, and 0 (insert at the top) is valid.
        "insert_lines" => {
            return raw_input
                .get("line")
                .and_then(as_number)
                .and_then(|line| line.checked_add(1));
        }
        _ => return None,
    };
    raw_input.get(key).and_then(as_line)
}

fn as_line(v: &serde_json::Value) -> Option<u32> {
    as_number(v).filter(|&l| l >= 1)
}

/// raw_input is pre-validation, so models sometimes send numbers as strings.
fn as_number(v: &serde_json::Value) -> Option<u32> {
    let n = v
        .as_u64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))?;
    u32::try_from(n).ok()
}

/// A finished call's location comes from what it wrote. File tools already
/// reported that path at start, sometimes with a line, and an update replaces
/// locations instead of merging them, so re-reporting would drop the line the
/// client is following. Paths are already absolute (the plugins abspath them),
/// so resolve_path only guards against a relative slip.
fn done_locations(
    call: &HostToolCall,
    failed: bool,
    cwd: &Path,
    home: Option<&Path>,
) -> Vec<ToolCallLocation> {
    written_path(call, failed, cwd, home)
        .map(ToolCallLocation::new)
        .into_iter()
        .collect()
}

/// What a finished call other than a file tool wrote.
fn written_path(
    call: &HostToolCall,
    failed: bool,
    cwd: &Path,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if failed || FILE_TOOLS.contains(&call.tool.as_str()) {
        return None;
    }
    call.written_path
        .as_deref()
        .and_then(Path::to_str)
        .and_then(|path| resolve_path(path, cwd, home))
}

/// An empty old text reads as a file the call created.
fn file_change(content: Option<&ToolContent>) -> Option<FileChange<'_>> {
    let Some(ToolContent::Diff {
        path,
        old_text,
        new_text,
        ..
    }) = content
    else {
        return None;
    };
    Some(FileChange {
        path,
        old_text: old_text.as_deref().filter(|old| !old.is_empty()),
        new_text,
    })
}

/// The output as the model read it. A client that reads no maki extension
/// has no other place for the instruction files.
fn output_text(output: &ToolOutput) -> Cow<'_, str> {
    if output.instructions.is_empty() {
        return Cow::Borrowed(&output.text);
    }
    let mut text = output.text.clone();
    for file in &output.instructions {
        append_instruction_file(&mut text, &file.path.to_string_lossy(), &file.content);
    }
    Cow::Owned(text)
}

/// An image's base64 and its mime type.
type Picture<'a> = (&'a str, &'static str);

/// What a message commits of one call.
struct CallResult<'a> {
    id: &'a str,
    text: &'a str,
    is_error: bool,
    images: Vec<Picture<'a>>,
}

/// The results in `message`, each with the images its call returned, and the
/// images left over. A link to a call whose result is not in the message is no
/// link.
fn call_results(message: &Message) -> (Vec<CallResult<'_>>, Vec<Picture<'_>>) {
    let mut results: Vec<CallResult<'_>> = message
        .content
        .iter()
        .filter_map(|block| match block {
            MsgBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } => Some(CallResult {
                id: tool_use_id,
                text: content,
                is_error: *is_error,
                images: Vec::new(),
            }),
            _ => None,
        })
        .collect();
    let mut attached = Vec::new();
    for block in &message.content {
        if let MsgBlock::Image {
            source,
            tool_use_id,
        } = block
        {
            results
                .iter_mut()
                .find(|result| tool_use_id.as_deref() == Some(result.id))
                .map_or(&mut attached, |result| &mut result.images)
                .push((source.data.as_ref(), source.media_type.mime()));
        }
    }
    (results, attached)
}

/// The images on the call itself: an image output's own, or those a moved
/// call ended with.
fn carried_images(call: &HostToolCall) -> impl Iterator<Item = Picture<'_>> {
    let output = call.output.as_deref();
    let content = output.and_then(|output| match &output.content {
        Some(ToolContent::Image { image }) => Some(image),
        _ => None,
    });
    content
        .into_iter()
        .chain(output.into_iter().flat_map(|output| &output.images))
        .map(|image| {
            let media_type = match image.media_type {
                PromptMediaType::Png => ImageMediaType::Png,
                PromptMediaType::Jpeg => ImageMediaType::Jpeg,
                PromptMediaType::Gif => ImageMediaType::Gif,
                PromptMediaType::Webp => ImageMediaType::Webp,
            };
            (image.data.as_str(), media_type.mime())
        })
}

fn image_block((data, mime): Picture<'_>) -> ContentBlock {
    ContentBlock::Image(ImageContent::new(data, mime))
}

/// Images beside a text output reach the host with the message that commits
/// the result, after the call's end was told. An update replaces the content,
/// so the output goes along with them. A call that carries its images showed
/// them already, and a moved one that ended is past this result.
pub fn committed_images(message: &Message, thread: &ThreadView) -> Vec<SessionUpdate> {
    let (results, _) = call_results(message);
    results
        .into_iter()
        .filter(|result| !result.images.is_empty())
        .filter(|result| {
            let state = thread.calls.get(&HostToolCallId(result.id.to_owned()));
            state.is_some_and(|CallState { call, .. }| {
                call.ended_at.is_none() && carried_images(call).next().is_none()
            })
        })
        .map(tool_result)
        .collect()
}

/// The ends of the moved calls, of which the transcript has only the receipts.
/// A client has no card for a call the transcript no longer names.
pub fn moved_ends(thread: &ThreadView, cwd: &Path, home: Option<&Path>) -> Vec<SessionUpdate> {
    let named = |id: &str| {
        let mut transcript = thread.transcript.iter();
        transcript.any(|told| told.message.tool_uses().any(|(used, ..)| used == id))
    };
    thread
        .calls
        .values()
        .map(|state| &state.call)
        .filter(|call| call.ended_at.is_some() && named(&call.id.0))
        .map(|call| tool_done(call, cwd, home))
        .collect()
}

/// A diff for a file change, else the text fenced, and then the images.
fn done_content<'a>(
    change: Option<FileChange<'_>>,
    text: &str,
    images: impl IntoIterator<Item = Picture<'a>>,
) -> Vec<ToolCallContent> {
    let shown = match change {
        Some(change) => {
            let diff = Diff::new(change.path, change.new_text)
                .old_text(change.old_text.map(str::to_owned));
            Some(ToolCallContent::Diff(diff))
        }
        None => (!text.is_empty()).then(|| ToolCallContent::from(fenced(text))),
    };
    let images = images.into_iter().map(image_block);
    shown
        .into_iter()
        .chain(images.map(ToolCallContent::from))
        .collect()
}

fn tool_done(call: &HostToolCall, cwd: &Path, home: Option<&Path>) -> SessionUpdate {
    let failed = !matches!(call.status, ToolStatus::Done);
    let status = if failed {
        ToolCallStatus::Failed
    } else {
        ToolCallStatus::Completed
    };
    let output = call.output.as_deref();
    let text = output.map(output_text).unwrap_or_default();
    let change = file_change(output.and_then(|output| output.content.as_ref()));
    let content = done_content(change, &text, carried_images(call));

    let mut fields = ToolCallUpdateFields::new().status(status).content(content);
    if !text.is_empty() {
        fields = fields.raw_output(Value::String(text.into_owned()));
    }

    let locations = done_locations(call, failed, cwd, home);
    if !locations.is_empty() {
        fields = fields.locations(locations);
    }

    SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        ToolCallId::from(call.id.0.clone()),
        fields,
    ))
}

pub fn stop_reason(reason: &DoneReason) -> StopReason {
    match reason {
        DoneReason::EndTurn => StopReason::EndTurn,
        DoneReason::MaxTokens => StopReason::MaxTokens,
        DoneReason::MaxTurns => StopReason::MaxTurnRequests,
        // ACP has no budget stop. Like a turn cap, a limit the caller set ran out.
        DoneReason::MaxBudget => StopReason::MaxTurnRequests,
        DoneReason::Cancelled => StopReason::Cancelled,
        // ACP has no stop reason for housekeeping like `/compact`.
        DoneReason::Compact => StopReason::EndTurn,
        // The prompt never reached the model and stays out of the next one,
        // which is what ACP means by a refusal.
        DoneReason::Dropped => StopReason::Refusal,
    }
}

/// Per ACP "Session Usage Updates": the current context gauge plus the
/// session's cumulative cost, which the host's totals already are.
pub fn usage_update(
    turn: &TokenUsage,
    context_size: Option<u32>,
    context_window: u32,
    cost: Option<f64>,
) -> SessionUpdate {
    let used = context_size.map_or_else(|| context_tokens(turn), u64::from);
    SessionUpdate::UsageUpdate(
        UsageUpdate::new(used, u64::from(context_window))
            .cost(cost.map(|cost| Cost::new(cost, CURRENCY))),
    )
}

fn context_tokens(usage: &TokenUsage) -> u64 {
    usage
        .input
        .saturating_add(usage.cache_read)
        .saturating_add(usage.cache_creation)
        .saturating_add(usage.output)
}

/// A replayed card is named by its observation's place in history, which
/// a live card's random id can never take.
pub fn replay_history(messages: &[Message], cwd: &Path, home: Option<&Path>) -> Vec<SessionUpdate> {
    let mut updates = Vec::new();
    for item in display_order(messages) {
        match item {
            DisplayItem::ObservationLine { index, text } => {
                updates.push(notice(&index.to_string(), text));
            }
            DisplayItem::Message(msg) => match msg.role {
                MsgRole::User => replay_user(msg, &mut updates),
                MsgRole::Assistant => replay_assistant(msg, &mut updates, cwd, home),
            },
        }
    }
    updates
}

fn replay_user(msg: &Message, updates: &mut Vec<SessionUpdate>) {
    if msg.is_from_host() {
        return;
    }
    if let Some(text) = msg.user_text() {
        updates.push(SessionUpdate::UserMessageChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new(text.to_string())),
        )));
    }
    let (results, attached) = call_results(msg);
    updates.extend(results.into_iter().map(tool_result));
    updates.extend(
        attached
            .into_iter()
            .map(|image| SessionUpdate::UserMessageChunk(ContentChunk::new(image_block(image)))),
    );
}

fn replay_assistant(
    msg: &Message,
    updates: &mut Vec<SessionUpdate>,
    cwd: &Path,
    home: Option<&Path>,
) {
    for block in &msg.content {
        match block {
            MsgBlock::Text { text } => updates.push(text_delta(as_streamed(text))),
            MsgBlock::Thinking {
                thinking,
                progress_update: true,
                ..
            } => updates.push(text_delta(thinking)),
            MsgBlock::Thinking { thinking, .. } => updates.push(thinking_delta(thinking)),
            MsgBlock::ToolUse {
                id, name, input, ..
            } => {
                updates.push(replay_tool_call(id, name, input, cwd, home));
            }
            _ => {}
        }
    }
}

/// The reply as the user saw it stream. The note telling the model its reply
/// was cut short stays in history for the model and out of the replay.
fn as_streamed(text: &str) -> &str {
    CUTTERS
        .into_iter()
        .find_map(|cutter| {
            text.strip_suffix(cutter.cut_reply_note())?
                .strip_suffix(CUT_NOTE_SEPARATOR)
        })
        .unwrap_or(text)
}

fn replay_tool_call(
    id: &str,
    name: &str,
    input: &serde_json::Value,
    cwd: &Path,
    home: Option<&Path>,
) -> SessionUpdate {
    let call = ToolCall::new(ToolCallId::from(id.to_string()), name.to_string())
        .kind(tool_kind(name))
        .status(ToolCallStatus::Pending)
        .raw_input(input.clone())
        .locations(tool_locations(name, Some(input), cwd, home));
    SessionUpdate::ToolCall(call)
}

/// A call's end as the message that commits its result tells it.
fn tool_result(result: CallResult<'_>) -> SessionUpdate {
    let status = if result.is_error {
        ToolCallStatus::Failed
    } else {
        ToolCallStatus::Completed
    };
    let mut fields = ToolCallUpdateFields::new().status(status);
    let content = done_content(None, result.text, result.images);
    if !content.is_empty() {
        fields = fields.content(content);
    }
    SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        ToolCallId::from(result.id.to_owned()),
        fields,
    ))
}

/// Permissions always, forms when the client renders them. The rest of the
/// kinds v1 has no way to put.
pub fn subscriber(capabilities: &ClientCapabilities, info: Option<&Implementation>) -> Subscriber {
    let asks = AskKinds {
        permission: true,
        question: elicitation::supports_form(capabilities),
        ..AskKinds::default()
    };
    let (name, version) = info.map_or((UNNAMED_CLIENT, ""), |info| {
        (info.name.as_str(), info.version.as_str())
    });
    Subscriber {
        asks,
        client: ClientInfo {
            name: name.to_owned(),
            version: version.to_owned(),
            kind: ClientKind::Acp,
        },
    }
}

/// The prompt's text as typed, a leading slash command included, which the
/// host expands: every text, resource and link block in order, one per line.
pub fn prompt_input(blocks: &[ContentBlock]) -> PromptInput {
    let mut text = String::new();
    let mut images = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text(TextContent { text: part, .. }) => append(&mut text, part),
            ContentBlock::Image(ImageContent {
                data, mime_type, ..
            }) => images.push(Image {
                media_type: image_media_type(mime_type),
                data: data.clone(),
            }),
            ContentBlock::Resource(res) => {
                if let EmbeddedResourceResource::TextResourceContents(trc) = &res.resource {
                    append(&mut text, &format!("--- {} ---\n{}", trc.uri, trc.text));
                }
            }
            ContentBlock::ResourceLink(rl) => append(&mut text, &format!("[Resource: {}]", rl.uri)),
            _ => {}
        }
    }
    PromptInput { text, images }
}

fn append(text: &mut String, part: &str) {
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(part);
}

fn image_media_type(mime: &str) -> PromptMediaType {
    match mime {
        "image/png" => PromptMediaType::Png,
        "image/gif" => PromptMediaType::Gif,
        "image/webp" => PromptMediaType::Webp,
        _ => PromptMediaType::Jpeg,
    }
}

/// The servers the client brings on `session/new` and `session/load`, as
/// plain data. The host refuses one of a transport it cannot speak.
pub fn mcp_servers(servers: &[McpServer]) -> Vec<McpServerConfig> {
    servers
        .iter()
        .map(|server| match server {
            McpServer::Http(http) => McpServerConfig::Http {
                name: http.name.clone(),
                url: http.url.clone(),
                headers: headers(&http.headers),
            },
            McpServer::Stdio(stdio) => McpServerConfig::Stdio {
                name: stdio.name.clone(),
                command: stdio.command.clone(),
                args: stdio.args.clone(),
                env: stdio.env.iter().map(env_variable).collect(),
            },
            other => unspoken(other),
        })
        .collect()
}

/// `sse`, and what a later schema adds, which this build knows only as JSON.
fn unspoken(server: &McpServer) -> McpServerConfig {
    let raw = serde_json::to_value(server).unwrap_or_default();
    let field = |key| raw.get(key).and_then(Value::as_str).unwrap_or_default();
    McpServerConfig::Unspoken {
        name: field(NAME_FIELD).to_owned(),
        transport: field(TYPE_FIELD).to_owned(),
    }
}

/// Since schema 1.22, a server whose fields don't fit its `type` is refused,
/// where older schemas read it as stdio. Such an entry loses its `type`
/// here, so it still opens as the stdio server it was before.
pub fn lenient_mcp_servers(mut params: Value) -> Value {
    let Some(servers) = params
        .get_mut(MCP_SERVERS_FIELD)
        .and_then(Value::as_array_mut)
    else {
        return params;
    };
    for server in servers {
        if McpServer::deserialize(&*server).is_ok() {
            continue;
        }
        let Some(entry) = server.as_object() else {
            continue;
        };
        let mut untyped = entry.clone();
        untyped.remove(TYPE_FIELD);
        let untyped = Value::Object(untyped);
        if McpServer::deserialize(&untyped).is_ok() {
            *server = untyped;
        }
    }
    params
}

fn headers(headers: &[HttpHeader]) -> Vec<NameValue> {
    headers
        .iter()
        .map(|header| NameValue {
            name: header.name.clone(),
            value: header.value.clone(),
        })
        .collect()
}

fn env_variable(variable: &EnvVariable) -> NameValue {
    NameValue {
        name: variable.name.clone(),
        value: variable.value.clone(),
    }
}

pub fn listed(summary: SessionSummary) -> ListedSession {
    ListedSession::new(summary.id.0, summary.cwd)
        .title(summary.title)
        .updated_at(summary.updated_at.and_then(iso_from_epoch_ms))
}

/// ACP requires an ISO 8601 string. The store writes 0 when a transcript's
/// tail meta could not be read, meaning "unknown", which must not be
/// rendered as 1970-01-01.
fn iso_from_epoch_ms(ms: u64) -> Option<String> {
    if ms == 0 {
        return None;
    }
    let ms = i64::try_from(ms).ok()?;
    jiff::Timestamp::from_millisecond(ms)
        .ok()
        .map(|t| t.to_string())
}

#[cfg(test)]
mod tests {
    use std::fs as std_fs;
    use std::path::PathBuf;
    use std::sync::Arc;

    use agent_client_protocol_schema::v1::NewSessionRequest;
    use maki_protocol::{
        CommittedMessage, InstructionFile, MessageId, ProjectAnswers, Seq, Sequenced, SessionEvent,
        SessionView,
    };
    use maki_providers::ImageSource;
    use serde_json::json;
    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;

    const CWD: &str = "/home/user/project";
    const HOME: &str = "/home/user";
    const EDIT_TOOL: &str = "edit";
    const CALL_ID: &str = "t-1";
    const MOVED_AT: u64 = 1_765_000_000_000;
    const PERMISSION_ID: &str = "tu-perm";
    const PERMISSION_TITLE: &str = "write: src/main.rs";
    const REL_PATH: &str = "src/main.rs";
    const ABS_PATH: &str = "/home/user/project/src/main.rs";
    const STREAMED: &str = "Thinking it over";
    const OLD_TEXT: &str = "fn main() {}\n";
    const NEW_TEXT: &str = "fn main() { run() }\n";
    const APPENDED_TEXT: &str = "fn main() {}\nfn main() { run() }\n";
    const CONTEXT_WINDOW: u32 = 200_000;
    const MCP_NAME: &str = "docs";
    const MCP_COMMAND: &str = "/bin/docs-mcp";
    const MCP_URL: &str = "https://docs.example.com/mcp";
    const MONITOR_NOTE: &str = "[monitor] build failed";
    const NOTICE_LINE: &str = "Background agent finished: find auth";
    const PROMPT: &str = "what changed";
    const REPLY: &str = "the build is green";
    const READ_TOOL: &str = "read";
    const INSTRUCTIONS_PATH: &str = "docs/AGENTS.md";
    const INSTRUCTIONS_TEXT: &str = "be brief";
    const REPLY_WITH_INSTRUCTIONS: &str =
        "the build is green\n\n---\nInstructions from: docs/AGENTS.md\nbe brief";
    const IMAGE_TOOL: &str = "view_image";
    const IMAGE_DATA: &str = "aGVsbG8=";
    const OTHER_CALL: &str = "t-gone";
    const MESSAGE: &str = "m-1";
    const CONTEXT_UPDATE_TEXT: &str = "<context-update>date: tomorrow</context-update>";

    #[test_case("1: mod render\n2: mod segment", "```\n1: mod render\n2: mod segment\n```" ; "plain_text_gets_default_fence")]
    #[test_case("has ```rust\ncode\n``` inside", "````\nhas ```rust\ncode\n``` inside\n````" ; "fence_longer_than_inner_backticks")]
    fn fenced_wraps_in_code_block(input: &str, expected: &str) {
        assert_eq!(fenced(input), expected);
    }

    /// The pairs whose names disagree. ACP clients read these to tell "the
    /// model stopped" from "the agent ran out of turns" or "the prompt never
    /// ran".
    #[test_case(DoneReason::MaxTurns, StopReason::MaxTurnRequests ; "max_turns_maps_to_max_turn_requests")]
    #[test_case(DoneReason::MaxBudget, StopReason::MaxTurnRequests ; "max_budget_maps_to_max_turn_requests")]
    #[test_case(DoneReason::Dropped, StopReason::Refusal ; "dropped_maps_to_refusal")]
    fn stop_reason_renames(reason: DoneReason, expected: StopReason) {
        assert_eq!(stop_reason(&reason), expected);
    }

    fn assistant(content: Vec<MsgBlock>) -> Message {
        Message {
            role: MsgRole::Assistant,
            content,
            display_text: None,
            ..Default::default()
        }
    }

    fn updates_json(messages: &[Message]) -> Vec<serde_json::Value> {
        replay_history(messages, Path::new(CWD), Some(Path::new(HOME)))
            .iter()
            .map(|u| serde_json::to_value(u).unwrap())
            .collect()
    }

    #[test_case(false, "agent_thought_chunk" ; "reasoning")]
    #[test_case(true, "agent_message_chunk" ; "progress_update")]
    fn replay_thinking_by_kind(progress_update: bool, expected: &str) {
        let messages = vec![assistant(vec![MsgBlock::Thinking {
            thinking: "hmm".into(),
            signature: None,
            reasoning_id: None,
            progress_update,
        }])];
        let json = updates_json(&messages);
        assert_eq!(json.len(), 1);
        assert_eq!(json[0]["sessionUpdate"], expected);
        assert_eq!(json[0]["content"]["text"], "hmm");
    }

    /// The user watched the text stream and never saw the note history keeps
    /// for the model.
    #[test_case(Cutter::User ; "user")]
    #[test_case(Cutter::Parent ; "parent")]
    fn replay_shows_a_cut_reply_as_it_streamed(cutter: Cutter) {
        let text = format!("{STREAMED}{CUT_NOTE_SEPARATOR}{}", cutter.cut_reply_note());
        let json = updates_json(&[assistant(vec![MsgBlock::Text { text }])]);
        assert_eq!(json, [serde_json::to_value(text_delta(STREAMED)).unwrap()]);
    }

    #[test]
    fn replay_full_conversation_in_order() {
        let messages = vec![
            Message::user("hello".into()),
            assistant(vec![
                MsgBlock::Thinking {
                    thinking: "hmm".into(),
                    signature: None,
                    reasoning_id: None,
                    progress_update: false,
                },
                MsgBlock::Text {
                    text: "let me check".into(),
                },
                MsgBlock::tool_use("tu-1", "bash", serde_json::json!({"command": "ls"})),
            ]),
            Message {
                role: MsgRole::User,
                content: vec![MsgBlock::tool_result("tu-1", "file.rs", false)],
                display_text: None,
                ..Default::default()
            },
            assistant(vec![MsgBlock::Text {
                text: "done".into(),
            }]),
        ];

        insta::with_settings!({sort_maps => true}, {
            insta::assert_json_snapshot!(updates_json(&messages));
        });
    }

    #[test]
    fn replay_prefers_display_text_over_model_text() {
        let msg = Message::user_display("expanded with context".into(), "what user typed".into());
        let json = updates_json(&[msg]);
        assert_eq!(json.len(), 1);
        assert_eq!(json[0]["content"]["text"], "what user typed");
    }

    fn observation_with(line: Option<&str>) -> Message {
        let mut observation = Message::observation(MONITOR_NOTE.into());
        observation.display_text = line.map(str::to_owned);
        observation
    }

    /// A restored result line replays as the same finished card the client
    /// saw live, named by its observation's place in history, and the body
    /// the model read never reaches the client. Where it goes is
    /// `display_order`'s call.
    #[test]
    fn replay_shows_an_observation_line_as_a_finished_card() {
        let messages = [
            observation_with(Some(NOTICE_LINE)),
            Message::user(PROMPT.into()),
            assistant(vec![MsgBlock::Text { text: REPLY.into() }]),
        ];

        let json = updates_json(&messages);

        assert_eq!(json.len(), 3);
        assert_eq!(json[0]["sessionUpdate"], "user_message_chunk");
        assert_eq!(json[1]["sessionUpdate"], "tool_call");
        assert_eq!(json[1]["toolCallId"], format!("{NOTICE_ID_PREFIX}0"));
        assert_eq!(json[1]["title"], NOTICE_LINE);
        assert_eq!(json[1]["status"], "completed");
        assert_eq!(json[2], serde_json::to_value(text_delta(REPLY)).unwrap());
        assert!(!serde_json::to_string(&json).unwrap().contains(MONITOR_NOTE));
    }

    #[test_case(None ; "absent")]
    #[test_case(Some("") ; "blank")]
    fn replay_hides_an_observation_without_a_line(line: Option<&str>) {
        assert!(updates_json(&[observation_with(line)]).is_empty());
    }

    #[test]
    fn replay_hides_synthetic_messages() {
        assert!(updates_json(&[Message::synthetic("injected".into())]).is_empty());
    }

    #[test_case(Message::observation(MONITOR_NOTE.into()) ; "observation")]
    #[test_case(Message::context_update(CONTEXT_UPDATE_TEXT.into(), Default::default()) ; "context_update")]
    fn replay_never_speaks_host_text_as_the_user(msg: Message) {
        assert!(updates_json(&[msg]).is_empty());
    }

    #[test]
    fn replay_failed_tool_result_maps_to_failed_status() {
        let msg = Message {
            role: MsgRole::User,
            content: vec![MsgBlock::tool_result("tu-err", "boom", true)],
            display_text: None,
            ..Default::default()
        };
        let json = updates_json(&[msg]);
        assert_eq!(json[0]["sessionUpdate"], "tool_call_update");
        assert_eq!(json[0]["status"], "failed");
    }

    #[test]
    fn replay_user_image_keeps_mime_type() {
        let msg = Message::user_with_images(
            String::new(),
            vec![ImageSource::new(ImageMediaType::Png, Arc::from("b64data"))],
        );
        let json = updates_json(&[msg]);
        assert_eq!(json.len(), 1);
        assert_eq!(json[0]["sessionUpdate"], "user_message_chunk");
        assert_eq!(json[0]["content"]["type"], "image");
        assert_eq!(json[0]["content"]["mimeType"], "image/png");
        assert_eq!(json[0]["content"]["data"], "b64data");
    }

    fn pixels() -> ImageSource {
        ImageSource::new(ImageMediaType::Png, Arc::from(IMAGE_DATA))
    }

    /// The result of [`CALL_ID`], with an image linked to `linked`.
    fn result_with_image(linked: Option<&str>) -> Message {
        Message {
            role: MsgRole::User,
            content: vec![
                MsgBlock::tool_result(CALL_ID, REPLY, false),
                MsgBlock::Image {
                    source: pixels(),
                    tool_use_id: linked.map(str::to_owned),
                },
            ],
            ..Default::default()
        }
    }

    fn images_shown(update: &Value) -> usize {
        update["content"].as_array().map_or(0, |content| {
            content
                .iter()
                .filter(|item| item["content"]["type"] == "image")
                .count()
        })
    }

    #[test_case(Some(CALL_ID), &["tool_call_update"], 1 ; "linked")]
    #[test_case(None, &["tool_call_update", "user_message_chunk"], 0 ; "stored_before_the_link")]
    #[test_case(Some(OTHER_CALL), &["tool_call_update", "user_message_chunk"], 0 ; "its_result_is_gone")]
    fn replay_shows_a_tools_image_under_its_call(
        linked: Option<&str>,
        kinds: &[&str],
        under_the_call: usize,
    ) {
        let json = updates_json(&[result_with_image(linked)]);
        let told: Vec<&str> = json
            .iter()
            .filter_map(|update| update["sessionUpdate"].as_str())
            .collect();
        assert_eq!(told, kinds);
        assert_eq!(images_shown(&json[0]), under_the_call);
        assert_eq!(json[0]["content"][0]["content"]["text"], fenced(REPLY));
    }

    fn thread(events: Vec<SessionEvent>) -> ThreadView {
        let mut view = SessionView::default();
        for event in events {
            view.apply(&Sequenced {
                seq: Seq(0),
                origin: None,
                by: None,
                event,
            });
        }
        view.root
    }

    fn committed(message: Message) -> SessionEvent {
        SessionEvent::MessageCommitted(CommittedMessage {
            id: MessageId(MESSAGE.into()),
            message,
        })
    }

    /// The images a call carries show as it ends. The others only come with
    /// the message that commits its result, and the output stays beside them.
    #[test_case(None, Vec::new(), 0, 1 ; "beside_its_text")]
    #[test_case(Some(ToolContent::Image { image: Image::from(&pixels()) }), Vec::new(), 1, 0 ; "an_image_output")]
    #[test_case(None, vec![Image::from(&pixels())], 1, 0 ; "a_moved_calls_final_result")]
    fn a_calls_images_are_told_once(
        content: Option<ToolContent>,
        images: Vec<Image>,
        at_its_end: usize,
        with_its_result: usize,
    ) {
        let mut done = done_call(IMAGE_TOOL, REPLY, false, None);
        done.output = Some(Arc::new(ToolOutput {
            text: REPLY.into(),
            content,
            instructions: Vec::new(),
            images,
        }));
        let ended = update_json(&done, Some(&ToolStatus::Running)).unwrap();
        assert_eq!(images_shown(&ended), at_its_end);

        let message = result_with_image(Some(CALL_ID));
        let thread = thread(vec![
            SessionEvent::ToolCall { call: done },
            committed(message.clone()),
        ]);
        let told: Vec<Value> = committed_images(&message, &thread)
            .iter()
            .map(|update| serde_json::to_value(update).unwrap())
            .collect();

        assert_eq!(told.len(), with_its_result);
        for update in &told {
            assert_eq!(images_shown(update), 1);
            assert_eq!(update["content"][0]["content"]["text"], fenced(REPLY));
        }
    }

    #[test_case(CALL_ID, &[1] ; "with_its_images")]
    #[test_case(OTHER_CALL, &[] ; "unless_its_card_is_gone")]
    fn a_load_tells_how_a_moved_call_ended(named: &str, images: &[usize]) {
        let mut ended = done_call(IMAGE_TOOL, REPLY, false, None);
        ended.ended_at = Some(MOVED_AT);
        let output = Arc::make_mut(ended.output.as_mut().unwrap());
        output.images = vec![Image::from(&pixels())];
        let calling = assistant(vec![MsgBlock::tool_use(named, IMAGE_TOOL, json!({}))]);
        let thread = thread(vec![
            committed(calling),
            SessionEvent::ToolCall { call: ended },
        ]);

        let told: Vec<usize> = moved_ends(&thread, Path::new(CWD), None)
            .iter()
            .map(|update| images_shown(&serde_json::to_value(update).unwrap()))
            .collect();

        assert_eq!(told, images);
    }

    #[test_case("read", ToolKind::Read ; "read")]
    #[test_case("edit", ToolKind::Edit ; "edit")]
    #[test_case("delete", ToolKind::Delete ; "delete")]
    #[test_case("move", ToolKind::Move ; "move_kind")]
    #[test_case("search", ToolKind::Search ; "search")]
    #[test_case("execute", ToolKind::Execute ; "execute")]
    #[test_case("think", ToolKind::Think ; "think")]
    #[test_case("fetch", ToolKind::Fetch ; "fetch")]
    #[test_case("switch_mode", ToolKind::SwitchMode ; "switch_mode")]
    #[test_case("other", ToolKind::Other ; "other")]
    #[test_case("bogus", ToolKind::Other ; "unknown_maps_to_other")]
    fn parse_tool_kind_maps_wire_strings(input: &str, expected: ToolKind) {
        assert_eq!(parse_tool_kind(input), expected);
    }

    #[test_case("nonexistent_plugin_tool", ToolKind::Other ; "unknown_tool_is_other")]
    fn tool_kind_from_registry(name: &str, expected: ToolKind) {
        assert_eq!(tool_kind(name), expected);
    }

    fn call(tool: &str, status: ToolStatus, raw_input: Option<Value>) -> HostToolCall {
        HostToolCall {
            id: HostToolCallId(CALL_ID.into()),
            tool: tool.into(),
            status,
            summary: None,
            raw_input,
            annotation: None,
            allowed_by: None,
            written_path: None,
            backgrounded: false,
            parts: Vec::new(),
            output: None,
            header: None,
            duration_ms: None,
            moved_at: None,
            ended_at: None,
        }
    }

    fn update_json(call: &HostToolCall, before: Option<&ToolStatus>) -> Option<Value> {
        let before = before.map(|status| HostToolCall {
            status: status.clone(),
            ..call.clone()
        });
        update_after(call, before.as_ref())
    }

    fn update_after(call: &HostToolCall, before: Option<&HostToolCall>) -> Option<Value> {
        tool_call(call, before, Path::new(CWD), Some(Path::new(HOME)))
            .map(|update| serde_json::to_value(update).unwrap())
    }

    /// A client hears a moved call end a second time, with its result, and
    /// nothing of what the call still says after that.
    #[test_case(ToolStatus::Done, "completed" ; "finished")]
    #[test_case(ToolStatus::Error, "failed" ; "failed")]
    #[test_case(ToolStatus::Cancelled, "failed" ; "cancelled")]
    fn a_moved_calls_end_updates_the_call(status: ToolStatus, told: &str) {
        let receipt = HostToolCall {
            backgrounded: true,
            moved_at: Some(MOVED_AT),
            ..call("bash", ToolStatus::Done, None)
        };
        let ended = HostToolCall {
            status,
            backgrounded: false,
            ended_at: Some(MOVED_AT),
            ..receipt.clone()
        };

        let update = update_after(&ended, Some(&receipt)).unwrap();

        assert_eq!(update["status"], told);
        assert_eq!(update_after(&receipt, Some(&receipt)), None);
        assert_eq!(update_after(&ended, Some(&ended)), None);
    }

    fn start_locations(tool: &str, raw_input: Option<Value>) -> Option<Value> {
        let started = call(tool, ToolStatus::Running, raw_input);
        update_json(&started, Some(&ToolStatus::Pending))?
            .get("locations")
            .cloned()
    }

    #[test_case("read", Some(json!({"path": "/a/b.rs", "offset": 42, "limit": 5})), Some(json!([{"path": "/a/b.rs", "line": 41}])) ; "read_absolute_with_offset")]
    #[test_case("read", Some(json!({"path": "/a/b.rs", "offset": 1, "limit": 5})), Some(json!([{"path": "/a/b.rs", "line": 0}])) ; "offset_one_reports_line_zero")]
    #[test_case("read", Some(json!({"path": "src/lib.rs", "offset": 1, "limit": 0})), Some(json!([{"path": "/home/user/project/src/lib.rs", "line": 0}])) ; "read_relative_resolved_against_cwd")]
    #[test_case("read", Some(json!({"path": "~/notes.md", "offset": 1, "limit": 0})), Some(json!([{"path": "/home/user/notes.md", "line": 0}])) ; "read_tilde_expanded")]
    #[test_case("read", Some(json!({"path": "~", "offset": 1, "limit": 0})), Some(json!([{"path": "/home/user", "line": 0}])) ; "read_bare_tilde_expands_to_home")]
    #[test_case("read", Some(json!({"path": "~other/x", "offset": 1, "limit": 0})), None ; "read_tilde_user_prefix_unresolvable")]
    #[test_case("read", Some(json!({"file_path": "/a/b.rs", "offset": 7, "limit": 5})), Some(json!([{"path": "/a/b.rs", "line": 6}])) ; "read_file_path_alias")]
    #[test_case("read", Some(json!({"path": "/a/b.rs", "offset": "42", "limit": 5})), Some(json!([{"path": "/a/b.rs", "line": 41}])) ; "read_string_offset_coerced")]
    #[test_case("write", Some(json!({"path": "/a/b.rs", "content": "x"})), Some(json!([{"path": "/a/b.rs"}])) ; "write_no_line")]
    #[test_case("edit", Some(json!({"path": "c.rs", "old_string": "a", "new_string": "b"})), Some(json!([{"path": "/home/user/project/c.rs"}])) ; "edit_relative_no_line")]
    #[test_case("multiedit", Some(json!({"path": "c.rs", "edits": []})), Some(json!([{"path": "/home/user/project/c.rs"}])) ; "multiedit_relative_no_line")]
    #[test_case("edit_lines", Some(json!({"path": "/a", "start": 3, "end": 9, "new_string": "n"})), Some(json!([{"path": "/a", "line": 2}])) ; "edit_lines_start_becomes_line")]
    #[test_case("insert_lines", Some(json!({"path": "/a", "line": 5, "new_string": "n"})), Some(json!([{"path": "/a", "line": 5}])) ; "insert_lines_reports_the_inserted_row")]
    #[test_case("insert_lines", Some(json!({"path": "/a", "line": 0, "new_string": "n"})), Some(json!([{"path": "/a", "line": 0}])) ; "insert_lines_at_top")]
    #[test_case("index", Some(json!({"path": "/a/b.rs"})), Some(json!([{"path": "/a/b.rs"}])) ; "index_file_path")]
    #[test_case("view_image", Some(json!({"path": "img.png"})), Some(json!([{"path": "/home/user/project/img.png"}])) ; "view_image_relative")]
    #[test_case("glob", Some(json!({"pattern": "*.rs", "path": "src"})), None ; "glob_directory_path_ignored")]
    #[test_case("grep", Some(json!({"pattern": "x", "path": "src"})), None ; "grep_directory_path_ignored")]
    #[test_case("bash", Some(json!({"command": "ls", "workdir": "/tmp"})), None ; "bash_workdir_ignored")]
    #[test_case("read", None, None ; "missing_input_no_locations")]
    #[test_case("read", Some(json!({"offset": 1, "limit": 0})), None ; "missing_path_no_locations")]
    #[test_case("read", Some(json!({"path": "", "offset": 1, "limit": 0})), None ; "empty_path_no_locations")]
    fn tool_start_locations(
        tool: &str,
        input: Option<serde_json::Value>,
        expected: Option<serde_json::Value>,
    ) {
        assert_eq!(start_locations(tool, input), expected);
    }

    fn done_call(tool: &str, text: &str, failed: bool, written: Option<&str>) -> HostToolCall {
        let status = if failed {
            ToolStatus::Error
        } else {
            ToolStatus::Done
        };
        HostToolCall {
            written_path: written.map(PathBuf::from),
            output: Some(Arc::new(ToolOutput {
                text: text.into(),
                content: None,
                instructions: Vec::new(),
                images: Vec::new(),
            })),
            ..call(tool, status, None)
        }
    }

    /// A file tool's start already reported the path, with the line the
    /// client is following. Reporting it again here would replace that line.
    #[test_case("memory", false, Some(ABS_PATH), Some(json!([{"path": ABS_PATH}])) ; "written_path_without_line")]
    #[test_case("edit_lines", false, Some(ABS_PATH), None ; "edit_lines_keeps_start_line")]
    #[test_case("insert_lines", false, Some(ABS_PATH), None ; "insert_lines_keeps_start_line")]
    #[test_case(WRITE_TOOL, false, Some(ABS_PATH), None ; "write_keeps_start_location")]
    #[test_case("memory", true, Some(ABS_PATH), None ; "failed_call_reports_nothing")]
    #[test_case("memory", false, None, None ; "nothing_written")]
    fn done_locations_follow_what_was_written(
        tool: &str,
        failed: bool,
        written: Option<&str>,
        expected: Option<Value>,
    ) {
        let done = done_call(tool, REPLY, failed, written);
        let json = update_json(&done, Some(&ToolStatus::Running)).unwrap();
        assert_eq!(json.get("locations").cloned(), expected);
    }

    #[test]
    fn a_finished_edit_is_a_diff() {
        let mut done = done_call(READ_TOOL, REPLY, false, None);
        if let Some(output) = &mut done.output {
            Arc::make_mut(output).content = Some(ToolContent::Diff {
                path: ABS_PATH.into(),
                old_text: Some(OLD_TEXT.into()),
                new_text: NEW_TEXT.into(),
                summary: REPLY.into(),
            });
        }
        let update = update_json(&done, Some(&ToolStatus::Running)).unwrap();
        assert_eq!(
            update["content"],
            json!([{"type": "diff", "path": ABS_PATH, "oldText": OLD_TEXT, "newText": NEW_TEXT}])
        );
        assert_eq!(update["rawOutput"], REPLY);
    }

    /// An ACP client knows no `instructions`, so its output reads as it did
    /// when `text` held them.
    #[test]
    fn done_output_ends_with_the_instructions_it_loaded() {
        let mut apart = done_call(READ_TOOL, REPLY, false, None);
        if let Some(output) = &mut apart.output {
            Arc::make_mut(output).instructions = vec![InstructionFile {
                path: INSTRUCTIONS_PATH.into(),
                content: INSTRUCTIONS_TEXT.into(),
            }];
        }
        let joined = done_call(READ_TOOL, REPLY_WITH_INSTRUCTIONS, false, None);
        let before = Some(&ToolStatus::Running);
        assert_eq!(update_json(&apart, before), update_json(&joined, before));
    }

    #[test]
    fn replay_tool_use_reports_locations() {
        let msg = assistant(vec![MsgBlock::tool_use(
            "tu-1",
            "read",
            json!({"path": "src/lib.rs", "offset": 10, "limit": 0}),
        )]);
        let json = updates_json(&[msg]);
        assert_eq!(json.len(), 1);
        assert_eq!(json[0]["sessionUpdate"], "tool_call");
        assert_eq!(json[0]["toolCallId"], "tu-1");
        assert_eq!(
            json[0]["locations"],
            json!([{"path": "/home/user/project/src/lib.rs", "line": 9}])
        );
    }

    #[test]
    fn replay_non_file_tool_has_no_locations() {
        let msg = assistant(vec![MsgBlock::tool_use(
            "tu-1",
            "bash",
            json!({"command": "ls"}),
        )]);
        let json = updates_json(&[msg]);
        assert!(json[0].get("locations").is_none(), "{:?}", json[0]);
    }

    fn turn() -> TokenUsage {
        TokenUsage {
            input: 1_000,
            output: 200,
            cache_creation: 0,
            cache_read: 50_000,
        }
    }

    /// With no measured context, the turn's own tokens are the best guess.
    #[test_case(Some(60_000), Some(0.125), 60_000 ; "measured_context_and_cost")]
    #[test_case(Some(60_000), None, 60_000 ; "unknown_cost_is_left_out")]
    #[test_case(None, None, 51_200 ; "turn_tokens_without_a_measure")]
    fn usage_update_reports_the_gauge_and_total_cost(
        context_size: Option<u32>,
        cost: Option<f64>,
        used: u64,
    ) {
        let json = serde_json::to_value(usage_update(&turn(), context_size, CONTEXT_WINDOW, cost))
            .unwrap();
        assert_eq!(json["sessionUpdate"], "usage_update");
        assert_eq!(json["used"], used);
        assert_eq!(json["size"], CONTEXT_WINDOW);
        match cost {
            Some(cost) => {
                assert_eq!(json["cost"]["amount"], cost);
                assert_eq!(json["cost"]["currency"], CURRENCY);
            }
            None => assert!(json.get("cost").is_none(), "{json}"),
        }
    }

    /// The client hears each step once, whatever else the call's upserts
    /// change.
    #[test_case(ToolStatus::Pending, None, Some("tool_call") ; "announced")]
    #[test_case(ToolStatus::Running, Some(ToolStatus::Pending), Some("tool_call_update") ; "started")]
    #[test_case(ToolStatus::Running, Some(ToolStatus::Running), None ; "parts_of_a_running_call")]
    #[test_case(ToolStatus::Done, Some(ToolStatus::Running), Some("tool_call_update") ; "ended")]
    #[test_case(ToolStatus::Done, Some(ToolStatus::Done), None ; "a_moved_call_reporting_again")]
    #[test_case(ToolStatus::Done, Some(ToolStatus::Error), None ; "a_call_its_run_already_failed")]
    fn a_call_is_told_as_its_status_moves(
        status: ToolStatus,
        before: Option<ToolStatus>,
        expected: Option<&str>,
    ) {
        let json = update_json(&call(WRITE_TOOL, status, None), before.as_ref());
        assert_eq!(
            json.as_ref()
                .and_then(|json| json["sessionUpdate"].as_str()),
            expected
        );
    }

    async fn permission(tool: &str, raw_input: Value, cwd: &Path) -> Value {
        let ask = PermissionAsk {
            tool_call: HostToolCallId(PERMISSION_ID.into()),
            tool: tool.into(),
            raw_input,
            scopes: Vec::new(),
            reason: None,
            project_answers: ProjectAnswers::Saved,
        };
        let title = PERMISSION_TITLE.into();
        let update = permission_update(&ask, title, cwd, Some(Path::new(HOME))).await;
        serde_json::to_value(update).unwrap()
    }

    #[test_case(WRITE_TOOL, json!({"path": REL_PATH, "content": NEW_TEXT}), true ; "write_input_gets_a_diff")]
    #[test_case(EDIT_TOOL, json!({"path": REL_PATH, "old_string": "a", "new_string": "b"}), false ; "edit_input_has_no_diff")]
    #[tokio::test]
    async fn permission_update_carries_the_file(tool: &str, raw_input: Value, has_diff: bool) {
        let json = permission(tool, raw_input.clone(), Path::new(CWD)).await;
        assert_eq!(json["toolCallId"], PERMISSION_ID);
        assert_eq!(json["title"], PERMISSION_TITLE);
        assert_eq!(json["rawInput"], raw_input);
        assert_eq!(json["locations"], json!([{"path": ABS_PATH}]));
        assert_eq!(!json["content"].is_null(), has_diff, "{json}");
        // The registry is empty in unit tests, so every kind resolves to
        // "other" and presence is all there is to check.
        assert!(!json["kind"].is_null(), "{json}");
    }

    /// An append's input is only the tail, so the new text is the old one
    /// plus the tail.
    #[test_case(None, false, NEW_TEXT ; "a_new_file_has_no_old_text")]
    #[test_case(Some(OLD_TEXT), false, NEW_TEXT ; "a_write_replaces_what_is_on_disk")]
    #[test_case(Some(OLD_TEXT), true, APPENDED_TEXT ; "an_append_adds_the_tail")]
    #[tokio::test]
    async fn write_permission_diffs_against_the_file_on_disk(
        old_text: Option<&str>,
        append: bool,
        new_text: &str,
    ) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(REL_PATH);
        if let Some(old_text) = old_text {
            std_fs::create_dir_all(path.parent().unwrap()).unwrap();
            std_fs::write(&path, old_text).unwrap();
        }
        let input = json!({"path": REL_PATH, "content": NEW_TEXT, "append": append});
        let json = permission(WRITE_TOOL, input, dir.path()).await;
        let diff = &json["content"][0];
        assert_eq!(diff["type"], "diff");
        assert_eq!(diff["path"], json!(path));
        assert_eq!(diff["oldText"], json!(old_text));
        assert_eq!(diff["newText"], new_text);
    }

    /// That is never a new file. A directory stands in for a FIFO, which no
    /// test can make on Windows.
    #[test_case(|path| std_fs::create_dir(path).unwrap() ; "no_regular_file")]
    #[test_case(|path| std_fs::write(path, "x".repeat(MAX_DIFF_OLD_TEXT_BYTES as usize + 1)).unwrap() ; "an_oversized_file")]
    #[test_case(|path| std_fs::write(path, [0xff_u8]).unwrap() ; "a_file_that_is_no_text")]
    #[tokio::test]
    async fn a_file_that_cannot_be_read_whole_gets_no_diff(make: fn(&Path)) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(REL_PATH);
        std_fs::create_dir_all(path.parent().unwrap()).unwrap();
        make(&path);
        let input = json!({"path": REL_PATH, "content": NEW_TEXT});
        let json = permission(WRITE_TOOL, input, dir.path()).await;
        assert!(json["content"].is_null(), "{json}");
        assert_eq!(json["rawInput"]["content"], NEW_TEXT);
    }

    /// A call the host never saw start must not regress the dialog: it keeps
    /// the scope title it has always had.
    #[tokio::test]
    async fn permission_update_without_raw_input_is_title_only() {
        let json = permission(WRITE_TOOL, Value::Null, Path::new(CWD)).await;
        assert_eq!(json["toolCallId"], PERMISSION_ID);
        assert_eq!(json["title"], PERMISSION_TITLE);
        for field in ["kind", "locations", "rawInput", "content"] {
            assert!(json[field].is_null(), "{field} must stay unset: {json}");
        }
    }

    #[test_case(0, None ; "unknown_sentinel_is_no_timestamp")]
    #[test_case(1_700_000_000_000, Some("2023-11-14T22:13:20Z") ; "epoch_millis_to_utc")]
    #[test_case(u64::MAX, None ; "out_of_range_drops_the_timestamp")]
    fn iso_from_epoch_ms_converts(ms: u64, expected: Option<&str>) {
        assert_eq!(iso_from_epoch_ms(ms).as_deref(), expected);
    }

    #[test]
    fn client_mcp_servers_become_plain_data() {
        let servers: Vec<McpServer> = serde_json::from_value(json!([
            {
                "type": "http",
                "name": "kan.dev/mcp",
                "url": "http://127.0.0.1:41012",
                "headers": [{ "name": "Authorization", "value": "Bearer abc" }]
            },
            {
                "name": "local",
                "command": "/usr/bin/mcp",
                "args": ["--stdio"],
                "env": [{ "name": "TOKEN", "value": "t" }]
            },
            {
                "type": "sse",
                "name": "legacy",
                "url": "http://127.0.0.1:41013",
                "headers": []
            }
        ]))
        .unwrap();
        let pair = |name: &str, value: &str| NameValue {
            name: name.into(),
            value: value.into(),
        };

        assert_eq!(
            mcp_servers(&servers),
            [
                McpServerConfig::Http {
                    name: "kan.dev/mcp".into(),
                    url: "http://127.0.0.1:41012".into(),
                    headers: vec![pair("Authorization", "Bearer abc")],
                },
                McpServerConfig::Stdio {
                    name: "local".into(),
                    command: PathBuf::from("/usr/bin/mcp"),
                    args: vec!["--stdio".into()],
                    env: vec![pair("TOKEN", "t")],
                },
                McpServerConfig::Unspoken {
                    name: "legacy".into(),
                    transport: "sse".into(),
                },
            ]
        );
    }

    #[test]
    fn prompt_keeps_a_leading_command_as_typed() {
        let blocks: Vec<ContentBlock> = serde_json::from_value(json!([
            { "type": "text", "text": "/review src" },
            { "type": "resource_link", "name": "lib", "uri": "file:///src/lib.rs" },
            { "type": "image", "data": "aGk=", "mimeType": "image/png" }
        ]))
        .unwrap();

        let input = prompt_input(&blocks);

        assert_eq!(input.text, "/review src\n[Resource: file:///src/lib.rs]");
        assert_eq!(
            input.images,
            [Image {
                media_type: PromptMediaType::Png,
                data: "aGk=".into(),
            }]
        );
    }

    #[test_case(json!({ "elicitation": { "form": {} } }), true ; "form_client_answers_questions")]
    #[test_case(json!({}), false ; "other_clients_get_no_question_tool")]
    fn questions_follow_the_form_capability(capabilities: Value, form: bool) {
        let capabilities: ClientCapabilities = serde_json::from_value(capabilities).unwrap();
        let subscriber = subscriber(&capabilities, None);
        assert_eq!(subscriber.client.kind, ClientKind::Acp);
        assert!(subscriber.asks.permission);
        assert_eq!(subscriber.asks.question, form);
    }

    #[test_case(json!({"type": "http", "name": MCP_NAME, "command": MCP_COMMAND, "args": [], "env": []}), true ; "unreadable_http_opens_as_stdio")]
    #[test_case(json!({"type": "sse", "name": MCP_NAME, "command": MCP_COMMAND, "args": [], "env": []}), true ; "unreadable_sse_opens_as_stdio")]
    #[test_case(json!({"type": "http", "name": MCP_NAME, "url": MCP_URL, "headers": []}), false ; "http_stays_http")]
    fn an_mcp_server_older_schemas_read_still_opens(server: Value, stdio: bool) {
        let params = lenient_mcp_servers(json!({"cwd": CWD, "mcpServers": [server]}));
        let request: NewSessionRequest = serde_json::from_value(params).unwrap();
        let servers = mcp_servers(&request.mcp_servers);
        assert_eq!(servers.len(), 1);
        assert_eq!(matches!(servers[0], McpServerConfig::Stdio { .. }), stdio);
    }
}
