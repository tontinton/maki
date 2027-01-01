//! Queue for messages typed while the agent is busy, and the subagent
//! inbox a message typed in a subagent's chat goes to instead.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use maki_agent::ImageSource;
use maki_lua::MoveOutcome;
use maki_protocol::{
    CommandKey, Cursor, DoneReason, PermissionRule, PromptInput, QueueItem as HostItem,
    QueueItemId, QueuedWork, RunCause, RunId, RunOutcome, RunRecord, SessionId, SessionView,
    ShellId, SubscriptionId, ToolCallId, UiInput, Unread,
};
use maki_server::persist::Waiting;
use tokio::sync::oneshot::{Receiver, channel};

use super::{Action, App, Status};

use crate::agent::DRAFT_GAP;
use crate::agent::shared_queue::{QueuedInput, TabQueue, Work};
use crate::components::ExitRequest;
use crate::components::queue_panel::QueueEntry;
use crate::theme;

pub(crate) use crate::agent::shared_queue::QueuedMessage;

pub(crate) const EMPTY_PROMPT_ERR: &str = "prompt is empty";
pub(crate) const NO_QUEUE_ERR: &str = "session cannot queue messages";
const COMMAND_KEPT_MSG: &str = "command not sent, no server or file has it now";
pub(crate) const SUBAGENT_REFUSED_PREFIX: &str = "Message not delivered, subagent ";

pub(crate) enum SubmitOutcome {
    Started(Vec<Action>),
    Queued,
    Rejected(&'static str),
}

#[derive(Default)]
pub(crate) struct MessageQueue {
    shared: Option<TabQueue>,
    /// The item the keyboard is on, since the rows above it move without the user.
    focus: Option<QueueItemId>,
    /// The prompts of other clients that are drawn ahead of their message. Until that is told
    /// the queue of the fold has what they say.
    drawn_ahead: HashSet<QueueItemId>,
}

impl MessageQueue {
    pub(crate) fn set_shared(&mut self, shared: TabQueue) {
        self.shared = Some(shared);
        self.drawn_ahead.clear();
    }

    /// `false` when there is no shared queue, so the prompt went nowhere.
    pub(crate) fn send(&self, queued: QueuedInput) -> bool {
        let sent = self.shared.as_ref().map(|shared| shared.push(queued));
        sent.is_some()
    }

    /// Whether the tab sent `queued`.
    pub(super) fn is_own(&self, queued: &HostItem) -> bool {
        let shared = self.shared.as_ref();
        shared.is_some_and(|shared| shared.is_own(queued.by.as_ref()))
    }

    /// See [`TabQueue::has_sent`].
    fn has_sent(&self, item: &QueueItemId) -> bool {
        let shared = self.shared.as_ref();
        shared.is_some_and(|shared| shared.has_sent(item))
    }

    /// Whether a run of `items` has something of this tab.
    pub(super) fn has_any(&self, items: &[QueueItemId]) -> bool {
        items.iter().any(|item| self.has_sent(item))
    }

    /// See [`TabQueue::is_cut`].
    pub(super) fn is_cut(&self, items: &[QueueItemId]) -> bool {
        let shared = self.shared.as_ref();
        shared.is_some_and(|shared| shared.is_cut(items))
    }

    /// The bubble a run brings with `item`, unless it is on screen already.
    pub(super) fn draw(&mut self, item: &QueueItemId, told: &SessionView) -> Option<QueuedMessage> {
        if self.has_sent(item) {
            return self.shared.as_ref()?.draw(item);
        }
        let message = said_elsewhere(item, told)?;
        let is_news = self.drawn_ahead.insert(item.clone());
        is_news.then_some(message)
    }

    /// The bubble of a prompt whose message a run commits, unless it is on screen. `text` is
    /// what the message says, and its images come with it.
    pub(super) fn draw_committed(
        &mut self,
        item: &QueueItemId,
        text: &str,
    ) -> Option<QueuedMessage> {
        if self.has_sent(item) {
            return self.shared.as_ref()?.draw(item);
        }
        let is_news = !self.drawn_ahead.remove(item);
        is_news.then(|| QueuedMessage {
            text: text.to_owned(),
            images: Vec::new(),
        })
    }

    /// Whether only its message says what the prompt `item` of another client is.
    pub(super) fn is_unheard(&self, item: &QueueItemId, told: &SessionView) -> bool {
        !self.has_sent(item) && said_elsewhere(item, told).is_none()
    }

    /// A run started without the prompts the tab drew as it sent them, or with
    /// others ahead of them. They wait in the panel until their turn, or their
    /// bubbles would sit above what comes first. Returns those bubbles.
    pub(super) fn hold_back(&self, running: &[QueueItemId]) -> Vec<QueuedMessage> {
        let shared = self.shared.as_ref();
        let held = shared.map(|shared| shared.hold_back(running, &self.drawn_ahead));
        held.unwrap_or_default()
    }

    /// The prompts on screen that may have no message in the transcript yet.
    pub(super) fn drawn(&self, told: &SessionView) -> Vec<(QueueItemId, QueuedMessage)> {
        let others = self.drawn_ahead.iter();
        let others = others.filter_map(|item| Some((item.clone(), said_elsewhere(item, told)?)));
        others.chain(self.own_drawn()).collect()
    }

    fn own_drawn(&self) -> Vec<(QueueItemId, QueuedMessage)> {
        let shared = self.shared.as_ref();
        shared.map(TabQueue::drawn).unwrap_or_default()
    }

    /// The prompts of the tab that a rewind asked for now takes along.
    pub(super) fn on_screen(&self) -> Vec<QueueItemId> {
        let drawn = self.own_drawn().into_iter();
        drawn.map(|(item, _)| item).collect()
    }

    /// See [`TabQueue::started`].
    pub(super) fn started(&self, items: &[QueueItemId]) {
        if let Some(shared) = &self.shared {
            shared.started(items);
        }
    }

    /// After a rebuilt catch-up, see [`TabQueue::resync`]. What another client sent goes with
    /// its run.
    pub(super) fn resync(
        &mut self,
        running: &[QueueItemId],
        is_over: impl Fn(&QueueItemId) -> bool,
    ) {
        self.drawn_ahead.clear();
        if let Some(shared) = &self.shared {
            shared.resync(running, is_over);
        }
    }

    /// See [`TabQueue::settled`].
    pub(crate) fn settled(&mut self, items: &[QueueItemId], told: &SessionView) {
        self.drawn_ahead.retain(|item| !items.contains(item));
        if let Some(shared) = &self.shared {
            shared.settled(items, told);
        }
    }

    /// Whether something waits for its run. Work started then would be drawn above it.
    pub(super) fn awaits_run(&self) -> bool {
        self.shared.as_ref().is_some_and(TabQueue::awaits_run)
    }

    /// The host cut the session, and `items` went with that.
    pub(super) fn rewound(&mut self, items: &[QueueItemId]) {
        self.focus = None;
        if let Some(shared) = &self.shared {
            shared.rewound(items);
        }
    }

    /// Esc, see [`TabQueue::cancel`]. What is on screen stays there until the host said how it
    /// ended. `stops_wake` if a result is about to start a run.
    pub(super) fn cancel(
        &mut self,
        shown: Option<&RunId>,
        of_plugins: Vec<QueueItemId>,
        stops_wake: bool,
    ) {
        self.focus = None;
        if let Some(shared) = &self.shared {
            if stops_wake {
                shared.stop_wake();
            }
            shared.cancel(shown, of_plugins);
        }
    }

    /// Every item whose end the screen has yet to hear, what the bubble of one the tab sent
    /// says, and whether it did.
    #[cfg(test)]
    pub(crate) fn unsettled(&self) -> Vec<(QueueItemId, Option<String>, bool)> {
        let own = self.shared.as_ref().map(TabQueue::unsettled);
        let own = own.unwrap_or_default().into_iter();
        let own = own.map(|(item, text)| (item, text, true));
        let others = self.drawn_ahead.iter();
        own.chain(others.map(|item| (item.clone(), None, false)))
            .collect()
    }

    /// See [`TabQueue::undrawn`].
    #[cfg(test)]
    pub(super) fn undrawn(&self, text: &str) -> Option<QueueItemId> {
        self.shared.as_ref()?.undrawn(text)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.shared.as_ref().is_none_or(|s| s.is_empty())
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.shared.as_ref().map_or(0, |s| s.len())
    }

    /// The user takes `item` back, his own or that of another client.
    pub(crate) fn remove(&self, item: &QueueItemId) {
        if let Some(shared) = &self.shared {
            shared.remove(item);
        }
    }

    /// By its place in the panel. The focus goes on to the row that takes the place.
    pub(crate) fn remove_at(&mut self, index: usize, told: &SessionView) {
        let mut rows = self.panel_items(told);
        if index >= rows.len() {
            return;
        }
        let removed = rows.remove(index);
        if self.focus.as_ref() == Some(&removed) {
            self.focus = rows.get(index).or(rows.last()).cloned();
        }
        self.remove(&removed);
    }

    /// See [`TabQueue::recover`].
    pub(super) fn recover(&mut self) -> Vec<Waiting> {
        self.focus = None;
        let shared = self.shared.as_ref();
        shared.map(TabQueue::recover).unwrap_or_default()
    }

    /// See [`TabQueue::take_resend`].
    pub(super) fn take_resend(&self) -> Vec<(QueueItemId, QueuedInput)> {
        let shared = self.shared.as_ref();
        shared.map(TabQueue::take_resend).unwrap_or_default()
    }

    /// The row the keyboard is on. `None` too once a run or another client took it.
    pub(crate) fn focus(&self, told: &SessionView) -> Option<usize> {
        let focus = self.focus.as_ref()?;
        self.panel_items(told).iter().position(|item| item == focus)
    }

    pub(crate) fn unfocus(&mut self) {
        self.focus = None;
    }

    pub(crate) fn move_focus_up(&mut self, told: &SessionView) {
        if let Some(sel) = self.focus(told) {
            self.set_focus_at(sel.saturating_sub(1), told);
        }
    }

    pub(crate) fn move_focus_down(&mut self, told: &SessionView) {
        if let Some(sel) = self.focus(told) {
            self.set_focus_at(sel + 1, told);
        }
    }

    pub(crate) fn remove_focused(&mut self, told: &SessionView) {
        if let Some(sel) = self.focus(told) {
            self.remove_at(sel, told);
        }
    }

    /// The panel has what waits of every client, in the order it runs. `told` is the fold,
    /// which knows what the others sent.
    pub(crate) fn panel_len(&self, told: &SessionView) -> usize {
        self.shared.as_ref().map_or(0, |s| s.panel_len(told))
    }

    fn panel_items(&self, told: &SessionView) -> Vec<QueueItemId> {
        let shared = self.shared.as_ref();
        shared.map_or(vec![], |s| s.panel_items(told))
    }

    pub(crate) fn panel_entries(&self, told: &SessionView) -> Vec<QueueEntry<'static>> {
        let shared = self.shared.as_ref();
        shared.map_or(vec![], |s| s.panel_entries(told))
    }

    pub(crate) fn text_messages(&self) -> Vec<String> {
        self.shared.as_ref().map_or(vec![], |s| s.text_messages())
    }

    pub(crate) fn set_cwd(&self, cwd: PathBuf) {
        if let Some(shared) = &self.shared {
            shared.set_cwd(cwd);
        }
    }

    /// What is queued stays that of the session the tab leaves, see [`TabQueue::close`]. The
    /// next one brings a queue of its own.
    pub(super) fn leave_session(&mut self) {
        if let Some(shared) = self.shared.take() {
            shared.close();
        }
    }

    /// See [`TabQueue::read_permission_rules`].
    pub(super) fn read_permission_rules(&self) {
        if let Some(shared) = &self.shared {
            shared.read_permission_rules();
        }
    }

    /// See [`TabQueue::toggle_mcp`].
    pub(super) fn toggle_mcp(&self, server: String, enabled: bool) {
        if let Some(shared) = &self.shared {
            shared.toggle_mcp(server, enabled);
        }
    }

    /// See [`TabQueue::tell_ui`]. `None` without a host.
    pub(super) fn tell_ui(&self, input: UiInput) -> Option<CommandKey> {
        Some(self.shared.as_ref()?.tell_ui(input))
    }

    /// See [`TabQueue::subscription`].
    pub(super) fn subscription(&self) -> Option<SubscriptionId> {
        self.shared.as_ref()?.subscription()
    }

    /// Whether the tab shows what a plugin of the host shows `to` one client, or to all.
    pub(super) fn is_for_tab(&self, to: Option<&SubscriptionId>) -> bool {
        let shared = self.shared.as_ref();
        to.is_none() || shared.is_some_and(|shared| shared.is_own(to))
    }

    /// See [`TabQueue::read_quota`].
    pub(super) fn read_quota(&self) {
        if let Some(shared) = &self.shared {
            shared.read_quota();
        }
    }

    /// See [`TabQueue::read_models`].
    pub(super) fn read_models(&self) {
        if let Some(shared) = &self.shared {
            shared.read_models();
        }
    }

    /// See [`TabQueue::remove_permission_rule`].
    pub(super) fn remove_permission_rule(&self, rule: PermissionRule) {
        if let Some(shared) = &self.shared {
            shared.remove_permission_rule(rule);
        }
    }

    pub(super) fn draw_call(&self, call: ToolCallId, child: Option<SessionId>, click: Option<u32>) {
        if let Some(shared) = &self.shared {
            shared.draw_call(call, child, click);
        }
    }

    /// See [`TabQueue::send_to_subagent`]. `None` without a host.
    pub(crate) fn send_to_subagent(
        &self,
        child: SessionId,
        input: PromptInput,
    ) -> Option<QueueItemId> {
        Some(self.shared.as_ref()?.send_to_subagent(child, input))
    }

    /// The user takes back a message no subagent read yet.
    fn take_from_subagent(&self, message: QueueItemId) {
        if let Some(shared) = &self.shared {
            shared.withdraw(message);
        }
    }

    pub(super) fn stop_shell(&self, id: ShellId) {
        if let Some(shared) = &self.shared {
            shared.stop_shell(id);
        }
    }

    /// See [`TabQueue::move_to_background`].
    pub(super) fn move_to_background(&self, call: &str) -> Receiver<MoveOutcome> {
        let shared = self.shared.as_ref();
        shared.map_or_else(
            || channel().1,
            |shared| shared.move_to_background(ToolCallId(call.to_owned())),
        )
    }

    /// Leaves the focus where it is if there is no such row.
    pub(crate) fn set_focus_at(&mut self, index: usize, told: &SessionView) {
        if let Some(item) = self.panel_items(told).get(index) {
            self.focus = Some(item.clone());
        }
    }
}

/// What the prompt `item` says, which the queue of the fold has until its message is told.
fn said_elsewhere(item: &QueueItemId, told: &SessionView) -> Option<QueuedMessage> {
    let queued = told.queue.iter().find(|queued| queued.id == *item)?;
    let QueuedWork::Prompt { input, .. } = &queued.work else {
        return None;
    };
    let images = input.images.iter().cloned();
    Some(QueuedMessage {
        text: input.text.clone(),
        images: images.map(ImageSource::from).collect(),
    })
}

/// Whether `name` reads like a command the host expands: a prompt of an MCP server,
/// `/server:prompt`, or one from a file, `/project:name`. A path is none.
fn is_command(name: &str) -> bool {
    let named = name.strip_prefix('/').and_then(|name| name.split_once(':'));
    named.is_some_and(|(scope, command)| {
        !scope.is_empty() && !scope.contains('/') && !command.is_empty()
    })
}

fn waiting_prompt(message: QueuedMessage) -> QueuedInput {
    QueuedInput {
        work: Work::Prompt(message),
        drawn: false,
    }
}

impl App {
    /// The one queue-or-start decision, shared by the keyboard and Lua
    /// paths so they cannot drift. Expects raw text: interpretation (slash
    /// commands, `exit`, `!`) is the caller's job, or skipped on purpose.
    pub(crate) fn submit_prompt(&mut self, msg: QueuedMessage) -> SubmitOutcome {
        if msg.text.trim().is_empty() && msg.images.is_empty() {
            return SubmitOutcome::Rejected(EMPTY_PROMPT_ERR);
        }
        if self.in_turn() {
            if self.queue_and_notify(msg) {
                SubmitOutcome::Queued
            } else {
                SubmitOutcome::Rejected(NO_QUEUE_ERR)
            }
        } else {
            SubmitOutcome::Started(self.start_run(msg))
        }
    }

    /// Keyboard path: nobody is around to receive an `Err`, so
    /// rejections flash on screen instead.
    pub(super) fn submit_or_queue(&mut self, msg: QueuedMessage) -> Vec<Action> {
        match self.submit_prompt(msg) {
            SubmitOutcome::Started(actions) => actions,
            SubmitOutcome::Queued => vec![],
            SubmitOutcome::Rejected(e) => {
                self.flash(e.into());
                vec![]
            }
        }
    }

    /// A message typed in a subagent's chat is for that subagent: it waits in
    /// the subagent's inbox until its loop reaches a turn boundary, and the
    /// `Steered` the host tells then draws it in this chat. The
    /// subagent runs its own settings, which the host applies to a message
    /// it delivers. A chat without an inbox shows no input box, see
    /// `App::chat_accepts_input`. A session can end before its chat hears
    /// about it, so a refused message flashes the reason instead of
    /// vanishing, see [`Self::subagent_refused`].
    pub(super) fn queue_for_subagent(&mut self, msg: QueuedMessage) -> Vec<Action> {
        let Some(call) = self.chats[self.active_chat].task_id().cloned() else {
            return vec![];
        };
        #[cfg(test)]
        if self.deliver_alone(&call, &msg.text) {
            return vec![];
        }
        if let Some(child) = self.child_of(&call)
            && let Some(id) = self.queue.send_to_subagent(child, (&msg).into())
        {
            let text = msg.text;
            self.chats[self.active_chat].sent(Unread { id, text });
        }
        vec![]
    }

    /// The host took `message`, typed for the subagent `child`, or refused it for a
    /// `refusal`, which the user hears unless he took it back or read already that it was
    /// dropped.
    pub(crate) fn message_answered(
        &mut self,
        child: &SessionId,
        message: &QueueItemId,
        refusal: Option<&str>,
    ) {
        let subagent = self.view.subagents.get(child);
        let idx = subagent.and_then(|it| self.chat_of_subagent(&it.origin));
        let was_awaited = idx.is_none_or(|idx| self.chats[idx].heard_of(message));
        if let Some(reason) = refusal.filter(|_| was_awaited) {
            self.subagent_refused(reason);
        }
    }

    /// The subagent's session refused a message typed for it, which then
    /// never reaches it.
    pub(super) fn subagent_refused(&mut self, reason: &str) {
        self.flash(format!("{SUBAGENT_REFUSED_PREFIX}{reason}"));
    }

    /// The panel above the input shows the queue of the chat in front: the
    /// session's for the main chat, the subagent's inbox otherwise.
    pub(super) fn active_queue_len(&self) -> usize {
        match self.is_main_chat() {
            true => self.queue.panel_len(&self.view),
            false => self.chats[self.active_chat].unread().count(),
        }
    }

    pub(super) fn active_queue_entries(&self) -> Vec<QueueEntry<'static>> {
        if self.is_main_chat() {
            return self.queue.panel_entries(&self.view);
        }
        let color = theme::current().foreground;
        let unread = self.chats[self.active_chat].unread();
        unread
            .map(|message| QueueEntry {
                text: Cow::Owned(message.text.clone()),
                color,
                client: None,
            })
            .collect()
    }

    pub(super) fn pop_active_queue(&mut self) {
        if self.is_main_chat() {
            return self.queue.remove_at(0, &self.view);
        }
        if let Some(message) = self.chats[self.active_chat].take_back() {
            #[cfg(test)]
            self.take_back_alone(&message);
            self.queue.take_from_subagent(message);
        }
    }

    /// Deferred path: the agent is busy, so park the message until a run
    /// takes it, which draws it, see [`Self::run_takes`]. Returns
    /// false when there is no shared queue, meaning the message was dropped.
    pub(super) fn queue_and_notify(&mut self, msg: QueuedMessage) -> bool {
        self.send_prompt(waiting_prompt(msg))
    }

    /// The box it was typed in goes right behind. The other way around, a crash in between
    /// would lose the prompt.
    pub(crate) fn send_prompt(&mut self, prompt: QueuedInput) -> bool {
        let is_sent = self.queue.send(prompt);
        self.sync_host_now();
        is_sent
    }

    /// Sends the run [`Self::start_run`] just drew.
    pub(crate) fn send_started(&mut self, message: QueuedMessage) {
        self.send_prompt(QueuedInput {
            work: Work::Prompt(message),
            drawn: true,
        });
    }

    /// Tells the host what of the session it does not know yet, but for the settings, see
    /// [`Self::change`].
    /// The event loop calls this on every pass and before anything goes out, so code
    /// that changes any of it never has to remember to, and an idle tab says
    /// nothing.
    pub(crate) fn sync_host(&self) {
        self.sync_host_within(DRAFT_GAP);
        if let Some(shared) = self.attached_queue() {
            shared.sync_hold(self.holds_wakes());
        }
    }

    /// With the draft of a keystroke ago too, for a session the tab is about to
    /// leave.
    pub(crate) fn sync_host_now(&self) {
        self.sync_host_within(Duration::ZERO);
    }

    fn sync_host_within(&self, draft_gap: Duration) {
        if let Some(shared) = self.attached_queue() {
            shared.sync_draft(self.draft(), draft_gap);
        }
    }

    /// The way to the host. `None` once the tab left the session.
    pub(super) fn attached_queue(&self) -> Option<&TabQueue> {
        #[cfg(test)]
        if !self.alone.is_hosted {
            return None;
        }
        self.queue.shared.as_ref()
    }

    /// Sends `texts`, which waited as the last process let go of the session.
    pub(crate) fn send_waiting(&mut self, texts: &[String]) {
        if texts.is_empty() {
            return;
        }
        let waiting = self.restored(texts);
        // The box goes first, or the host would hold them behind the draft still.
        self.sync_host_within(Duration::ZERO);
        for prompt in waiting {
            self.queue.send(prompt);
        }
    }

    /// What of `texts` can go out again. The rest goes back to the input.
    fn restored(&mut self, texts: &[String]) -> Vec<QueuedInput> {
        let mut waiting = Vec::new();
        for text in texts {
            match self.restored_prompt(text) {
                Some(prompt) => waiting.push(prompt),
                None => self.give_back(text),
            }
        }
        waiting
    }

    /// A stored prompt goes the way a typed one goes, so the host expands a command in it
    /// again. `None` for a command nobody has any more, or whose server is not up yet: the
    /// host would send the bare line to the model. The file has only the text, so what rode
    /// along, like the output of a `!cmd`, is gone.
    pub(super) fn restored_prompt(&self, text: &str) -> Option<QueuedInput> {
        let name = text.split(char::is_whitespace).next().unwrap_or_default();
        let is_there = !is_command(name) || self.command_palette.is_expanded(name);
        is_there.then(|| {
            waiting_prompt(QueuedMessage {
                text: text.to_owned(),
                images: Vec::new(),
            })
        })
    }

    /// A restored prompt nobody can run goes to the end of the input, for the user to send.
    fn give_back(&mut self, text: &str) {
        let buffer = &mut self.input_box.buffer;
        buffer.move_to_end();
        if !buffer.is_empty() {
            buffer.insert_text("\n");
        }
        buffer.insert_text(text);
        self.flash(COMMAND_KEPT_MSG.into());
    }

    /// A queued compaction looks like running work to Esc and the status bar.
    pub(crate) fn mark_compacting(&mut self) {
        self.status = Status::Streaming;
    }

    pub(crate) fn queue_compact(&mut self, instructions: Option<String>) {
        self.sync_host();
        self.queue.send(QueuedInput {
            work: Work::Compact(instructions),
            drawn: false,
        });
    }

    /// See [`TabQueue::rewind`].
    pub(crate) fn send_rewind(&mut self, to: Cursor) {
        let Some(shared) = &self.queue.shared else {
            return;
        };
        let key = shared.rewind(to);
        if let Some(pending) = &mut self.pending_rewind {
            pending.key = Some(key);
        }
    }

    /// Sends what the tab had waiting as it asked for the cut and a run took
    /// just before, so it went with that run.
    pub(super) fn resend_cut(&mut self) {
        for (item, queued) in self.queue.take_resend() {
            if self.was_cut(&item) {
                self.queue.send(queued);
            }
        }
    }

    /// Whether a run had `item`, and the transcript shows nothing of it.
    fn was_cut(&self, item: &QueueItemId) -> bool {
        let root = &self.view.root;
        let mut newest_first = root.runs.iter().rev();
        let Some(record) = newest_first.find(|record| record.cause.items().contains(item)) else {
            return false;
        };
        let Some(end) = &record.ended else {
            return false;
        };
        match record.cause {
            RunCause::Compact { .. } => matches!(
                end.outcome,
                RunOutcome::Done {
                    reason: DoneReason::Cancelled,
                    ..
                }
            ),
            _ => !root.transcript.iter().any(|told| told.id.0 == item.0),
        }
    }

    /// A run of `items` started, so what the tab drew before it runs later.
    pub(super) fn hold_back_prompts(&mut self, items: &[QueueItemId]) {
        for QueuedMessage { text, .. } in self.queue.hold_back(items) {
            self.main_chat().take_bubble_back(&text);
        }
    }

    /// A run took `items`: time to draw the bubbles of those that waited.
    pub(super) fn run_takes(&mut self, items: &[QueueItemId]) {
        for item in items {
            if self.queue.is_unheard(item, &self.view) {
                // Drawn as it commits, and those behind it too.
                return;
            }
            if let Some(QueuedMessage { text, images }) = self.queue.draw(item, &self.view) {
                self.yield_plan_to_run();
                self.run_began();
                self.main_chat().show_user_message(text, images);
            }
        }
    }

    /// The session is in a run of `items`, which draws nothing if the user cut it ahead of
    /// its start. Of one that he saw he cut the run itself, whoever sent it.
    pub(super) fn enter_run(&mut self, items: &[QueueItemId]) {
        self.root_cut = self.queue.is_cut(items);
        #[cfg(test)]
        {
            self.root_cut |= self.alone.is_cut;
        }
    }

    /// Whether the session runs a turn or is about to.
    pub(super) fn in_turn(&self) -> bool {
        self.status == Status::Streaming || self.queue.awaits_run()
    }

    /// The run of the session the tab heard start, and not yet end.
    pub(super) fn open_run(&self) -> Option<&RunRecord> {
        let last = self.view.root.runs.last();
        last.filter(|record| record.ended.is_none())
    }

    /// What the tab waited on is gone, and no run it follows ends to say so.
    pub(crate) fn settle_status(&mut self) {
        let runs = !self.root_cut && self.open_run().is_some();
        if self.status == Status::Streaming && !runs && !self.queue.awaits_run() {
            self.status = Status::Idle;
        }
    }

    /// Most runs start without [`Self::start_run`]: queued and restored
    /// prompts, compactions, another client's. The end of the run before set
    /// the tab idle, so this is where it learns the agent is busy.
    pub(super) fn run_began(&mut self) {
        if self.exits_on_done() && !self.exits_all_the_same() {
            self.clear_exit_request();
        }
        self.status = Status::Streaming;
    }

    /// Whether `--exit-on-done` goes by the run before, and not by the last one. The result
    /// of a background task makes no success of a run that failed, and a compaction behind
    /// a run changes nothing about how that went.
    pub(super) fn exits_all_the_same(&self) -> bool {
        match self.view.root.runs.last().map(|record| &record.cause) {
            Some(RunCause::Wake) => self.exit_request == ExitRequest::Error,
            Some(RunCause::Compact { .. }) => self.exit_request != ExitRequest::None,
            _ => false,
        }
    }

    /// Immediate path: kick off the agent and draw the bubble in the same
    /// frame, so the user sees their message land where it will stay.
    pub(super) fn start_run(&mut self, message: QueuedMessage) -> Vec<Action> {
        self.yield_plan_to_run();
        self.clear_exit_request();
        // New work supersedes text held for recovery after an agent error.
        self.recoverable_queue.clear();
        self.status = Status::Streaming;
        let QueuedMessage { text, images } = message.clone();
        self.main_chat().show_user_message(text, images);
        vec![Action::SendMessage(message)]
    }
}
