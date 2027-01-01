//! All of the fold on screen, in a tab that opens or that missed what led there.

use std::collections::HashSet;
use std::mem;
use std::slice;

use maki_protocol::{
    CallState, RunEnd, RunOutcome, RunRecord, Seq, Sequenced, SessionEvent, SessionId, SessionView,
    Subagent, ToolCall, ToolCallId,
};

use super::calls::{EndOutput, left_its_receipt, row_of, whole};
use super::session_events::note_cut;
use super::shell::{show_again, with_shells};
use super::tasks::TaskOutcome;
use super::{App, MAIN_CHAT};
use crate::agent::QueuedMessage;
use crate::agent::shared_queue::is_told;
use crate::chat::{Chat, DONE_TEXT, history_to_display};
use crate::components::{BackgroundOutcome, DisplayMessage, DisplayRole, Overlay};

/// Why `run` failed, if it did.
fn failure_of(run: &RunRecord) -> Option<&str> {
    match &run.ended.as_ref()?.outcome {
        RunOutcome::Error(failure) => Some(&failure.message),
        RunOutcome::Done { .. } => None,
    }
}

impl App {
    /// The end of the last run of `view`, if the tab was in one that it never saw end.
    pub(crate) fn missed_end(&self, view: &SessionView) -> Option<Sequenced> {
        let open = self.open_run().map(|open| &open.run);
        let is_missed = |record: &RunRecord| {
            let is_awaited = open == Some(&record.run) || self.queue.has_any(record.cause.items());
            record.ended.is_some() && is_awaited
        };
        let runs = &view.root.runs;
        let last = runs.last().filter(|_| runs.iter().any(is_missed))?;
        let RunEnd { outcome, spent } = last.ended.clone()?;
        Some(Sequenced {
            seq: Seq(0),
            origin: None,
            by: None,
            event: SessionEvent::RunEnded {
                run: last.run.clone(),
                outcome,
                spent,
            },
        })
    }

    /// The host told its fold in place of events the tab never got, so all of it goes on
    /// screen from that.
    pub(crate) fn resync(&mut self, view: Box<SessionView>) {
        let missed_end = self.missed_end(&view).is_some();
        let before = mem::replace(&mut self.view, *view);
        for (call, part) in self.view.forgotten.clone() {
            self.drop_forgotten(&call, part.as_deref());
        }
        #[cfg(test)]
        self.refresh();
        self.resync_run(&before, missed_end);
        self.redraw();
        self.resync_subagents(&before);
        self.resync_moved_calls(None, &before);
        let on_the_turn: Vec<String> = self.chat_index.keys().cloned().collect();
        for call in on_the_turn {
            self.finish_turn_subagent(&ToolCallId(call));
        }
        self.show_all();
        // What the host knows no more is over, though its bubble stays.
        self.queue.tab.end_unnamed(&self.view);
        self.settle_status();
        self.follow_config();
    }

    /// All of the session that is no row of a thread.
    fn show_all(&mut self) {
        self.show_folder();
        self.show_models();
        self.show_spend();
        self.show_context();
        self.mcp_picker.show(&self.view);
        self.offer_commands();
        if self.permissions_picker.list.is_open() {
            // A host that restarted tells no rules until somebody asks.
            self.open_permissions();
        }
        self.show_logins(|_, _| true);
        self.follow_plan_file();
        self.follow_plan_offer();
        self.remake_host_windows();
        self.follow_asks(|_| true);
    }

    /// The run of the session, and what became of the prompts and the rewind of the tab.
    fn resync_run(&mut self, before: &SessionView, missed_end: bool) {
        let running = self.open_run().map(|record| record.cause.items().to_vec());
        let is_open = running.is_some();
        let running = running.unwrap_or_default();
        self.queue.forget_drawn_ahead();
        let is_cut = self.queue.tab.is_cut(&running);
        for item in &running {
            if !is_told(&self.view, item) && self.queue.is_unheard(item, &self.view) {
                break;
            }
            // One the user stopped as it waited in the panel gets no bubble any more. The rest
            // is drawn with all there is.
            if !is_cut || !self.queue.has_any(slice::from_ref(item)) {
                let _ = self.queue.draw(item, &self.view);
            }
        }
        // The fold knows of none, and the next word of the run may take long.
        self.retry_info = None;
        self.resync_rewind(before);
        let last = self.view.root.runs.last();
        let last = last.map(|record| (record.run.clone(), record.cause.items().to_vec()));
        let known = before.root.runs.last().map(|record| &record.run);
        // One the tab was in already stays cut, or not.
        if let Some((run, items)) = last
            && (is_open || missed_end)
            && known != Some(&run)
        {
            self.enter_run(&items);
        }
        // No run that ended in the gap needs its names from here on.
        self.queue.tab.resync(&self.view);
        if is_open && !self.root_cut {
            self.run_began();
            // Their rows are drawn anew anyway.
            let _ = self.queue.tab.hold_back(&running);
        }
    }

    /// The word of its cut may be in the gap, and what it took is in the fold from `before`.
    fn resync_rewind(&mut self, before: &SessionView) {
        let Some(asked) = &mut self.pending_rewind else {
            return;
        };
        asked.is_resynced = true;
        let transcript = &before.root.transcript;
        let mut ids = transcript.iter().map(|told| &told.id);
        if let Some(keep) = ids.position(|id| *id == asked.cursor.message) {
            note_cut(&mut self.pending_rewind, transcript, keep);
        }
        self.settle_rewind();
    }

    /// If the host took the rewind the tab waits on and a rebuilt catch-up swallowed the
    /// word of its cut, the fold has no more what the tab goes back to.
    pub(super) fn settle_rewind(&mut self) {
        let asked = self.pending_rewind.as_ref();
        let Some(asked) = asked.filter(|it| it.is_resynced && it.is_taken) else {
            return;
        };
        let transcript = &self.view.root.transcript;
        if !transcript
            .iter()
            .any(|told| told.id == asked.cursor.message)
        {
            // The host cuts between runs, so one that is open came after. The tab is in it
            // already, unless Esc cut it.
            let is_open = self.open_run().is_some();
            let was_cut = self.root_cut;
            self.rewound();
            if is_open {
                self.root_cut = was_cut;
                if !was_cut {
                    self.run_began();
                }
            }
            self.redraw();
        }
    }

    /// The main chat from the fold: a client cut the session, or the tab missed what
    /// changed.
    pub(crate) fn redraw(&mut self) {
        let (scroll, is_pinned) = {
            let chat = self.main_chat();
            (chat.scroll_pos(), chat.auto_scroll())
        };
        self.draw_thread(MAIN_CHAT, None);
        // No message has the plan, so it goes on screen again once it is offered.
        self.shown_plan = None;
        self.show_untold_prompts();
        self.show_sent_lines();
        let chat = self.main_chat();
        chat.restore_scroll(scroll, is_pinned);
        chat.request_restores();
    }

    /// The prompts on screen that the transcript does not hold yet, below it.
    pub(super) fn show_untold_prompts(&mut self) {
        let running = self
            .open_run()
            .map_or(&[][..], |record| record.cause.items());
        let mut untold = self.queue.drawn(&self.view);
        untold.retain(|(item, _)| !is_told(&self.view, item));
        // In the order the run has them, which need not be the one sent.
        untold.sort_by_key(|(item, _)| {
            let at = running.iter().position(|running| running == item);
            at.unwrap_or(running.len())
        });
        let untold: Vec<QueuedMessage> = untold.into_iter().map(|(_, bubble)| bubble).collect();
        for QueuedMessage { text, images } in untold {
            self.main_chat().show_user_message(text, images);
        }
    }

    fn resync_subagents(&mut self, before: &SessionView) {
        // One the fold has no more went with its host. The next host tells of it under
        // another id, or nothing will say how it ended.
        for (child, Subagent { origin, .. }) in &before.subagents {
            if !self.view.subagents.contains_key(child)
                && let Some(idx) = self.chat_of_subagent(origin)
            {
                let call = &origin.parent_tool_call;
                let ended = self.view.tasks_of(call).find_map(|it| it.ended.clone());
                self.finish_subagent(idx, ended.as_ref());
            }
        }
        let mut children: Vec<(u64, SessionId)> = self
            .view
            .subagents
            .iter()
            .map(|(child, subagent)| (subagent.started_at, child.clone()))
            .collect();
        children.sort_unstable();
        for (_, child) in children {
            // One the tab knew without a chat was of a run it had left.
            let is_left = before.subagents.contains_key(&child);
            let Some(idx) = self.follow_subagent(&child, is_left) else {
                continue;
            };
            if self.chats[idx].is_finished() {
                continue;
            }
            self.draw_thread(idx, Some(&child));
            // What the plugins hold of the old rows is unfolded as the user left it. Asked
            // for once the chat is seen, as when a session loads.
            self.chats[idx].defer_restores();
            self.resync_moved_calls(Some(&child), before);
            let ended = self.view.subagents.get(&child);
            let ended = ended.and_then(|subagent| subagent.ended.clone());
            self.end_subagent(idx, ended.as_ref());
        }
    }

    /// The tabs of the calls `child` moved, or the session itself.
    fn resync_moved_calls(&mut self, child: Option<&SessionId>, before: &SessionView) {
        let known = child.map_or(Some(&before.root), |child| before.children.get(child));
        let thread = child.map_or(Some(&self.view.root), |child| self.view.children.get(child));
        let moved: Vec<CallState> = thread
            .into_iter()
            .flat_map(|thread| thread.calls.values())
            .filter(|state| state.call.moved_at.is_some())
            .cloned()
            .collect();
        let idx = child.map_or(Some(MAIN_CHAT), |child| {
            let subagent = self.view.subagents.get(child)?;
            self.chat_of_subagent(&subagent.origin)
        });
        let Some(idx) = idx else {
            return;
        };
        // One that ended and that a cut then took out of the transcript is in the
        // fold no more, and nothing will say how it ended.
        let is_running =
            |state: &&CallState| state.call.moved_at.is_some() && state.call.ended_at.is_none();
        let before = known.into_iter().flat_map(|thread| thread.calls.values());
        for state in before.filter(is_running) {
            let id = &state.call.id.0;
            if self.call_in(child, id).is_none()
                && let Some(tab) = self.tab_of_call(child, id)
                && !self.chats[tab].is_finished()
            {
                self.chats[tab].mark_finished(TaskOutcome::Unknown, DONE_TEXT);
                self.set_badge_outcome(tab, BackgroundOutcome::Done);
            }
        }
        let is_receipt = |call: &ToolCall| {
            let thread = child.map_or(Some(&self.view.root), |child| self.view.children.get(child));
            thread.is_some_and(|thread| left_its_receipt(thread, call))
        };
        let receipts: HashSet<ToolCallId> = moved
            .iter()
            .filter(|state| is_receipt(&state.call))
            .map(|state| state.call.id.clone())
            .collect();
        for state in moved {
            let id = &state.call.id;
            let known = known.and_then(|thread| thread.calls.get(id));
            // One that moved and ended unheard left its result.
            let is_news = known.is_none_or(|known| known.call.moved_at.is_none());
            let left = if is_news && state.call.ended_at.is_some() {
                Some(match receipts.contains(id) {
                    true => EndOutput::Receipt,
                    false => EndOutput::Result,
                })
            } else {
                EndOutput::of(known, &state.call)
            };
            self.follow_call(idx, child, &state.call, left);
            match &state.body {
                Some(body) => self.moved_body(child, id, &whole(body)),
                None => {
                    if let Some(tab) = self.tab_of_call(child, &id.0) {
                        self.chats[tab].defer_restores();
                    }
                }
            }
            for (part, body) in &state.part_bodies {
                self.sync_parts(child, &id.0, Some((part, &whole(body))));
            }
        }
    }

    /// The rows of a thread from its fold: the transcript, then what its calls
    /// show beyond it, then what no message holds yet.
    fn draw_thread(&mut self, idx: usize, child: Option<&SessionId>) {
        let view = &self.view;
        let thread = match child {
            None => &view.root,
            Some(child) => match view.children.get(child) {
                Some(thread) => thread,
                None => return,
            },
        };
        let shells = match child {
            None => &view.shells[..],
            Some(_) => &[],
        };
        let call_row = |id: &str| {
            let state = thread.calls.get(&ToolCallId(id.to_owned()))?;
            Some(row_of(view, child, state))
        };
        let mut rows = history_to_display(
            &with_shells(&thread.transcript, shells),
            call_row,
            &self.ui_config.tool_output_lines,
            self.ui_config.clock_format,
        );
        let chat = &mut self.chats[idx];
        if let Some(subagent) = child.and_then(|child| view.subagents.get(child)) {
            if let (true, Some(prompt)) = (rows.is_empty(), &subagent.prompt) {
                rows.push(DisplayMessage::new(DisplayRole::User, prompt.clone()));
            }
            // The tab of a moved call opens with its row.
            let call = &subagent.origin.parent_tool_call.0;
            let head = Some(&*chat).filter(|chat| chat.opens_with_tool(call));
            rows.splice(..0, head.and_then(|chat| chat.tool_message(call)));
        }
        let named: HashSet<String> = rows
            .iter()
            .filter_map(|row| match &row.role {
                DisplayRole::Tool(tool) => Some(tool.id.clone()),
                _ => None,
            })
            .collect();
        let badges = chat.background_badges();
        chat.redraw(rows);
        for badge in badges {
            let id = ToolCallId(badge.id.clone());
            if !thread.calls.contains_key(&id) {
                chat.set_tool_background(&id.0, badge);
            }
        }
        let draw_body = |chat: &mut Chat, state: &CallState| {
            if let Some(body) = &state.body {
                chat.tool_body(&state.call.id.0, &whole(body));
            }
        };
        let calls = thread.calls.values();
        let (named, unnamed): (Vec<_>, Vec<_>) =
            calls.partition(|state| named.contains(&state.call.id.0));
        for state in named {
            draw_body(chat, state);
        }
        let is_cut = child.is_none() && self.root_cut;
        for streaming in thread.streaming.iter().filter(|_| !is_cut) {
            for chunk in &streaming.chunks {
                chat.draw(&SessionEvent::MessageChunk {
                    message: streaming.id.clone(),
                    kind: chunk.kind.clone(),
                    delta: chunk.text.clone(),
                });
            }
        }
        chat.reveal();
        for state in unnamed.into_iter().filter(|_| !is_cut) {
            chat.tool_call(row_of(view, child, state));
            draw_body(chat, state);
        }
        if is_cut {
            chat.cancel_in_progress();
        }
        for shell in shells {
            show_again(chat, shell);
        }
        let last = thread.runs.last().filter(|run| match child {
            // A cut that took any prompt of it along took the newest. No fold says whether one
            // took a run without a prompt.
            None => run
                .cause
                .items()
                .last()
                .is_some_and(|item| is_told(view, item)),
            // A subagent of the turn has its failure from its call.
            Some(_) => chat.plugin.is_some(),
        });
        if let Some(message) = last.and_then(failure_of).map(str::to_owned) {
            self.show_failure(idx, message);
        }
    }

    /// The row of a run that failed, which no message is about. The end of one that the tab
    /// missed comes behind the fold that has it.
    pub(super) fn show_failure(&mut self, idx: usize, message: String) {
        let message = match idx {
            MAIN_CHAT => self.name_login_host(message),
            _ => message,
        };
        self.chats[idx].show_error(&message);
    }
}
