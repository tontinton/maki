//! The chats of subagents, from the fold.

use std::sync::Arc;

use maki_protocol::{Origin, SessionId, Subagent, SubagentEnd, ToolCall, ToolCallId, ToolStatus};

use super::calls::is_open;
use super::tasks::{TaskOutcome, TaskParent, tool_owner};
use super::{App, MAIN_CHAT};
use crate::chat::{DONE_TEXT, ERROR_TEXT};
use crate::components::BackgroundOutcome;
use crate::components::usage_modal::billed;

impl App {
    /// Only a call of the session opens a subagent, and its tab is the
    /// subagent's chat.
    pub(super) fn chat_of_subagent(&self, origin: &Origin) -> Option<usize> {
        self.tab_of_call(None, &origin.parent_tool_call.0)
    }

    /// Whether the chat still hears its subagent: the turn runs it, or it is
    /// a task off the turn. What a turn's sweep ended says no more.
    pub(super) fn follows_chat(&self, idx: usize) -> bool {
        let chat = &self.chats[idx];
        chat.plugin.is_some()
            || chat
                .task_id()
                .is_some_and(|id| self.chat_index.get(&**id) == Some(&idx))
    }

    /// What the subagent `child` is at and what it took, in its chat `idx` and on the row of
    /// the call that opened it.
    pub(super) fn show_subagent(&mut self, idx: usize, child: &SessionId) {
        let Some(subagent) = self.view.subagents.get(child) else {
            return;
        };
        let thread = self.view.children.get(child);
        let spent = thread.map(|thread| billed(&thread.totals));
        let spent = spent.unwrap_or_default();
        let chat = &mut self.chats[idx];
        chat.idle = chat.plugin.is_some() && self.view.is_quiet(subagent);
        chat.cost = spent.cost;
        chat.list_cost = spent.subsidised_list_cost;
        if let Some(size) = subagent.context_tokens {
            chat.context_size = size;
        }
        let call = subagent.origin.parent_tool_call.clone();
        self.draw_call(MAIN_CHAT, None, &call);
    }

    /// The result of a call that stayed on the turn is the verdict on the
    /// subagent it ran.
    pub(super) fn finish_turn_subagent(&mut self, call: &ToolCallId) {
        let state = self.view.root.calls.get(call);
        let Some((state, &idx)) = state.zip(self.chat_index.get(&call.0)) else {
            return;
        };
        let (outcome, text) = match state.call.status {
            ToolStatus::Done => (TaskOutcome::Done, DONE_TEXT),
            ToolStatus::Error | ToolStatus::Cancelled | ToolStatus::Lost => {
                (TaskOutcome::Error, ERROR_TEXT)
            }
            _ => return,
        };
        let subagents = self.view.tasks_of(call);
        let why = subagents.filter_map(|subagent| subagent.ended.as_ref()?.error.as_deref());
        match why.last() {
            Some(error) => self.chats[idx].mark_finished(TaskOutcome::Error, error),
            None => self.chats[idx].mark_finished(outcome, text),
        }
    }

    /// What the session says of a subagent: that it opened, or more of what it
    /// runs with. Returns its chat, `None` for one the tab does not follow.
    /// `is_left` is for one of a run that was cut or is over, which gets no
    /// chat, unless it is off the turn anyway.
    pub(super) fn follow_subagent(&mut self, child: &SessionId, is_left: bool) -> Option<usize> {
        let subagent = self.view.subagents.get(child).cloned()?;
        let id = subagent.origin.parent_tool_call.0.as_str();
        if self.deleted_tasks.contains(id) {
            return None;
        }
        let known = self.chat_of_subagent(&subagent.origin);
        let idx = known.or_else(|| self.open_subagent(&subagent, is_left))?;
        if let Some(plugin) = self.moved_with(&subagent) {
            self.adopt_subagent(idx, &plugin);
        }
        if !self.follows_chat(idx) {
            return None;
        }
        self.show_inbox(idx, child);
        // Its name and model go on the row of the call that opened it too.
        self.show_subagent(idx, child);
        let chat = &mut self.chats[idx];
        if chat.mirrors_body {
            chat.taken_by_subagent(id);
        }
        chat.takes_input(&subagent);
        if chat.parent.is_none() {
            chat.parent = subagent
                .parent_call
                .as_ref()
                .map(|call| TaskParent::Started(Arc::from(call.0.as_str())));
        }
        if !chat.is_finished() {
            if chat.model_id.is_none() {
                chat.model_id.clone_from(&subagent.model);
            }
            if let Some(prompt) = &subagent.prompt
                && !chat.has_user_message()
            {
                chat.push_user_message(prompt);
            }
        }
        Some(idx)
    }

    /// The chat of a subagent whose call has no tab yet.
    fn open_subagent(&mut self, subagent: &Subagent, is_left: bool) -> Option<usize> {
        let id = subagent.origin.parent_tool_call.0.as_str();
        let is_plugin_session = self.view.is_plugin_session(&subagent.origin.child);
        if is_left && !is_plugin_session && self.moved_with(subagent).is_none() {
            return None;
        }
        // Of an earlier process, whose plugin had it off every turn.
        let is_its_plugins = subagent.ended.is_some() && self.calls_of(subagent).next().is_none();
        let plugin = subagent.plugin.as_deref();
        let plugin = plugin.filter(|_| is_plugin_session || is_its_plugins);
        let mut chat = self.new_chat(Some(id), subagent.name.clone());
        let idx = self.chats.len();
        if let Some(plugin) = plugin {
            chat.plugin = Some(Arc::from(plugin));
        } else {
            self.chat_index.insert(id.to_owned(), idx);
        }
        self.chats.push(chat);
        Some(idx)
    }

    /// The calls of the session a subagent runs under.
    fn calls_of(&self, subagent: &Subagent) -> impl Iterator<Item = &ToolCall> {
        let under = [
            self.view.root.calls.get(&subagent.origin.parent_tool_call),
            subagent
                .parent_call
                .as_ref()
                .and_then(|call| self.view.root.calls.get(call)),
        ];
        under.into_iter().flatten().map(|state| &state.call)
    }

    /// Whether a call the subagent `child` runs under is over. What a run the
    /// tab left started can still speak once the next one began.
    pub(super) fn outlives_its_call(&self, child: &SessionId) -> bool {
        let subagent = self.view.subagents.get(child);
        subagent.is_some_and(|it| self.calls_of(it).any(|call| !is_open(call)))
    }

    /// The plugin a subagent answers to since the call it runs under moved.
    fn moved_with(&self, subagent: &Subagent) -> Option<Arc<str>> {
        let moved = self
            .calls_of(subagent)
            .find(|call| call.moved_at.is_some())?;
        Some(match &subagent.plugin {
            Some(plugin) => Arc::from(plugin.as_str()),
            None => tool_owner(&Arc::from(moved.tool.as_str())),
        })
    }

    /// The subagents of a call that moved go on with it, one that is quiet
    /// just as well, or the turn's end would take it down.
    pub(super) fn adopt_subagents_of(&mut self, call: &ToolCallId) {
        let started: Vec<Subagent> = self
            .view
            .subagents
            .values()
            .filter(|subagent| {
                subagent.origin.parent_tool_call == *call
                    || subagent.parent_call.as_ref() == Some(call)
            })
            .cloned()
            .collect();
        for subagent in started {
            if let Some(idx) = self.chat_of_subagent(&subagent.origin)
                && let Some(plugin) = self.moved_with(&subagent)
            {
                self.adopt_subagent(idx, &plugin);
                self.show_subagent(idx, &subagent.origin.child);
                self.end_subagent(idx, subagent.ended.as_ref());
            }
        }
    }

    /// Its session closed, which carries no verdict unless its plugin reported
    /// an error: the result of the call it ran under can still refine it. If Esc
    /// already ended the task, its `Cancelled` stays. A close mid-prompt leaves
    /// tools without a result, and nothing after this would settle them.
    pub(super) fn end_subagent(&mut self, idx: usize, ended: Option<&SubagentEnd>) {
        if ended.is_some() {
            self.finish_subagent(idx, ended);
        }
    }

    pub(super) fn finish_subagent(&mut self, idx: usize, ended: Option<&SubagentEnd>) {
        let chat = &mut self.chats[idx];
        let is_off_the_turn = chat.plugin.is_some();
        if is_off_the_turn {
            chat.cancel_in_progress();
        }
        if chat.is_finished() {
            return;
        }
        match ended.and_then(|ended| ended.error.as_deref()) {
            Some(error) => chat.mark_finished(TaskOutcome::Error, error),
            None => chat.mark_finished(TaskOutcome::Unknown, DONE_TEXT),
        }
        let badge = match chat.finish_outcome() {
            Some(TaskOutcome::Error) => BackgroundOutcome::Error,
            _ => BackgroundOutcome::Done,
        };
        if is_off_the_turn {
            self.set_badge_outcome(idx, badge);
        }
    }
}
