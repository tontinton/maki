//! What a stored session did before this process opened it, told with the events of a
//! live one: its calls with their outputs, and its subagents with their chats. A client
//! that attaches finds them in its prefix, as settled work of the session.
//!
//! They only go to the log, ahead of the first client. So nothing takes them for work of
//! this process: no recorder, no projection, no plugin and no wake.

use std::collections::{HashMap, HashSet};
use std::iter::once;
use std::sync::Arc;
use std::time::Duration;

use futures::future::join_all;
use maki_agent::diff::{DiffLine, compute_hunks};
use maki_agent::session::StoredSession;
use maki_agent::tools::ToolRegistry;
use maki_agent::{
    TaskEnd, TextOutput, ToolDoneEvent, ToolOutput, ToolStartEvent, observation_detail,
};
use maki_protocol::{
    CommittedMessage, MessageId, Origin, SessionEvent, SessionId, SessionTotals, SubagentEnd,
    SubagentOptions, SubagentStatus, ToolCall, ToolCallId,
};
#[cfg(any(test, feature = "testing"))]
use maki_protocol::{Seq, Sequenced, SessionView};
use maki_providers::{ContentBlock, Message};
use maki_storage::sessions::StoredSubagent;
use serde::Serialize;
use serde_json::Value;
use tokio::time::timeout;

use super::log::wire_bytes;
#[cfg(any(test, feature = "testing"))]
use super::opened_history;
use super::{MS_PER_SECOND, mint};
use crate::projection::{MovedEnd, Projected, TOP_LEVEL_DEPTH, header_line, named, settled_call};

/// What is left of a [`Budget`] once it counts as used up, one part in so many. A larger
/// output that does not fit is left out, and the smaller ones behind it still go.
const LAST_PART: usize = 8;
/// The calls their plugins are asked to name, a few screens of rows. Any older one goes by
/// its tool: all plugins share one thread, which thousands of names would keep busy.
pub(super) const NAMED_CALLS: usize = 200;
/// How long that may take, so a plugin that hangs does not hold up the open.
const HEADERS_WAIT: Duration = Duration::from_millis(500);

/// The newest calls and subagents of `stored` that fit into `budget` bytes on the wire,
/// each subagent ahead of its chat. `history` is the transcript as the clients get it,
/// which goes to them first, the tools of `registry` name their calls, and `queued_end`
/// knows how a moved call ended whose result still waits for a run.
///
/// Without a budget all of them, for clients in this process. They share the outputs, and
/// the plugins are asked about a row once that is on screen, or see [`Rows::ask_moved`].
///
/// [`Rows::ask_moved`]: super::rows::Rows::ask_moved
pub(super) async fn told(
    stored: &StoredSession,
    history: &[Message],
    registry: &ToolRegistry,
    queued_end: impl Fn(&str) -> Option<TaskEnd>,
    budget: Option<usize>,
) -> Vec<Projected> {
    let Some(budget) = budget else {
        return tell(stored, history, registry, queued_end, None);
    };
    if budget == 0 {
        return Vec::new();
    }
    let budget = Budget {
        left: budget,
        least: budget / LAST_PART,
    };
    let mut told = tell(stored, history, registry, queued_end, Some(budget));
    let calls = told.iter_mut().filter_map(|told| match &mut told.event {
        SessionEvent::ToolCall { call } => Some(call),
        _ => None,
    });
    // All at once, or each would wait for a plugin's thread by itself.
    let newest = calls.take(NAMED_CALLS);
    let named = join_all(newest.map(|call| name(call, registry)));
    let _ = timeout(HEADERS_WAIT, named).await;
    told
}

/// What a client has of `stored` as its host opened it, for tests that have no host.
#[cfg(any(test, feature = "testing"))]
pub fn stored_view(
    stored: &StoredSession,
    queued_end: impl Fn(&str) -> Option<TaskEnd>,
) -> SessionView {
    let history = opened_history(stored.messages().to_vec(), stored.id);
    let earlier = tell(stored, &history, ToolRegistry::global(), queued_end, None);
    let reset = SessionEvent::HistoryReset {
        keep_through: None,
        messages: committed(history),
    };
    let reset = Projected {
        origin: None,
        event: reset,
    };
    let mut view = SessionView::default();
    for Projected { origin, event } in once(reset).chain(earlier) {
        view.apply(&Sequenced {
            seq: Seq(0),
            origin,
            by: None,
            event,
        });
    }
    view
}

/// `messages` under the names their clients know them by.
pub(super) fn committed(messages: Vec<Message>) -> Vec<CommittedMessage> {
    let named = |mut message| CommittedMessage {
        id: named(&mut message, || MessageId(mint())),
        message: message.into(),
    };
    messages.into_iter().map(named).collect()
}

fn tell(
    stored: &StoredSession,
    history: &[Message],
    registry: &ToolRegistry,
    queued_end: impl Fn(&str) -> Option<TaskEnd>,
    budget: Option<Budget>,
) -> Vec<Projected> {
    let mut teller = Teller {
        stored,
        registry,
        budget,
    };
    let pending = &stored.meta.pending_background;
    let owed = |id: &str| {
        let is_owed = pending.iter().any(|owed| owed == id);
        is_owed.then(|| queued_end(id).unwrap_or(TaskEnd::Lost))
    };
    let root = Thread::of(history, owed, stored.created_at * MS_PER_SECOND);
    let mut newest_first: Vec<(Place, Did)> = root
        .calls
        .iter()
        .map(|(id, call)| (call.place, Did::Call(id)))
        .chain(tasks(stored, &root))
        .collect();
    // Stable, so a call stays ahead of the subagent it opened.
    newest_first.sort_by(|(place, did), (other, next)| (other, next.id()).cmp(&(place, did.id())));

    let mut told = Vec::new();
    for (_, did) in newest_first {
        if !teller.has_room() {
            break;
        }
        match did {
            Did::Call(id) => told.extend(teller.call(&root, id, None)),
            Did::Task(task, chat, child) => told.extend(teller.task(task, chat, child)),
        }
    }
    told
}

/// Gives `call` the header its plugin has for it, once that answers.
async fn name(call: &mut ToolCall, registry: &ToolRegistry) {
    let input = call.raw_input.as_deref();
    let Some(asked) = input.and_then(|input| registry.start_header(&call.tool, input)) else {
        return;
    };
    let (summary, styled, _) = asked.await.into_parts();
    call.summary = Some(summary);
    call.header = styled.as_ref().and_then(header_line);
}

/// Where in a transcript something happened: the message, and the block of it.
type Place = (usize, usize);

enum Did<'a> {
    Call(&'a str),
    /// With its chat, and the id it is told under.
    Task(&'a StoredSubagent, &'a [Message], SessionId),
}

impl Did<'_> {
    fn id(&self) -> &str {
        match self {
            Self::Call(id) => id,
            Self::Task(task, ..) => &task.tool_use_id,
        }
    }
}

/// The subagents that have a chat, each where the call it ran under is. One no message
/// names, as a plugin's own or one a compaction took the call of, goes by its time. Their
/// ids sort as the session lists them, which tells those of one second apart.
fn tasks<'a>(
    stored: &'a StoredSession,
    root: &Thread<'a>,
) -> impl Iterator<Item = (Place, Did<'a>)> {
    stored.subagents().iter().filter_map(|task| {
        let chat = stored.subagent_messages().get(&task.tool_use_id)?;
        let call = task.parent_call.as_ref().unwrap_or(&task.tool_use_id);
        let place = match root.calls.get(call.as_str()) {
            Some(call) => call.place,
            None => {
                let started = task.started_at.unwrap_or_default() * MS_PER_SECOND;
                let before = |message: &Message| message.created_at.unwrap_or_default() <= started;
                (root.messages.partition_point(before), 0)
            }
        };
        Some((place, Did::Task(task, chat, SessionId(mint()))))
    })
}

/// A transcript, and what it says of the calls it names.
struct Thread<'a> {
    messages: &'a [Message],
    /// An older session can hold an id twice, and then the last one counts.
    calls: HashMap<&'a str, Used<'a>>,
    /// The calls whose images a message has.
    pictured: HashSet<&'a str>,
}

struct Used<'a> {
    place: Place,
    tool: &'a str,
    input: &'a Value,
    is_error: bool,
    result: Option<&'a str>,
    moved: Option<Moved<'a>>,
}

/// A call that left its turn. It is over, since no work outlives its process.
struct Moved<'a> {
    at: u64,
    answer: Option<(&'a Message, TaskEnd)>,
    /// How it ended, if the model still waits for it.
    owed: Option<TaskEnd>,
}

impl<'a> Thread<'a> {
    /// `owed` knows the calls whose result the session never got to. What is older than
    /// the times messages have goes by `opened`.
    fn of(messages: &'a [Message], owed: impl Fn(&str) -> Option<TaskEnd>, opened: u64) -> Self {
        let mut calls: HashMap<&str, Used> = HashMap::new();
        let mut pictured = HashSet::new();
        for (index, message) in messages.iter().enumerate() {
            for (nth, block) in message.content.iter().enumerate() {
                match block {
                    ContentBlock::ToolUse {
                        id, name, input, ..
                    } => {
                        let used = Used {
                            place: (index, nth),
                            tool: name,
                            input,
                            is_error: false,
                            result: None,
                            moved: None,
                        };
                        calls.insert(id, used);
                    }
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                        ..
                    } => {
                        if let Some(call) = calls.get_mut(tool_use_id.as_str()) {
                            call.is_error = *is_error;
                            call.result = Some(content);
                        }
                    }
                    ContentBlock::Image {
                        tool_use_id: Some(id),
                        ..
                    } => {
                        pictured.insert(id.as_str());
                    }
                    _ => {}
                }
            }
            for id in &message.receipts {
                if let Some(call) = calls.get_mut(id.as_str()) {
                    call.moved = Some(Moved {
                        at: message.created_at.unwrap_or(opened),
                        answer: None,
                        owed: owed(id),
                    });
                }
            }
            if let Some(settled) = message.settles()
                && let Some(call) = calls.get_mut(settled.task.as_str())
                && let Some(moved) = &mut call.moved
            {
                moved.answer = Some((message, settled.end));
            }
        }
        // The process can go before the receipts of a turn reach its transcript.
        for (id, call) in &mut calls {
            if call.moved.is_none()
                && let Some(end) = owed(id)
            {
                call.moved = Some(Moved {
                    at: messages[call.place.0].created_at.unwrap_or(opened),
                    answer: None,
                    owed: Some(end),
                });
            }
        }
        Self {
            messages,
            calls,
            pictured,
        }
    }
}

impl Moved<'_> {
    /// One nobody waits for that has no answer was stopped by the model, which took its
    /// output then.
    fn end(&self, id: &str, tool: &Arc<str>) -> MovedEnd {
        let (answer, end) = match self.answer {
            Some((answer, end)) => (Some(answer), end),
            None => (None, self.owed.unwrap_or(TaskEnd::Cancelled)),
        };
        // What answers a lost one only tells the model so.
        let result = answer.filter(|_| end != TaskEnd::Lost).and_then(|answer| {
            let text = TextOutput::from(observation_detail(answer)?);
            Some(match answer.markdown {
                true => ToolOutput::Markdown(text),
                false => ToolOutput::Plain(text),
            })
        });
        MovedEnd {
            end,
            done: result.map(|output| Box::new(done(id, tool, Arc::new(output), false))),
            at: answer
                .and_then(|answer| answer.created_at)
                .unwrap_or(self.at),
        }
    }
}

fn done(id: &str, tool: &Arc<str>, output: Arc<ToolOutput>, is_error: bool) -> ToolDoneEvent {
    let annotation = diff_stat(&output);
    ToolDoneEvent {
        id: id.to_owned(),
        tool: Arc::clone(tool),
        output,
        is_error,
        annotation,
        written_path: None,
        call: None,
        backgrounded: false,
    }
}

/// The lines an edit added and removed. Its plugin says so live, and the session keeps only
/// the texts.
fn diff_stat(output: &ToolOutput) -> Option<String> {
    let ToolOutput::Diff { before, after, .. } = output else {
        return None;
    };
    let (mut added, mut removed) = (0, 0);
    for line in compute_hunks(before, after)
        .iter()
        .flat_map(|hunk| &hunk.lines)
    {
        match line {
            DiffLine::Added(_) => added += 1,
            DiffLine::Removed(_) => removed += 1,
            DiffLine::Unchanged(_) => {}
        }
    }
    Some(format!("+{added} -{removed}"))
}

/// What may still go over the wire, in bytes.
struct Budget {
    left: usize,
    least: usize,
}

struct Teller<'a> {
    stored: &'a StoredSession,
    registry: &'a ToolRegistry,
    /// `None` where nothing goes over a wire.
    budget: Option<Budget>,
}

impl Teller<'_> {
    fn has_room(&self) -> bool {
        let budget = self.budget.as_ref();
        budget.is_none_or(|budget| budget.left > budget.least)
    }

    fn takes(&mut self, told: &impl Serialize) -> bool {
        let Some(budget) = &mut self.budget else {
            return true;
        };
        let left = budget.left.checked_sub(wire_bytes(told));
        budget.left = left.unwrap_or(budget.left);
        left.is_some()
    }

    /// `None` for one that does not fit, and for one with no output beyond the result in the
    /// transcript, which a client on a wire has already. How a moved one ended is news.
    fn call(
        &mut self,
        thread: &Thread<'_>,
        id: &str,
        origin: Option<&Origin>,
    ) -> Option<Projected> {
        let used = thread.calls.get(id)?;
        let tool = Arc::from(used.tool);
        let moved = used.moved.as_ref();
        let moved = moved.map(|moved| (moved.at, moved.end(id, &tool)));
        let plain = |text: &str| Arc::new(ToolOutput::Plain(text.into()));
        let stored = self.stored.tool_outputs().get(id).cloned();
        let (output, has_output) = match (stored, &moved) {
            (Some(output), _) => (output, true),
            // The transcript has no more than its receipt.
            (None, Some((_, end))) => (plain(""), end.done.is_some()),
            (None, None) if self.budget.is_some() => return None,
            (None, None) => (plain(used.result?), true),
        };
        let done = done(id, &tool, output, used.is_error);
        let start = self.start(id, tool, used.input);
        let mut call = settled_call(start, done, moved);
        call.output.take_if(|_| !has_output);
        if self.budget.is_some() && thread.pictured.contains(id) {
            leave_out_image(&mut call);
        }
        let told = Projected {
            origin: origin.cloned(),
            event: SessionEvent::ToolCall { call },
        };
        self.takes(&told.event).then_some(told)
    }

    fn start(&self, id: &str, tool: Arc<str>, input: &Value) -> ToolStartEvent {
        let known = self.registry.get(&tool);
        let invocation = known.and_then(|known| known.try_parse(input));
        let summary = match &invocation {
            Some(call) => call.start_header().into_ready().text(),
            // The row of a tab says which tool it was already.
            None if self.budget.is_none() => String::new(),
            None => tool.to_string(),
        };
        ToolStartEvent {
            id: id.to_owned(),
            summary,
            tool,
            render_header: None,
            annotation: invocation.and_then(|call| call.start_annotation()),
            input: None,
            raw_input: Some(input.clone()),
            compact_header: None,
        }
    }

    /// The subagent `task` opened, then its chat and what it cost, then the newest of its
    /// calls. Nothing of one whose chat does not fit.
    fn task(
        &mut self,
        task: &StoredSubagent,
        chat: &[Message],
        child: SessionId,
    ) -> Vec<Projected> {
        let opened = self.opened(task, child);
        let SessionEvent::Subagent { origin, .. } = &opened else {
            return Vec::new();
        };
        let origin = origin.clone();
        if !self.takes(&(&opened, chat)) {
            return Vec::new();
        }
        let messages = committed(chat.to_vec());
        let last = messages.last().map(|last| last.id.clone());
        let cost = task.cost.map(|cost| {
            let totals = SessionTotals {
                cost: Some(cost),
                list_cost: Some(cost),
                ..SessionTotals::default()
            };
            SessionEvent::Usage {
                message: last.unwrap_or_else(|| MessageId(mint())),
                model: task.model.clone().unwrap_or_default(),
                turn: SessionTotals::default(),
                totals,
                context_size: None,
                context_window: 0,
                stop_reason: None,
            }
        });
        let reset = SessionEvent::HistoryReset {
            keep_through: None,
            messages,
        };
        let opened = Projected {
            origin: None,
            event: opened,
        };
        let said = once(reset).chain(cost).map(|event| Projected {
            origin: Some(origin.clone()),
            event,
        });
        let mut told: Vec<Projected> = once(opened).chain(said).collect();

        // No receipt of a subagent is owed once its process is gone.
        let thread = Thread::of(chat, |_| None, started_at(task, self.stored));
        let mut newest_first: Vec<(Place, &str)> = thread
            .calls
            .iter()
            .map(|(id, call)| (call.place, *id))
            .collect();
        newest_first.sort_unstable();
        for (_, id) in newest_first.into_iter().rev() {
            if !self.has_room() {
                break;
            }
            told.extend(self.call(&thread, id, Some(&origin)));
        }
        told
    }

    /// The file says how a subagent ended only if it failed.
    fn opened(&self, task: &StoredSubagent, child: SessionId) -> SessionEvent {
        let started_at = started_at(task, self.stored);
        let status = match (&task.error, task.started_at, task.ended_at) {
            (Some(_), ..) => SubagentStatus::Error,
            // Its process went first.
            (None, Some(_), None) => SubagentStatus::Cancelled,
            _ => SubagentStatus::Done,
        };
        let ended_at = task.ended_at.map(|at| at * MS_PER_SECOND);
        SessionEvent::Subagent {
            origin: Origin {
                parent_tool_call: ToolCallId(task.tool_use_id.clone()),
                child,
                depth: TOP_LEVEL_DEPTH,
            },
            name: task.name.clone(),
            // Its chat has it.
            prompt: None,
            model: task.model.clone(),
            parent_call: task.parent_call.clone().map(ToolCallId),
            options: task.thinking.map(|thinking| SubagentOptions {
                thinking: thinking.to_string(),
                fast: task.fast,
            }),
            started_at,
            context_tokens: None,
            ended: Some(SubagentEnd {
                status,
                summary: None,
                error: task.error.clone(),
                ended_at: ended_at.map(|at| at.max(started_at)),
            }),
            plugin: task.plugin.as_deref().map(str::to_owned),
        }
    }
}

fn started_at(task: &StoredSubagent, stored: &StoredSession) -> u64 {
    task.started_at
        .or(task.ended_at)
        .unwrap_or(stored.created_at)
        * MS_PER_SECOND
}

/// The transcript has it, and it is by far the most of the call. Its caption stays.
fn leave_out_image(call: &mut ToolCall) {
    if let Some(ToolOutput::Image { text, .. }) = call.output.as_deref() {
        call.output = Some(Arc::new(ToolOutput::Plain(text.as_str().into())));
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::fs;
    use std::future::{pending, ready};
    use std::ops::RangeInclusive;
    use std::path::PathBuf;

    use futures::StreamExt;
    use maki_agent::session::tool_use_ids;
    use maki_agent::tools::{
        DescriptionContext, ExecFuture, HeaderFuture, HeaderResult, ParseError, Tool, ToolContext,
        ToolExecResult, ToolInvocation, ToolSource,
    };
    use maki_agent::types::tool_results;
    use maki_agent::{BufferSnapshot, ImageSource};
    use maki_lua::{Interaction, PluginHost};
    use maki_protocol::{
        AskKinds, BackgroundMode, ClientInfo, ClientKind, Command, CommandKey, Cursor, CursorSide,
        ExcludedTools, LiveState, OpenSession, Policy, PromptInput, QuestionMode, Sequenced,
        SessionApi, SessionView, StartConfig, SubscribeRequest, Subscriber, Subscription, Task,
        ThreadView, ToolStatus,
    };
    use maki_providers::{ImageMediaType, Role, TaskAnswer, TaskSettled};
    use maki_storage::StateDir;
    use maki_storage::sessions::{SESSIONS_DIR, SessionClaim};
    use serde_json::json;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::time::Instant;

    use super::*;
    use crate::host::{DEFAULT_EARLIER_BYTES, HostParams, HostSettings, LocalHost, session_ref};
    use crate::lua::LuaHost;
    use crate::testing::{ScriptedProvider, ScriptedStack, Turn, scripted_host};

    const MODEL: &str = "scripted/scripted-model";
    const TOOL: &str = "work";
    const HEADER: &str = "ls -la";
    const NAMED_LINES: &str = "1 line";
    const EDITED_LINES: &str = "+1 -1";
    const SAID: &str = "what a call said";
    const FAILED: &str = "why a call failed";
    const RECEIPT: &str = "moved to the background";
    const RESULT: &str = "what the background work said";
    const REPLY: &str = "done";
    const SUMMARY: &str = "all that went before";
    const IMAGE: &str = "aGVsbG8=";
    const CALL: &str = "call";
    const ERROR: &str = "error";
    const PICTURE: &str = "picture";
    const EDIT: &str = "edit";
    const BATCH: &str = "batch";
    const NESTED: &str = "batch-1";
    const TASK: &str = "task";
    const MOVED: &str = "moved";
    const STOPPED: &str = "stopped";
    const LOST: &str = "lost";
    const SUMMARIZED: &str = "summarized";
    const KILLED: &str = "killed";
    const CLIENT: &str = "earlier-tests";
    const KEY: &str = "k-1";
    const TASK_COST: f64 = 0.25;
    const MOVED_AT: u64 = 1_765_000_000_000;
    const ENDED_AT: u64 = MOVED_AT + 5_000;
    const STARTED_SECS: u64 = 1_765_000_000;
    const MANY: usize = 60;
    /// Of each of the many outputs.
    const OUTPUT_BYTES: usize = 1_000;
    const NEVER_CAUGHT_UP: &str = "the catch-up never ended";
    const NOT_DRAWN: &str = "the plugin never drew the rows";
    const ROOT: &str = "/";
    const STATE: &str = ", and what it kept";
    /// Its row names the call above what it said, and shows the state it kept.
    const DRAWS: &str = r#"
maki.api.register_tool({
  name = "work",
  description = "draws its rows again",
  schema = { type = "object", properties = { of = { type = "string" } } },
  audiences = { "main" },
  handler = function()
    return "unused"
  end,
  restore = function(input, output, _, ctx)
    local buf = maki.ui.buf()
    local folded = { "$ " .. input.of, output .. (ctx:state() or "") }
    local open = false
    buf:on("click", function()
      open = not open
      buf:set_lines(open and { "all of it" } or folded, { head = 1 })
    end)
    buf:set_lines(folded, { head = 1 })
    return buf
  end,
})
"#;
    const UNFOLDED: &str = "all of it";
    const NOT_THE_REPLAY: &str = "a client that attaches later must fold the same";

    fn image() -> ImageSource {
        ImageSource::new(ImageMediaType::Png, Arc::from(IMAGE))
    }

    fn plain(text: &str) -> ToolOutput {
        ToolOutput::Plain(text.into())
    }

    fn calls(ids: &[&str]) -> Message {
        Message {
            role: Role::Assistant,
            content: ids
                .iter()
                .map(|id| ContentBlock::tool_use(*id, TOOL, json!({ "of": id })))
                .collect(),
            ..Message::default()
        }
    }

    /// A stored session whose calls ran as an agent runs them.
    struct Stored(StoredSession);

    impl Stored {
        fn new() -> Self {
            Self(StoredSession::new(MODEL, ROOT))
        }

        fn say(&mut self, message: Message) {
            self.0.push_message(message);
        }

        /// One reply that makes `ran`, and their results.
        fn run(&mut self, ran: Vec<ToolDoneEvent>) {
            let ids: Vec<&str> = ran.iter().map(|done| done.id.as_str()).collect();
            self.say(calls(&ids));
            for done in &ran {
                let output = Arc::clone(&done.output);
                self.0.insert_tool_output(done.id.clone(), output);
            }
            self.say(Message {
                created_at: Some(MOVED_AT),
                ..tool_results(ran)
            });
        }

        /// The subagent `id` made one call, named after it.
        fn task(&mut self, task: StoredSubagent) {
            let id = task.tool_use_id.clone();
            let inner = inner(&id);
            let chat = vec![
                Message::user(format!("for {id}")),
                calls(&[&inner]),
                tool_results(vec![ran(&inner, plain(SAID))]),
            ];
            self.0.insert_tool_output(inner, Arc::new(plain(SAID)));
            self.0.set_subagent_messages(id, chat, tool_use_ids);
            let tasks = [self.0.subagents(), &[task]].concat();
            self.0.set_subagents(tasks);
        }
    }

    fn inner(task: &str) -> String {
        format!("{task}-inner")
    }

    fn ran(id: &str, output: ToolOutput) -> ToolDoneEvent {
        done(id, &Arc::from(TOOL), Arc::new(output), false)
    }

    fn moved(id: &str) -> ToolDoneEvent {
        ToolDoneEvent {
            backgrounded: true,
            ..ran(id, plain(RECEIPT))
        }
    }

    fn subagent(id: &str, under: Option<&str>) -> StoredSubagent {
        StoredSubagent {
            tool_use_id: id.into(),
            name: format!("the {id}"),
            model: Some(MODEL.into()),
            thinking: None,
            fast: false,
            plugin: None,
            parent_call: under.map(str::to_owned),
            cost: Some(TASK_COST),
            started_at: Some(STARTED_SECS),
            ended_at: Some(STARTED_SECS + 1),
            error: None,
        }
    }

    /// A summary, a turn with one call of each kind, and what came of those that moved.
    fn full_session() -> StoredSession {
        let mut stored = Stored::new();
        stored.say(Message::user(SUMMARY.into()));
        stored.run(vec![
            ran(CALL, plain(SAID)),
            ToolDoneEvent {
                is_error: true,
                ..ran(ERROR, plain(FAILED))
            },
            ran(
                PICTURE,
                ToolOutput::Image {
                    source: image(),
                    text: SAID.into(),
                },
            ),
            ran(
                EDIT,
                ToolOutput::Diff {
                    path: "/a".into(),
                    before: "a".into(),
                    after: "b".into(),
                    summary: SAID.into(),
                },
            ),
            ran(
                BATCH,
                ToolOutput::Plain(TextOutput {
                    state: Some(json!(STATE)),
                    ..TextOutput::from(SAID)
                }),
            ),
            ran(TASK, plain(SAID)),
            moved(MOVED),
            moved(STOPPED),
            moved(LOST),
        ]);
        stored.say(Message {
            answers: Some(TaskAnswer::Settles(TaskSettled {
                task: MOVED.into(),
                end: TaskEnd::Finished,
            })),
            created_at: Some(ENDED_AT),
            ..Message::observation(RESULT.into())
        });
        stored.say(Message {
            role: Role::Assistant,
            ..Message::user(REPLY.into())
        });
        stored.0.meta.pending_background = vec![LOST.into()];
        stored.task(subagent(TASK, None));
        stored.task(StoredSubagent {
            error: Some(FAILED.into()),
            ..subagent(NESTED, Some(BATCH))
        });
        stored.task(StoredSubagent {
            ended_at: None,
            ..subagent(SUMMARIZED, None)
        });
        // Its process died before it had a chat, and nobody can open it.
        let listed = [stored.0.subagents(), &[subagent(KILLED, None)]].concat();
        stored.0.set_subagents(listed);
        stored.0
    }

    struct Rig {
        host: Arc<LocalHost>,
        state: TempDir,
        session: SessionId,
    }

    impl Rig {
        async fn open(stored: StoredSession, earlier_bytes: Option<usize>) -> Self {
            let mut settings = HostSettings::default();
            if let Some(bytes) = earlier_bytes {
                settings.earlier_bytes = bytes;
            }
            let (host, state) = scripted_host(vec![Turn::Text(REPLY)], settings);
            Self::on(host, state, stored).await
        }

        /// On a host that serves clients over a wire, with the plugins of `lua`.
        async fn with_plugins(stored: StoredSession, lua: LuaHost) -> Self {
            let state = TempDir::new().unwrap();
            let storage = StateDir::from_path(state.path().to_path_buf());
            let stack = ScriptedStack::new(ScriptedProvider::new(Vec::new()));
            let host = LocalHost::new(HostParams {
                lua: Some(lua),
                settings: HostSettings {
                    folder: Some(ROOT.into()),
                    ..HostSettings::default()
                },
                ..HostParams::new(Arc::new(stack), storage)
            });
            Self::on(Arc::new(host), state, stored).await
        }

        async fn on(host: Arc<LocalHost>, state: TempDir, mut stored: StoredSession) -> Self {
            let storage = StateDir::from_path(state.path().to_path_buf());
            let claim = SessionClaim::acquire(stored.id, &storage).unwrap();
            stored.save(&claim, &storage).unwrap();
            drop(claim);
            let rig = Self {
                host,
                session: SessionId(stored.id.to_string()),
                state,
            };
            rig.resume().await;
            rig
        }

        async fn resume(&self) {
            self.host
                .open(OpenSession::Resume {
                    id: self.session.clone(),
                    cwd: None,
                    policy: Policy {
                        background: BackgroundMode::Detached,
                        questions: QuestionMode::Excluded,
                        tools: ExcludedTools::default(),
                    },
                    config: StartConfig::default(),
                    mcp_servers: Vec::new(),
                })
                .await
                .unwrap();
        }

        fn file(&self) -> Vec<u8> {
            let sessions = self.state.path().join(SESSIONS_DIR);
            let file: PathBuf = sessions.join(format!("{}.jsonl", self.session.0));
            fs::read(file).unwrap()
        }

        /// A new client, and all it is told until it caught up.
        async fn attach(&self) -> (Subscription, SessionView) {
            let request = SubscribeRequest {
                session: self.session.clone(),
                subscriber: Subscriber {
                    asks: AskKinds::default(),
                    client: ClientInfo {
                        name: CLIENT.into(),
                        version: CLIENT.into(),
                        kind: ClientKind::Tui,
                    },
                },
                resume: None,
                rebind: None,
            };
            let mut subscription = self.host.subscribe(request).await.unwrap();
            let mut view = SessionView::default();
            follow(&mut subscription, &mut view, |event| {
                matches!(event, SessionEvent::ReplayComplete)
            })
            .await;
            (subscription, view)
        }

        async fn draw(&self, client: &Subscription, id: &str, click: Option<u32>) {
            let command = Command::DrawCall {
                call: ToolCallId(id.into()),
                child: None,
                click,
            };
            let sent = self.host.send(&client.id, CommandKey(mint()), command);
            sent.await.unwrap();
        }

        async fn send(&self, client: &Subscription, command: Command) {
            let sent = self.host.send(&client.id, CommandKey(KEY.into()), command);
            sent.await.unwrap();
        }
    }

    async fn follow(
        subscription: &mut Subscription,
        view: &mut SessionView,
        is_last: impl Fn(&SessionEvent) -> bool,
    ) {
        while let Some(told) = subscription.events.next().await {
            let told: Sequenced = told;
            view.apply(&told);
            if is_last(&told.event) {
                return;
            }
        }
        panic!("{NEVER_CAUGHT_UP}");
    }

    fn call<'a>(thread: &'a ThreadView, id: &str) -> &'a ToolCall {
        &thread.calls[&ToolCallId(id.into())].call
    }

    fn ids(thread: &ThreadView) -> Vec<&str> {
        thread.calls.keys().map(|id| id.0.as_str()).collect()
    }

    #[tokio::test]
    async fn a_client_has_the_calls_of_earlier_turns() {
        let rig = Rig::open(full_session(), None).await;

        let (_, view) = rig.attach().await;

        let mut expected = [
            (CALL, ToolStatus::Done, SAID),
            (ERROR, ToolStatus::Error, FAILED),
            (PICTURE, ToolStatus::Done, SAID),
            (EDIT, ToolStatus::Done, SAID),
            (BATCH, ToolStatus::Done, SAID),
            (TASK, ToolStatus::Done, SAID),
            (MOVED, ToolStatus::Done, RESULT),
            (STOPPED, ToolStatus::Cancelled, RECEIPT),
            (LOST, ToolStatus::Lost, RECEIPT),
        ];
        expected.sort_unstable_by_key(|(id, ..)| *id);
        let calls = view.root.calls.values().map(|state| &state.call);
        let told: Vec<_> = calls
            .map(|call| {
                let output = call.output.as_ref().unwrap();
                (call.id.0.as_str(), call.status.clone(), output.as_text())
            })
            .collect();
        assert_eq!(
            told,
            expected.map(|(id, status, text)| (id, status, text.to_owned()))
        );

        let first = call(&view.root, CALL);
        assert_eq!(first.summary.as_deref(), Some(TOOL));
        assert_eq!(first.raw_input.as_deref(), Some(&json!({ "of": CALL })));
        assert_eq!(first.annotation.as_deref(), Some(NAMED_LINES));
        let edit = call(&view.root, EDIT).output.as_ref().unwrap();
        assert!(matches!(**edit, ToolOutput::Diff { .. }));
        let lines = call(&view.root, EDIT).annotation.as_deref();
        assert_eq!(lines, Some(EDITED_LINES));
        for id in [CALL, MOVED, STOPPED, LOST] {
            let call = call(&view.root, id);
            assert!(!call.backgrounded, "{id}");
            assert_eq!(call.moved_at, (id != CALL).then_some(MOVED_AT), "{id}");
            assert_eq!(call.ended_at.is_some(), id != CALL, "{id}");
        }
        assert_eq!(call(&view.root, MOVED).ended_at, Some(ENDED_AT));
        assert_eq!(view.state(), LiveState::Idle);
        assert!(view.root.runs.is_empty());
        assert!(view.background.is_empty());
    }

    /// Nothing the transcript says of it is a result: a receipt, the word that it is lost, or
    /// what repaired a turn that was still at work on something else.
    #[test_case(false, false ; "before_its_receipt")]
    #[test_case(true, false ; "with_a_receipt")]
    #[test_case(true, true ; "and_the_model_was_told")]
    #[tokio::test]
    async fn a_lost_call_has_no_output_but_what_the_file_kept(has_receipt: bool, is_told: bool) {
        let mut stored = Stored::new();
        stored.say(Message {
            created_at: Some(MOVED_AT),
            ..calls(&[LOST])
        });
        if has_receipt {
            stored.say(Message {
                created_at: Some(MOVED_AT),
                ..tool_results(vec![moved(LOST)])
            });
        }
        if is_told {
            stored.say(Message {
                answers: Some(TaskAnswer::Settles(TaskSettled {
                    task: LOST.into(),
                    end: TaskEnd::Lost,
                })),
                ..Message::observation(RESULT.into())
            });
        } else {
            stored.0.meta.pending_background = vec![LOST.into()];
        }
        let rig = Rig::open(stored.0, None).await;

        let (_, view) = rig.attach().await;

        let lost = call(&view.root, LOST);
        assert_eq!(lost.status, ToolStatus::Lost);
        assert_eq!(lost.moved_at, Some(MOVED_AT));
        assert_eq!((&lost.output, &lost.annotation), (&None, &None));
    }

    /// As one that was cleared leaves it.
    #[test]
    fn a_subagent_with_an_empty_chat_says_what_it_cost() {
        let mut stored = StoredSession::new(MODEL, ROOT);
        stored.set_subagents(vec![subagent(TASK, None)]);
        stored.set_subagent_messages(TASK.into(), Vec::new(), tool_use_ids);

        let view = stored_view(&stored, |_| None);

        let spent: Vec<_> = view.children.values().map(|it| it.totals.cost).collect();
        assert_eq!(spent, [Some(TASK_COST)]);
    }

    /// Its message carries it, and every client gets that.
    #[tokio::test]
    async fn an_image_the_transcript_has_is_not_told_twice() {
        let rig = Rig::open(full_session(), None).await;

        let (_, view) = rig.attach().await;

        let output = call(&view.root, PICTURE).output.as_ref().unwrap();
        assert_eq!(**output, plain(SAID));
        let mut said = view.root.transcript.iter();
        assert!(
            said.any(|told| told.message.content.iter().any(|block| matches!(
                block,
                ContentBlock::Image { tool_use_id: Some(id), .. } if id == PICTURE
            )))
        );
    }

    #[test_case(TASK, SubagentStatus::Done, true ; "of_a_call")]
    #[test_case(NESTED, SubagentStatus::Error, true ; "nested_in_a_batch")]
    #[test_case(SUMMARIZED, SubagentStatus::Cancelled, false ; "whose_call_a_compaction_took")]
    #[tokio::test]
    async fn a_client_has_the_subagents_of_earlier_turns(
        id: &str,
        status: SubagentStatus,
        has_ended: bool,
    ) {
        let rig = Rig::open(full_session(), None).await;

        let (_, view) = rig.attach().await;

        assert_eq!(view.subagents.len(), 3);
        let mut tasks = view.subagents.values();
        let task = tasks.find(|task| task.origin.parent_tool_call.0 == id);
        let task = task.unwrap();
        let ended = task.ended.as_ref().unwrap();
        assert_eq!(ended.status, status);
        assert_eq!(ended.ended_at.is_some(), has_ended);
        let under = (id == NESTED).then(|| ToolCallId(BATCH.into()));
        assert_eq!(task.parent_call, under);
        assert_eq!(task.started_at, STARTED_SECS * MS_PER_SECOND);
        let thread = &view.children[&task.origin.child];
        assert_eq!(thread.transcript.len(), 3);
        assert_eq!(ids(thread), [inner(id)]);
        assert!(call(thread, &inner(id)).output.is_some());
        assert_eq!(thread.totals.cost, Some(TASK_COST));
    }

    /// Told ahead of the first client, so it is no work of this process: nothing runs,
    /// and the file stays as it is.
    #[tokio::test]
    async fn a_look_at_earlier_turns_leaves_the_file_alone() {
        let rig = Rig::open(full_session(), None).await;
        let before = rig.file();

        let (client, _) = rig.attach().await;
        drop(client);
        rig.host.close(rig.session.clone()).await.unwrap();

        assert_eq!(rig.file(), before);
    }

    /// The transcript still says that a call moved, and no client may take it for a task.
    #[test_case(MOVED ; "a_moved_call")]
    #[test_case(STOPPED ; "one_the_model_stopped")]
    #[test_case(LOST ; "a_lost_one")]
    #[test_case(NESTED ; "a_subagent_of_a_batch")]
    #[tokio::test]
    async fn a_deleted_task_stays_away_from_the_next_host(id: &str) {
        let rig = Rig::open(full_session(), None).await;
        let (client, view) = rig.attach().await;
        let is_left = |task: &Task| task.call.0 != id;
        let mut expected = view.tasks();
        expected.retain(is_left);
        assert_eq!(expected.len() + 1, view.tasks().len());

        let call = ToolCallId(id.into());
        let forget = Command::TaskForget { call, part: None };
        rig.send(&client, forget).await;
        drop(client);

        for _ in 0..2 {
            rig.host.close(rig.session.clone()).await.unwrap();
            rig.resume().await;
            for _ in 0..2 {
                let (_, view) = rig.attach().await;
                assert_eq!(calls_of(&view.tasks()), calls_of(&expected));
                let has_row = |id: &str| view.root.calls.contains_key(&ToolCallId(id.into()));
                assert_eq!(has_row(id), id != NESTED);
            }
        }
    }

    fn calls_of(tasks: &[Task]) -> Vec<&str> {
        tasks.iter().map(|task| task.call.0.as_str()).collect()
    }

    #[tokio::test]
    async fn a_rewind_takes_the_calls_of_earlier_turns() {
        let rig = Rig::open(full_session(), None).await;
        let (mut client, mut view) = rig.attach().await;
        let first = view.root.transcript[0].id.clone();

        let to = Cursor {
            message: first,
            side: CursorSide::After,
        };
        rig.send(&client, Command::Rewind { to }).await;
        follow(&mut client, &mut view, |event| {
            matches!(event, SessionEvent::HistoryReset { .. })
        })
        .await;

        assert!(view.root.calls.is_empty(), "{:?}", ids(&view.root));
        let (_, mut late) = rig.attach().await;
        // Only who is attached differs.
        late.clients.clone_from(&view.clients);
        view.context.clone_from(&late.context);
        view.root.last_usage.clone_from(&late.root.last_usage);
        assert_eq!(late, view, "{NOT_THE_REPLAY}");
        rig.host.close(rig.session.clone()).await.unwrap();
        let storage = StateDir::from_path(rig.state.path().to_path_buf());
        let id = session_ref(&rig.session).unwrap().id();
        let stored = StoredSession::read_only(id, &storage).unwrap();
        assert!(!stored.tool_outputs().contains_key(CALL));
    }

    #[tokio::test]
    async fn a_run_goes_on_from_the_calls_of_earlier_turns() {
        let rig = Rig::open(full_session(), None).await;
        let (mut client, mut view) = rig.attach().await;
        let earlier = view.root.calls.clone();

        let input = PromptInput {
            text: REPLY.into(),
            images: Vec::new(),
        };
        rig.send(&client, Command::Prompt { input }).await;
        follow(&mut client, &mut view, |event| {
            matches!(event, SessionEvent::RunEnded { .. })
        })
        .await;

        assert_eq!(view.root.calls, earlier);
        let (_, mut late) = rig.attach().await;
        late.clients.clone_from(&view.clients);
        assert_eq!(late, view, "{NOT_THE_REPLAY}");
    }

    fn nth(nth: usize) -> String {
        format!("call-{nth:03}")
    }

    /// `large` has more than all the budget.
    fn many(count: usize, large: Option<usize>, budget: usize) -> StoredSession {
        let mut stored = Stored::new();
        stored.say(Message::user(REPLY.into()));
        for at in 0..count {
            let bytes = match large == Some(at) {
                true => 2 * budget,
                false => OUTPUT_BYTES,
            };
            stored.run(vec![ran(&nth(at), plain(&"x".repeat(bytes)))]);
        }
        stored.0
    }

    #[test_case(0, None, 0..=0 ; "none_without_a_budget")]
    #[test_case(20_000, None, 10..=19 ; "as_many_as_fit")]
    #[test_case(1_000_000, None, MANY..=MANY ; "all_that_fit")]
    #[test_case(20_000, Some(MANY - 2), 10..=19 ; "past_a_large_one")]
    #[tokio::test]
    async fn over_the_budget_the_newest_are_there(
        budget: usize,
        large: Option<usize>,
        fits: RangeInclusive<usize>,
    ) {
        let rig = Rig::open(many(MANY, large, budget), Some(budget)).await;

        let (_, view) = rig.attach().await;

        let told = ids(&view.root);
        assert!(fits.contains(&told.len()), "{told:?}");
        let small = (0..MANY).filter(|at| large != Some(*at)).map(nth);
        let small: Vec<String> = small.collect();
        assert_eq!(told, small[small.len() - told.len()..]);
        assert_eq!(view.root.transcript.len(), 1 + 2 * MANY);
    }

    /// The large one alone has more than any budget.
    #[tokio::test]
    async fn a_host_without_a_budget_tells_them_all() {
        let state = TempDir::new().unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let stack = ScriptedStack::new(ScriptedProvider::new(Vec::new()));
        let host = LocalHost::new(HostParams {
            is_tui: true,
            ..HostParams::new(Arc::new(stack), storage)
        });
        let stored = many(MANY, Some(0), DEFAULT_EARLIER_BYTES);
        let rig = Rig::on(Arc::new(host), state, stored).await;

        let (_, view) = rig.attach().await;

        assert_eq!(view.root.calls.len(), MANY);
    }

    /// Of a subagent without its chat nothing is told.
    #[tokio::test]
    async fn a_chat_that_does_not_fit_leaves_its_subagent_out() {
        let budget = 20_000;
        let mut stored = Stored::new();
        stored.run(vec![ran(TASK, plain(SAID))]);
        stored.task(subagent(TASK, None));
        let chat = vec![Message::user("x".repeat(budget))];
        stored
            .0
            .set_subagent_messages(TASK.into(), chat, tool_use_ids);
        let rig = Rig::open(stored.0, Some(budget)).await;

        let (_, view) = rig.attach().await;

        assert_eq!(ids(&view.root), [TASK]);
        assert!(view.subagents.is_empty());
        assert!(view.children.is_empty());
    }

    fn plugins() -> PluginHost {
        let registry = Arc::new(ToolRegistry::new());
        let plugins = PluginHost::start(registry, Interaction::None, true).unwrap();
        plugins.load_source(TOOL, DRAWS).unwrap();
        plugins
    }

    fn row(thread: &ThreadView, id: &str) -> Option<String> {
        let body = thread.calls[&ToolCallId(id.into())].body.as_ref()?;
        Some(BufferSnapshot::from_arc(Arc::new(body.lines.clone())).text())
    }

    /// The body of the call `id` once it is another than `was`.
    async fn drawn(
        client: &mut Subscription,
        view: &mut SessionView,
        id: &str,
        was: Option<String>,
    ) -> Option<String> {
        while row(&view.root, id) == was {
            let told = client.events.next().await.expect(NOT_DRAWN);
            view.apply(&told);
        }
        row(&view.root, id)
    }

    /// A receipt is no result.
    #[test_case(CALL, format!("$ {CALL}\n{SAID}") ; "a_call")]
    #[test_case(BATCH, format!("$ {BATCH}\n{SAID}{STATE}") ; "from_the_state_it_kept")]
    #[test_case(MOVED, format!("$ {MOVED}\n{RESULT}") ; "a_moved_call")]
    #[test_case(LOST, format!("$ {LOST}") ; "without_a_result")]
    #[tokio::test]
    async fn a_plugin_draws_the_row_a_client_asks_for(id: &str, expected: String) {
        let plugins = plugins();
        let lua = LuaHost::shared(plugins.event_handle());
        let rig = Rig::with_plugins(full_session(), lua).await;
        let (mut client, mut view) = rig.attach().await;

        rig.draw(&client, id, None).await;

        let body = drawn(&mut client, &mut view, id, None).await;
        assert_eq!(body, Some(expected));
    }

    /// Whoever attaches later sees it unfolded too, and the host plays the clicks again on
    /// what it draws next.
    #[tokio::test]
    async fn a_click_unfolds_a_finished_call_for_every_client() {
        let plugins = plugins();
        let lua = LuaHost::shared(plugins.event_handle());
        let rig = Rig::with_plugins(full_session(), lua).await;
        let (mut client, mut view) = rig.attach().await;
        rig.draw(&client, CALL, None).await;
        let folded = drawn(&mut client, &mut view, CALL, None).await;

        rig.draw(&client, CALL, Some(1)).await;
        let open = drawn(&mut client, &mut view, CALL, folded.clone()).await;
        assert_eq!(open.as_deref(), Some(UNFOLDED));
        let (_, late) = rig.attach().await;
        assert_eq!(row(&late.root, CALL), open);

        rig.draw(&client, CALL, Some(1)).await;
        assert_eq!(drawn(&mut client, &mut view, CALL, open).await, folded);
    }

    /// A plugin's tool, whose header comes from its own thread, or never.
    #[derive(Clone, Copy)]
    struct Plugin {
        answers: bool,
    }

    impl Tool for Plugin {
        fn name(&self) -> &str {
            TOOL
        }

        fn description(&self, _ctx: &DescriptionContext) -> Cow<'_, str> {
            TOOL.into()
        }

        fn schema(&self) -> Value {
            json!({ "type": "object" })
        }

        fn parse(&self, _input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
            Ok(Box::new(*self))
        }
    }

    impl ToolInvocation for Plugin {
        fn start_header(&self) -> HeaderFuture {
            let answers = self.answers;
            HeaderFuture::Pending {
                fallback: Arc::from(TOOL),
                fut: Box::pin(async move {
                    if !answers {
                        pending::<()>().await;
                    }
                    HeaderResult::plain(HEADER.into())
                }),
            }
        }

        fn execute<'a>(self: Box<Self>, _ctx: &'a ToolContext) -> ExecFuture<'a> {
            Box::pin(ready(ToolExecResult::from(Ok(plain(SAID)))))
        }
    }

    /// The newest are, and all share one wait, so a plugin that hangs holds up no open for long.
    #[test_case(true, HEADER ; "by_its_plugin")]
    #[test_case(false, TOOL ; "by_its_tool_when_the_plugin_hangs")]
    #[tokio::test(start_paused = true)]
    async fn a_call_of_an_earlier_turn_is_named(answers: bool, name: &str) {
        let registry = ToolRegistry::new();
        let source = ToolSource {
            plugin: Arc::from(TOOL),
        };
        registry
            .register(Arc::new(Plugin { answers }), source)
            .unwrap();
        let stored = many(NAMED_CALLS + 1, None, 0);
        let before = Instant::now();

        let told = told(
            &stored,
            stored.messages(),
            &registry,
            |_| None,
            Some(usize::MAX),
        )
        .await;

        assert!(before.elapsed() <= 2 * HEADERS_WAIT);
        let names = told.iter().map(|told| match &told.event {
            SessionEvent::ToolCall { call } => call.summary.as_deref().unwrap(),
            other => panic!("{other:?}"),
        });
        let expected = [vec![name; NAMED_CALLS], vec![TOOL]].concat();
        assert_eq!(names.collect::<Vec<_>>(), expected);
    }

    /// `/tasks` lists those before anybody saw their rows. Any other call is named once its
    /// row is seen.
    #[tokio::test]
    async fn without_a_budget_a_call_that_moved_is_named_at_once() {
        let registry = ToolRegistry::new();
        let source = ToolSource {
            plugin: Arc::from(TOOL),
        };
        registry
            .register(Arc::new(Plugin { answers: true }), source)
            .unwrap();
        let state = TempDir::new().unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let provider = ScriptedProvider::new(Vec::new());
        let stack = ScriptedStack::with_registry(provider, Arc::new(registry));
        let host = LocalHost::new(HostParams {
            is_tui: true,
            ..HostParams::new(Arc::new(stack), storage)
        });
        let ids = [CALL, MOVED];
        let calls = ids.map(|id| ContentBlock::tool_use(id, TOOL, json!({})));
        let results = ids.map(|id| ContentBlock::tool_result(id, RECEIPT, false));
        let mut stored = StoredSession::new(MODEL, ROOT);
        stored.push_message(Message {
            role: Role::Assistant,
            content: calls.to_vec(),
            ..Message::default()
        });
        stored.push_message(Message {
            content: results.to_vec(),
            receipts: vec![MOVED.into()],
            ..Message::default()
        });
        let rig = Rig::on(Arc::new(host), state, stored).await;

        let (mut client, mut view) = rig.attach().await;
        while call(&view.root, MOVED).summary.as_deref() != Some(HEADER) {
            follow(&mut client, &mut view, |_| true).await;
        }

        assert_eq!(call(&view.root, CALL).summary.as_deref(), Some(TOOL));
    }
}
