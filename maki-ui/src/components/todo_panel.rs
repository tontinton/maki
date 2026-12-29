//! The todo list of a session on another host, in the window and with the lifetime the
//! `todo_write` plugin gives it on this machine: up while the turn runs that wrote it.

use std::collections::HashMap;
use std::mem;
use std::sync::Arc;

use maki_agent::tools::MAIN_TASK_ID;
use maki_agent::{SharedBuf, SnapshotLine, SnapshotSpan, SpanStyle};
use maki_lua::{Dimension, FloatConfig, Split, WinCommand};
use maki_protocol::{SessionEvent, SessionView, ThreadView};
use maki_providers::{Message, Role};
use ratatui::text::{Line, Span};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use crate::components::keybindings::key;
use crate::components::lua_float::FloatManager;
use crate::repaint::Dirty;
use crate::theme::style_by_name;

const TOOL: &str = "todo_write";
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

#[derive(Default)]
struct List {
    lines: Vec<SnapshotLine>,
    done: usize,
}

#[derive(Default)]
pub(crate) struct TodoPanel {
    /// The last list of each task of the turn.
    lists: HashMap<String, List>,
    /// The task on screen.
    task: String,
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
            SessionEvent::RunEnded { .. } if task == MAIN_TASK_ID => self.clear(),
            _ => {}
        }
    }

    /// The lists of the turn that runs in `view`, which came anew.
    pub(crate) fn resync(&mut self, view: &SessionView) {
        self.clear();
        let last_run = view.root.runs.last();
        if last_run.is_none_or(|run| run.ended.is_some()) {
            return;
        }
        let running = view.subagents.values().filter(|it| it.ended.is_none());
        let children = running.filter_map(|it| {
            let thread = view.children.get(&it.origin.child)?;
            Some((it.origin.parent_tool_call.0.as_str(), thread))
        });
        for (task, thread) in [(MAIN_TASK_ID, &view.root)].into_iter().chain(children) {
            if let Some(list) = list_of_the_turn(thread) {
                self.put(task, list);
            }
        }
    }

    fn put(&mut self, task: &str, list: List) {
        self.lists.insert(task.to_owned(), list);
        self.is_stale = true;
    }

    fn clear(&mut self) {
        self.lists.clear();
        self.is_hidden = false;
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
        let List { lines, done } = self.list().filter(|_| self.is_hidden)?;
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

/// The one written last since the prompt.
fn list_of_the_turn(thread: &ThreadView) -> Option<List> {
    let newest_first = thread.transcript.iter().rev().map(|told| &told.message);
    let mut turn = newest_first.take_while(|message| !is_prompt(message));
    turn.find_map(list_in)
}

fn is_prompt(message: &Message) -> bool {
    message.role == Role::User && !message.is_from_host() && message.user_text().is_some()
}

fn list_in(message: &Message) -> Option<List> {
    let calls = message.tool_uses().filter(|(_, name, _)| *name == TOOL);
    let (_, _, input) = calls.last()?;
    let mut list = List::default();
    for todo in input[TODOS].as_array().into_iter().flatten() {
        let (mark, style) = drawn(todo[STATUS].as_str().unwrap_or_default());
        let content = todo[CONTENT].as_str().unwrap_or_default();
        list.done += usize::from((mark, style) == DONE);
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
        "cancelled" => ("[x]", "todo_cancelled"),
        _ => ("[ ]", "todo_pending"),
    }
}
