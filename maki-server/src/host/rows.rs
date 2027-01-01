//! The rows of finished calls, which their plugins draw again when a client asks: one that came
//! into view, one in the colors of another theme, or one the user clicked. What comes of it
//! goes to the log like the body of a running call, so every client has it, a late one too.

use std::collections::HashMap;
use std::sync::Arc;

use maki_agent::tools::ToolRegistry;
use maki_agent::{AgentEvent, BufferSnapshot, Envelope, EventSender, SnapshotLine, ToolOutput};
use maki_config::ToolOutputLines;
use maki_lua::{RestoreItem, RestoreReason};
use maki_protocol::{
    CallBody, CallState, Origin, SessionEvent, SessionId, SessionView, ToolBodyPatch, ToolCall,
    ToolCallId, ToolStatus,
};
use maki_storage::id::SessionRef;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::lua::LuaHost;
use crate::persist::Recorder;
use crate::projection::{Projected, header_line, is_open, saturate};

/// The calls that moved whose plugins are asked to name them as a session opens. Any older one
/// goes by its tool until its row is seen: all plugins share one thread, which thousands of
/// names would keep busy.
const NAMED_CALLS: usize = 200;

/// The row a client asks for, see [`Command::DrawCall`].
///
/// [`Command::DrawCall`]: maki_protocol::Command::DrawCall
pub(super) struct Asked {
    pub(super) call: ToolCallId,
    pub(super) child: Option<SessionId>,
    pub(super) click: Option<u32>,
}

pub(super) struct Rows {
    /// `None` on a host without plugins, where every row stays plain.
    lua: Option<LuaHost>,
    registry: Arc<ToolRegistry>,
    tool_output_lines: ToolOutputLines,
    /// The lines the user clicked since a call ended, oldest first. Its plugin plays them
    /// again on what it draws, so a row stays unfolded.
    clicks: HashMap<(Option<SessionId>, ToolCallId), Vec<usize>>,
    /// The threads asked about. A drawing comes back under the place of its own in here, as
    /// two threads can use one call id.
    threads: Vec<Option<Origin>>,
    draws: UnboundedSender<Envelope>,
    drawn: UnboundedReceiver<Envelope>,
}

impl Rows {
    pub(super) fn new(
        lua: Option<LuaHost>,
        registry: Arc<ToolRegistry>,
        tool_output_lines: ToolOutputLines,
    ) -> Self {
        let (draws, drawn) = unbounded_channel();
        Self {
            lua,
            registry,
            tool_output_lines,
            clicks: HashMap::new(),
            threads: Vec::new(),
            draws,
            drawn,
        }
    }

    /// The plugin that registered `tool`, or the tool itself if none did.
    pub(super) fn owner_of(&self, tool: &str) -> String {
        let known = self.registry.get(tool);
        known.map_or_else(|| tool.to_owned(), |it| it.source.plugin.to_string())
    }

    /// Never waits for a plugin. A row nobody draws stays as it is.
    pub(super) fn ask(
        &mut self,
        Asked { call, child, click }: Asked,
        session: SessionRef,
        view: &SessionView,
        saved: &Recorder,
    ) {
        let Some(lua) = self.lua.clone() else {
            return;
        };
        let origin = match &child {
            None => None,
            Some(child) => match view.subagents.get(child) {
                Some(subagent) => Some(subagent.origin.clone()),
                None => return,
            },
        };
        let thread = view.thread(origin.as_ref());
        let Some(state) = thread.and_then(|thread| thread.calls.get(&call)) else {
            return;
        };
        let is_over = !is_at_work(&state.call);
        let click = click.map(|row| row as usize);
        let clicks = (child, call.clone());
        if let Some(row) = click.filter(|_| is_over) {
            self.clicks.entry(clicks.clone()).or_default().push(row);
        }
        let clicks = self.clicks.get(&clicks).cloned().unwrap_or_default();
        let events = self.events_of(origin.as_ref());
        let item = is_over
            .then(|| self.item(state, origin.as_ref(), clicks, session.clone(), saved))
            .flatten();
        match (click, item) {
            (Some(row), item) => lua.click(session.id(), &call, row, events, item),
            (None, Some(item)) => lua.restore(item, events),
            (None, None) if is_over => self.ask_header(&state.call, events),
            (None, None) => {}
        }
    }

    /// Has the plugins say what the calls of `earlier` that moved are about. Their tabs are
    /// listed by it before anybody sees a row of them. Any other call is asked about with
    /// its row, see [`Self::ask`].
    pub(super) fn ask_moved(&mut self, earlier: &[Projected]) {
        let unnamed = earlier.iter().filter_map(|told| match &told.event {
            SessionEvent::ToolCall { call }
                if call.moved_at.is_some() && call.summary.as_ref() == Some(&call.tool) =>
            {
                Some((call, told.origin.as_ref()))
            }
            _ => None,
        });
        for (call, origin) in unnamed.take(NAMED_CALLS) {
            let events = self.events_of(origin);
            self.ask_header(call, events);
        }
    }

    /// Resolves with something a plugin drew, for [`Self::news`].
    pub(super) async fn drawn(&mut self) -> Option<Envelope> {
        self.drawn.recv().await
    }

    /// What `drawing` changes of `view`. `None` for one that changes nothing, and for a call
    /// that is at work again or gone. The first streams its body itself.
    pub(super) fn news(
        &self,
        Envelope { event, run_id, .. }: Envelope,
        view: &SessionView,
        saved: &Recorder,
    ) -> Option<Projected> {
        let origin = self.threads.get(usize::try_from(run_id).ok()?)?.clone();
        let calls = &view.thread(origin.as_ref())?.calls;
        let known = |id: String| {
            let state = calls.get(&ToolCallId(id))?;
            (!is_at_work(&state.call)).then_some(state)
        };
        let event = match event {
            AgentEvent::ToolSnapshot { id, snapshot, .. } => {
                body_event(known(id)?, &snapshot, saved)?
            }
            AgentEvent::ToolHeaderSnapshot { id, snapshot, .. } => {
                header_event(&known(id)?.call, &snapshot)?
            }
            _ => return None,
        };
        Some(Projected { origin, event })
    }

    fn events_of(&mut self, origin: Option<&Origin>) -> EventSender {
        let mut threads = self.threads.iter();
        let at = threads.position(|known| known.as_ref() == origin);
        let at = at.unwrap_or_else(|| {
            self.threads.push(origin.cloned());
            self.threads.len() - 1
        });
        EventSender::new(self.draws.clone(), at as u64)
    }

    /// `None` for an output the clients draw themselves, like a diff.
    fn item(
        &self,
        CallState { call, body, .. }: &CallState,
        origin: Option<&Origin>,
        clicks: Vec<usize>,
        session: SessionRef,
        saved: &Recorder,
    ) -> Option<RestoreItem> {
        let output = call.output.as_deref()?;
        if output.structured_display_text().is_some() {
            return None;
        }
        let task = origin.map(|origin| origin.parent_tool_call.0.as_str());
        // It has the state of the plugin, which no client gets.
        let late = saved.late_result(task, &call.id.0);
        let kept = late.or_else(|| stored(call, saved));
        Some(RestoreItem {
            tool: Arc::from(call.tool.as_str()),
            tool_use_id: call.id.0.clone(),
            output: output.as_text(),
            input: call.raw_input.as_deref()?.clone(),
            is_error: call.status != ToolStatus::Done,
            tool_output_lines: self.tool_output_lines,
            theme_gen: None,
            clicks,
            state: kept.and_then(|kept| kept.state().cloned()),
            session_id: Some(session),
            task_id: task.map(Arc::from),
            reason: match body {
                None => RestoreReason::Load,
                Some(_) => RestoreReason::Rerender,
            },
        })
    }

    /// The header of a row that clients draw is still for its plugin to say.
    fn ask_header(&self, call: &ToolCall, events: EventSender) {
        let Some(input) = call.raw_input.as_deref().filter(|_| call.header.is_none()) else {
            return;
        };
        let Some(header) = self.registry.start_header(&call.tool, input) else {
            return;
        };
        let id = call.id.0.clone();
        tokio::spawn(async move {
            let snapshot = header.await.into_snapshot();
            events.try_send(AgentEvent::ToolHeaderSnapshot {
                id,
                snapshot,
                theme_gen: None,
            });
        });
    }
}

fn is_at_work(call: &ToolCall) -> bool {
    call.backgrounded || is_open(call)
}

fn stored(call: &ToolCall, saved: &Recorder) -> Option<Arc<ToolOutput>> {
    let session = saved.session()?;
    session.tool_outputs().get(&call.id.0).cloned()
}

fn body_event(
    CallState { call, body, .. }: &CallState,
    drawn: &BufferSnapshot,
    saved: &Recorder,
) -> Option<SessionEvent> {
    // A call that moved and left no result has the receipt, which no row and no tab may pass
    // off as one.
    let has_receipt = call.moved_at.is_some()
        && match (stored(call, saved), &call.output) {
            (Some(receipt), Some(output)) => receipt.as_text() == output.as_text(),
            _ => matches!(call.status, ToolStatus::Cancelled | ToolStatus::Lost),
        };
    let shown = match has_receipt {
        true => drawn.head.min(drawn.lines.len()),
        false => drawn.lines.len(),
    };
    let (head, lines) = (saturate(drawn.head), &drawn.lines[..shown]);
    let is_known = |body: &CallBody| body.head == head && body.lines == lines;
    if body.as_ref().is_some_and(is_known) {
        return None;
    }
    Some(SessionEvent::ToolBody {
        call: call.id.clone(),
        body: ToolBodyPatch::Replace {
            head,
            lines: lines.to_vec(),
        },
    })
}

fn header_event(call: &ToolCall, drawn: &BufferSnapshot) -> Option<SessionEvent> {
    let summary = drawn.first_line_text();
    // One without a style is no more than the summary, and an upsert tells the output again.
    let is_styled = |line: &SnapshotLine| *line != SnapshotLine::plain(summary.clone());
    let header = header_line(drawn).filter(is_styled);
    let summary = Some(summary);
    if call.header == header && call.summary == summary {
        return None;
    }
    Some(SessionEvent::ToolCall {
        call: ToolCall {
            header,
            summary,
            ..call.clone()
        },
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use maki_agent::tools::test_support::{MOCK_HEADER, mock_tool};
    use maki_agent::tools::{ToolAudience, ToolSource};
    use maki_lua::EventHandle;

    use super::*;

    const DIFFS: &str = "diffs";

    /// Clients draw the body themselves, and only the plugin knows what the call is about.
    #[tokio::test]
    async fn a_diff_gets_its_header_from_its_plugin() {
        let registry = Arc::new(ToolRegistry::new());
        let source = ToolSource {
            plugin: Arc::from(DIFFS),
        };
        let tool = mock_tool(DIFFS, ToolAudience::all());
        registry.register(tool, source).unwrap();
        let lua = LuaHost::shared(EventHandle::disconnected_for_test());
        let mut rows = Rows::new(Some(lua), registry, ToolOutputLines::default());
        let id = ToolCallId(DIFFS.into());
        let call = ToolCall {
            id: id.clone(),
            tool: DIFFS.into(),
            status: ToolStatus::Done,
            summary: None,
            raw_input: Some(Arc::new(serde_json::json!({}))),
            annotation: None,
            allowed_by: None,
            written_path: None,
            backgrounded: false,
            parts: Vec::new(),
            output: Some(Arc::new(ToolOutput::Diff {
                path: DIFFS.into(),
                before: "old\n".into(),
                after: "new\n".into(),
                summary: String::new(),
            })),
            header: None,
            duration_ms: None,
            moved_at: None,
            ended_at: None,
        };
        let state = CallState {
            call,
            body: None,
            part_bodies: BTreeMap::new(),
            movable: false,
        };
        let mut view = SessionView::default();
        view.root.calls.insert(id.clone(), state);
        let asked = Asked {
            call: id,
            child: None,
            click: None,
        };
        let saved = Recorder::default();

        rows.ask(asked, SessionRef::generate(), &view, &saved);
        let drawing = rows.drawn().await.unwrap();
        let news = rows.news(drawing, &view, &saved).unwrap().event;

        let SessionEvent::ToolCall { call } = news else {
            panic!("{news:?}");
        };
        assert_eq!(call.summary.as_deref(), Some(MOCK_HEADER));
    }
}
