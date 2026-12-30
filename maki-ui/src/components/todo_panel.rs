//! The todo list of a session on another host, in the window and with the lifetime the
//! `todo_write` plugin gives it on this machine: up until a turn finishes with nothing left
//! to do on it.

use std::collections::HashMap;
use std::iter::once;
use std::mem;
use std::sync::Arc;

use maki_agent::tools::MAIN_TASK_ID;
use maki_agent::{SharedBuf, SnapshotLine, SnapshotSpan, SpanStyle};
use maki_lua::{Dimension, FloatConfig, Split, WinCommand};
use maki_protocol::{DoneReason, RunCause, RunOutcome, SessionEvent, SessionView, ThreadView};
use maki_providers::{Message, Role};
use ratatui::text::{Line, Span};
use serde_json::Value;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use crate::components::keybindings::key;
use crate::components::lua_float::FloatManager;
use crate::repaint::Dirty;
use crate::theme::style_by_name;

const TOOL: &str = "todo_write";
const BATCH: &str = "batch";
const BATCHED: &str = "tool_calls";
const NAME: &str = "tool";
const PARAMETERS: &str = "parameters";
/// GPT models put it before the name of a batched tool, and the plugin takes it off.
const FUNCTIONS_PREFIX: &str = "functions.";
const TODOS: &str = "todos";
const CONTENT: &str = "content";
const STATUS: &str = "status";
const TITLE: &str = " Todos ";
const HIDE_HINT: &str = "to hide";
/// Its place among the panels.
const ORDER: u16 = 10;
const BORDER_ROWS: usize = 2;
/// The mark and the style of what is done.
const DONE: (&str, &str) = ("[✓]", "todo_completed");
const CANCELLED: (&str, &str) = ("[x]", "todo_cancelled");

#[derive(Default)]
struct List {
    lines: Vec<SnapshotLine>,
    done: usize,
    cancelled: usize,
}

impl List {
    /// Nothing is pending or in progress. An empty list is not finished.
    fn is_finished(&self) -> bool {
        !self.lines.is_empty() && self.done + self.cancelled == self.lines.len()
    }
}

#[derive(Default)]
pub(crate) struct TodoPanel {
    /// The last list of each task.
    lists: HashMap<String, List>,
    /// The task on screen.
    task: String,
    /// Until toggled again.
    is_hidden: bool,
    is_stale: bool,
    /// Its window closes as this goes.
    window: Option<UnboundedSender<WinCommand>>,
}

impl TodoPanel {
    /// `event` is of `task`, a subagent or the session itself.
    pub(crate) fn follow(&mut self, task: &str, event: &SessionEvent) {
        match event {
            SessionEvent::MessageCommitted(told) => {
                if let Some(list) = list_in(&told.message) {
                    self.put(task, list);
                }
            }
            SessionEvent::RunEnded { outcome, .. }
                if task == MAIN_TASK_ID && is_normal_end(outcome) =>
            {
                self.lists.retain(|_, list| !list.is_finished());
                self.is_stale = true;
            }
            _ => {}
        }
    }

    /// The lists `view` leaves, which came anew. One with work left stays from turn to turn.
    /// A host that restarted tells no runs, and then nothing shows, as when the plugin
    /// starts anew.
    pub(crate) fn resync(&mut self, view: &SessionView) {
        self.lists.clear();
        self.is_stale = true;
        let mut newest_first = view.root.runs.iter().rev();
        let last_turn = newest_first.find(|run| !matches!(run.cause, RunCause::Compact { .. }));
        let Some(last_turn) = last_turn else {
            return;
        };
        let last_end = last_turn.ended.as_ref();
        let is_swept = last_end.is_some_and(|end| is_normal_end(&end.outcome));
        let mut subagents: Vec<_> = view.subagents.values().collect();
        // Two can share a task, and the one that still runs has the last word.
        subagents.sort_unstable_by_key(|it| (it.ended.is_none(), it.started_at));
        let children = subagents.into_iter().filter_map(|it| {
            let thread = view.children.get(&it.origin.child)?;
            let task = it.origin.parent_tool_call.0.as_str();
            Some((task, thread, it.ended.is_none()))
        });
        for (task, thread, runs) in once((MAIN_TASK_ID, &view.root, true)).chain(children) {
            if let Some(list) = list_left_in(thread, runs && !is_swept) {
                self.put(task, list);
            }
        }
    }

    fn put(&mut self, task: &str, list: List) {
        self.lists.insert(task.to_owned(), list);
        self.is_stale = true;
    }

    /// The list of the task on screen, unless it is empty.
    fn list(&self) -> Option<&List> {
        self.lists
            .get(&self.task)
            .filter(|list| !list.lines.is_empty())
    }

    /// `false` without a list to show or hide.
    pub(crate) fn toggle(&mut self) -> bool {
        let has_list = self.list().is_some();
        if has_list {
            self.is_hidden = !self.is_hidden;
            self.is_stale = true;
        }
        has_list
    }

    /// What the input box says of a list that is hidden.
    pub(crate) fn hint(&self) -> Option<Line<'static>> {
        let List { lines, done, .. } = self.list().filter(|_| self.is_hidden)?;
        Some(Line::from(vec![
            Span::styled(
                format!(" {done}/{} ", lines.len()),
                style_by_name("foreground"),
            ),
            Span::styled(key::PLAN_TOGGLE.label, style_by_name("keybind_key")),
            Span::raw(" "),
        ]))
    }

    /// Draws the list of `task`, whose chat is on screen, once it changed. Ahead of the tick
    /// of `floats`, which closes the window before.
    pub(crate) fn sync(&mut self, task: &str, floats: &mut FloatManager) -> Dirty {
        if self.task != task {
            task.clone_into(&mut self.task);
            self.is_stale = true;
        }
        if !mem::take(&mut self.is_stale) {
            return Dirty::NO;
        }
        self.window = None;
        let Some(List { lines, .. }) = self.list().filter(|_| !self.is_hidden) else {
            return Dirty::YES;
        };
        let height = u16::try_from(lines.len() + BORDER_ROWS).unwrap_or(u16::MAX);
        let config = FloatConfig {
            split: Split::Panel,
            height: Dimension::Abs(height),
            order: ORDER,
            title: TITLE.into(),
            footer: vec![(key::PLAN_TOGGLE.label.into(), HIDE_HINT.into())],
            ..FloatConfig::default()
        };
        let buf = Arc::new(SharedBuf::new());
        buf.set_lines(lines.clone());
        let (window, commands) = unbounded_channel();
        // Nobody listens to what happens in it.
        let (events, _) = unbounded_channel();
        floats.open(buf, config, false, events, commands);
        self.window = Some(window);
        Dirty::YES
    }
}

/// What the plugin hears as `finished`, and a compaction never ends with.
fn is_normal_end(outcome: &RunOutcome) -> bool {
    matches!(
        outcome,
        RunOutcome::Done {
            reason: DoneReason::EndTurn,
            ..
        }
    )
}

/// The one written last. A finished one counts only if this turn wrote it and
/// `keeps_finished`.
fn list_left_in(thread: &ThreadView, keeps_finished: bool) -> Option<List> {
    let mut is_of_the_turn = true;
    for told in thread.transcript.iter().rev() {
        if let Some(list) = list_in(&told.message) {
            let stays = !list.is_finished() || (is_of_the_turn && keeps_finished);
            return stays.then_some(list);
        }
        is_of_the_turn &= !is_prompt(&told.message);
    }
    None
}

fn is_prompt(message: &Message) -> bool {
    message.role == Role::User && !message.is_from_host() && message.user_text().is_some()
}

/// The todos a call of a `batch` writes. Its parameters are in a table of their own or
/// beside the name, as the plugin takes both.
fn batched(call: &Value) -> Option<&Value> {
    let name = call[NAME].as_str()?;
    if name.strip_prefix(FUNCTIONS_PREFIX).unwrap_or(name) != TOOL {
        return None;
    }
    let mut inputs = [&call[PARAMETERS], call].into_iter();
    inputs.find(|input| input[TODOS].is_array())
}

fn list_in(message: &Message) -> Option<List> {
    let inputs = message
        .tool_uses()
        .filter_map(|(_, name, input)| match name {
            TOOL => Some(input),
            BATCH => input[BATCHED].as_array()?.iter().rev().find_map(batched),
            _ => None,
        });
    let input = inputs.last()?;
    let mut list = List::default();
    for todo in input[TODOS].as_array().into_iter().flatten() {
        let (mark, style) = drawn(todo[STATUS].as_str().unwrap_or_default());
        let content = todo[CONTENT].as_str().unwrap_or_default();
        list.done += usize::from((mark, style) == DONE);
        list.cancelled += usize::from((mark, style) == CANCELLED);
        list.lines.push(SnapshotLine::from(vec![SnapshotSpan {
            text: format!("{mark} {content}"),
            style: SpanStyle::Named(style.into()),
        }]));
    }
    Some(list)
}

/// The mark and the style of a status, by the names the tool takes.
fn drawn(status: &str) -> (&'static str, &'static str) {
    match status {
        "completed" | "done" => DONE,
        "in_progress" => ("[•]", "todo_in_progress"),
        "cancelled" => CANCELLED,
        _ => ("[ ]", "todo_pending"),
    }
}
