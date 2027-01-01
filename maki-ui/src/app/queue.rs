//! Queue for messages typed while the agent is busy, and the subagent
//! inbox a message typed in a subagent's chat goes to instead.

use std::borrow::Cow;
use std::mem;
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

/// A prompt or compaction from the moment it is sent, or another client's
/// prompt from the start of its run, until that run ends or it drops. It keeps what
/// the host's `RunStarted` leaves out, so each bubble is drawn once.
struct InFlight {
    item: QueueItemId,
    /// The run the tab sent it under, `None` for another client's.
    sent_under: Option<u64>,
    /// `None` for a compaction, which has none.
    bubble: Option<QueuedMessage>,
    /// Drawn as it was typed, or since a run took it.
    drawn: bool,
    /// What the tab sent, to send it again behind a rewind if it still waits in
    /// the panel by then. The tab's host may know of its run already, and has it no more.
    /// `None` once the user took it back.
    resend: Option<QueuedInput>,
    /// Its run has yet to start, and the tab waits for that. The user can take it back while
    /// it is on its way to one, and then it is here and waits no more.
    awaited: bool,
}

impl InFlight {
    fn of(item: QueueItemId, queued: QueuedInput) -> Self {
        Self {
            item,
            sent_under: Some(queued.run_id),
            bubble: queued.message().cloned(),
            drawn: queued.displayed,
            resend: Some(QueuedInput {
                displayed: false,
                ..queued
            }),
            awaited: true,
        }
    }

    /// Drawn as it was typed, before the tab heard of its run.
    fn is_drawn_ahead(&self) -> bool {
        self.drawn && self.awaited && self.sent_under.is_some()
    }
}

#[derive(Default)]
pub(crate) struct MessageQueue {
    shared: Option<TabQueue>,
    /// The item the keyboard is on, since the rows above it move without the user.
    focus: Option<QueueItemId>,
    in_flight: Vec<InFlight>,
}

impl MessageQueue {
    pub(crate) fn set_shared(&mut self, shared: TabQueue) {
        self.shared = Some(shared);
        self.in_flight.clear();
    }

    /// `false` when there is no shared queue, so the prompt went nowhere.
    pub(crate) fn send(&mut self, queued: QueuedInput) -> bool {
        let Some(shared) = &self.shared else {
            return false;
        };
        if let Some(item) = shared.push(queued.clone()) {
            self.in_flight.push(InFlight::of(item, queued));
        }
        true
    }

    /// See [`TabQueue::push_all`].
    fn send_all(&mut self, queued: Vec<QueuedInput>) {
        let Some(shared) = &self.shared else {
            return;
        };
        let items = shared.push_all(queued.clone());
        let sent = items.into_iter().zip(queued);
        let sent = sent.filter_map(|(item, queued)| Some(InFlight::of(item?, queued)));
        self.in_flight.extend(sent);
    }

    /// Whether the tab sent `queued`.
    pub(super) fn is_own(&self, queued: &HostItem) -> bool {
        let shared = self.shared.as_ref();
        shared.is_some_and(|shared| shared.is_own(queued.by.as_ref()))
    }

    /// A run takes `queued`. What the tab sent itself it knows already, or let go of.
    pub(super) fn handed(&mut self, queued: &HostItem) {
        if self.is_own(queued) {
            return;
        }
        let input = match &queued.work {
            QueuedWork::Prompt { input, .. } => Some(input),
            QueuedWork::Compact { .. } => None,
        };
        self.taken(&queued.id, input);
    }

    /// A run takes `item`, one the tab let go of too, so it still shows.
    pub(super) fn taken(&mut self, item: &QueueItemId, input: Option<&PromptInput>) {
        if self.in_flight.iter().any(|known| known.item == *item) {
            return;
        }
        let bubble = input.map(|input| QueuedMessage {
            text: input.text.clone(),
            images: input
                .images
                .iter()
                .cloned()
                .map(ImageSource::from)
                .collect(),
        });
        self.in_flight.push(InFlight {
            item: item.clone(),
            sent_under: None,
            bubble,
            drawn: false,
            resend: None,
            awaited: false,
        });
    }

    /// The bubble a run brings with `item`, unless it is on screen already.
    pub(super) fn draw(&mut self, item: &QueueItemId) -> Option<QueuedMessage> {
        let taken = self
            .in_flight
            .iter_mut()
            .find(|sent| sent.item == *item && !sent.drawn && sent.bubble.is_some())?;
        taken.drawn = true;
        taken.bubble.clone()
    }

    /// A run started without the prompts the tab drew as it sent them, or with
    /// others ahead of them. They wait in the panel until their turn, or their
    /// bubbles would sit above what comes first. Returns those bubbles.
    pub(super) fn hold_back(&mut self, running: &[QueueItemId]) -> Vec<QueuedMessage> {
        let Some(shared) = &self.shared else {
            return Vec::new();
        };
        // In the run's own order, up to the first whose bubble is still to come.
        let drawn: Vec<QueueItemId> = running
            .iter()
            .take_while(|item| {
                let mut in_flight = self.in_flight.iter();
                in_flight.any(|sent| sent.item == **item && sent.drawn)
            })
            .cloned()
            .collect();
        let sent = self.in_flight.iter_mut();
        sent.filter(|sent| sent.is_drawn_ahead() && !drawn.contains(&sent.item))
            .filter_map(|sent| {
                let bubble = sent.bubble.clone()?;
                sent.drawn = false;
                shared.show(&sent.item);
                Some(bubble)
            })
            .collect()
    }

    /// The prompts on screen that may have no message in the transcript yet.
    pub(super) fn drawn(&self) -> impl Iterator<Item = (&QueueItemId, &QueuedMessage)> {
        self.in_flight
            .iter()
            .filter(|sent| sent.drawn)
            .filter_map(|sent| Some((&sent.item, sent.bubble.as_ref()?)))
    }

    /// Their run started.
    pub(super) fn stop_awaiting(&mut self, items: &[QueueItemId]) {
        for sent in &mut self.in_flight {
            sent.awaited &= !items.contains(&sent.item);
        }
    }

    /// The user took out what `is_meant` picks, so it never goes out again. One a run took
    /// first still shows, so it stays until the host said how it ended.
    fn give_up(&mut self, is_meant: impl Fn(&QueueItemId) -> bool) {
        for sent in &mut self.in_flight {
            if is_meant(&sent.item) {
                sent.awaited = false;
                sent.resend = None;
            }
        }
    }

    /// After a rebuilt catch-up, in which the open run has `running`. What another client
    /// sent goes with its run. What the tab sent waits, also if it ran on a host that
    /// restarted, until its own host says that it is gone.
    pub(super) fn resync(
        &mut self,
        running: &[QueueItemId],
        is_over: impl Fn(&QueueItemId) -> bool,
    ) {
        self.in_flight.retain_mut(|sent| {
            if running.contains(&sent.item) {
                return true;
            }
            sent.awaited = sent.resend.is_some();
            sent.sent_under.is_some() && !is_over(&sent.item)
        });
    }

    /// A run started with `items`. What another client queued can have gone to
    /// it unheard, and then the message it commits has what it says.
    pub(super) fn expect_commits(&mut self, items: &[QueueItemId]) {
        for item in items {
            self.taken(item, None);
        }
        self.stop_awaiting(items);
    }

    /// Whether `item` is a prompt of another client the tab never heard the text
    /// of.
    pub(super) fn is_unheard(&self, item: &QueueItemId) -> bool {
        let mut in_flight = self.in_flight.iter();
        in_flight.any(|sent| {
            sent.item == *item && !sent.drawn && sent.sent_under.is_none() && sent.bubble.is_none()
        })
    }

    /// The transcript shows `item`.
    pub(super) fn is_told(&mut self, item: &QueueItemId) {
        for sent in self.in_flight.iter_mut().filter(|sent| sent.item == *item) {
            sent.drawn = true;
        }
    }

    /// The bubble of `item` that its commit finds not drawn yet. `text` is what
    /// the message says.
    pub(super) fn draw_committed(
        &mut self,
        item: &QueueItemId,
        text: &str,
    ) -> Option<QueuedMessage> {
        if self.is_unheard(item) {
            let mut in_flight = self.in_flight.iter_mut();
            in_flight.find(|sent| sent.item == *item)?.bubble = Some(QueuedMessage {
                text: text.to_owned(),
                // They come with the commit.
                images: Vec::new(),
            });
        }
        self.draw(item)
    }

    pub(crate) fn settled(&mut self, items: &[QueueItemId]) {
        self.in_flight.retain(|sent| !items.contains(&sent.item));
    }

    /// Whether something waits for its run. Work started then would take a newer
    /// run id and hide that run.
    pub(super) fn awaits_run(&self) -> bool {
        self.in_flight.iter().any(|sent| sent.awaited)
    }

    /// The tab stops following all it sent through run `through`. What it did
    /// not draw yet, it never will.
    pub(super) fn leave(&mut self, through: u64) {
        if let Some(shared) = &self.shared {
            let removed = shared.clear_through(through);
            self.settled(&removed);
        }
        self.focus = None;
        self.in_flight
            .retain(|sent| sent.drawn || sent.sent_under.is_none_or(|sent| sent > through));
    }

    /// Esc: nothing in flight is waited for. The run another client's prompt
    /// went to is cut too, but still shows, like any run of that client. `open` is
    /// the run on screen, `of_plugins` what of theirs waits behind it, and `stops_wake` if a
    /// result is about to start one instead.
    pub(super) fn cancel(
        &mut self,
        open: Option<RunId>,
        of_plugins: Vec<QueueItemId>,
        stops_wake: bool,
    ) {
        if let Some(shared) = &self.shared {
            shared.shows(open, of_plugins);
            if stops_wake {
                shared.stop_wake();
            }
        }
        self.leave(u64::MAX);
        self.give_up(|_| true);
    }

    /// The agent's own events name no item of a run, so what is on screen is
    /// taken to be in it.
    #[cfg(test)]
    pub(super) fn start_drawn(&mut self) {
        for sent in self.in_flight.iter_mut().filter(|sent| sent.drawn) {
            sent.awaited = false;
        }
    }

    /// Every item in flight, and what the bubble of one the tab sent says.
    #[cfg(test)]
    pub(crate) fn in_flight(&self) -> impl Iterator<Item = (&QueueItemId, Option<&str>, bool)> {
        self.in_flight.iter().map(|sent| {
            let text = sent.bubble.as_ref().map(|bubble| bubble.text.as_str());
            (&sent.item, text, sent.sent_under.is_some())
        })
    }

    /// The item of the waiting prompt that says `text`, which the agent's own
    /// events do not name.
    #[cfg(test)]
    pub(super) fn waiting(&self, text: &str) -> Option<QueueItemId> {
        self.in_flight
            .iter()
            .find(|sent| {
                let bubble = sent.bubble.as_ref().filter(|_| !sent.drawn);
                bubble.is_some_and(|bubble| bubble.text == text)
            })
            .map(|sent| sent.item.clone())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.shared.as_ref().is_none_or(|s| s.is_empty())
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.shared.as_ref().map_or(0, |s| s.len())
    }

    /// The user takes `item` back, his own or that of another client.
    pub(crate) fn remove(&mut self, item: &QueueItemId) {
        if let Some(shared) = &self.shared {
            shared.remove(item);
            self.give_up(|sent| sent == item);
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
        self.give_up(|_| true);
        self.focus = None;
        let shared = self.shared.as_ref();
        shared.map(TabQueue::recover).unwrap_or_default()
    }

    /// See [`TabQueue::take_back`].
    fn take_back(&self, prompts: Vec<Waiting>) {
        if let Some(shared) = &self.shared {
            shared.take_back(prompts.into_iter().map(|(item, _)| item));
        }
    }

    #[cfg(test)]
    pub(super) fn clear(&mut self) {
        let cleared = |shared: &TabQueue| shared.clear_through(u64::MAX);
        let removed = self.shared.as_ref().map(cleared).unwrap_or_default();
        self.give_up(|sent| removed.contains(sent));
        self.focus = None;
    }

    /// All that waits undrawn runs as `run` from here on, so no cut of an older
    /// run covers it. Returns it as it would go out again.
    fn renumber_waiting(&mut self, run: u64) -> Vec<(QueueItemId, QueuedInput)> {
        let Some(shared) = &self.shared else {
            return Vec::new();
        };
        let waits = |sent: &&mut InFlight| !sent.drawn && sent.awaited;
        self.in_flight
            .iter_mut()
            .filter(waits)
            .filter_map(|sent| {
                let mut queued = sent.resend.clone()?;
                queued.run_id = run;
                sent.sent_under = Some(run);
                shared.renumber(&sent.item, run);
                Some((sent.item.clone(), queued))
            })
            .collect()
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

    #[cfg(test)]
    pub(super) fn set_title(&self, title: String) {
        if let Some(shared) = &self.shared {
            shared.set_title(title);
        }
    }

    pub(crate) fn set_cwd(&self, cwd: PathBuf) {
        if let Some(shared) = &self.shared {
            shared.set_cwd(cwd);
        }
    }

    /// What is queued stays that of the session the tab leaves, see [`TabQueue::close`]. The
    /// next one brings a queue of its own.
    pub(super) fn leave_session(&mut self) -> Option<TabQueue> {
        let shared = self.shared.take()?;
        shared.close();
        Some(shared)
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

/// Whether `name` reads like a command the host expands: a prompt of an MCP server,
/// `/server:prompt`, or one from a file, `/project:name`. A path is none.
fn is_command(name: &str) -> bool {
    let named = name.strip_prefix('/').and_then(|name| name.split_once(':'));
    named.is_some_and(|(scope, command)| {
        !scope.is_empty() && !scope.contains('/') && !command.is_empty()
    })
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
        let queued = self.waiting_prompt(msg);
        self.send_prompt(queued)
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
            run_id: self.run_id,
            displayed: true,
        });
    }

    fn waiting_prompt(&self, message: QueuedMessage) -> QueuedInput {
        QueuedInput {
            work: Work::Prompt(message),
            run_id: self.queue_run(),
            displayed: false,
        }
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
            shared.sync_kept(self.kept(), draft_gap);
        }
    }

    /// The way to the host. `None` once the tab left the session.
    pub(super) fn attached_queue(&self) -> Option<&TabQueue> {
        #[cfg(test)]
        if !self.has_host() {
            return None;
        }
        self.queue.shared.as_ref()
    }

    /// What waited in the file of an attached session. The host leaves that to the tab and tells
    /// no event of it, so it comes from the recorder until the tab took it.
    #[cfg(test)]
    pub(super) fn stored_queue(&self) -> Vec<String> {
        let stored = self.saved.session();
        stored.map_or_else(Vec::new, |stored| stored.meta.queued_messages.clone())
    }

    /// Sends `texts`, which waited as the last process let go of the session.
    pub(crate) fn send_waiting(&mut self, texts: &[String]) {
        if texts.is_empty() {
            return;
        }
        let waiting = self.restored(texts);
        // The box goes first, or the host would hold them behind the draft still.
        self.sync_host_within(Duration::ZERO);
        self.queue.send_all(waiting);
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

    /// Push restored queue items only here, once `attach` swapped the shared queue. Earlier
    /// they would fill one that is about to die.
    #[cfg(test)]
    pub(crate) fn flush_restored_queue(&mut self) {
        // The live queue owns the text from here on.
        self.recoverable_queue.clear();
        let stored = self.stored_queue();
        let waiting = self.restored(&stored);
        if waiting.is_empty() && !stored.is_empty() {
            self.saved.queue_to_draft(self.kept().draft);
        }
        // The host holds wakes until the next pass, so all of it runs ahead of a result.
        self.sync_host_within(DRAFT_GAP);
        self.queue.send_all(waiting);
    }

    /// A stored prompt goes the way a typed one goes, so the host expands a command in it
    /// again. `None` for a command nobody has any more, or whose server is not up yet: the
    /// host would send the bare line to the model. The file has only the text, so what rode
    /// along, like the output of a `!cmd`, is gone.
    pub(super) fn restored_prompt(&self, text: &str) -> Option<QueuedInput> {
        let name = text.split(char::is_whitespace).next().unwrap_or_default();
        let is_there = !is_command(name) || self.command_palette.is_expanded(name);
        is_there.then(|| {
            self.waiting_prompt(QueuedMessage {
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
        let run_id = self.queue_run();
        self.queue.send(QueuedInput {
            work: Work::Compact(instructions),
            run_id,
            displayed: false,
        });
    }

    /// The run id of what is queued now.
    pub(crate) fn queue_run(&self) -> u64 {
        self.run_id.max(self.least_run)
    }

    /// What waits in the queue stays there and runs after the cut, under a run id
    /// the cut does not cover. A prompt on screen goes with the cut, also when it
    /// still waits behind a run the tab has yet to hear of.
    pub(crate) fn send_rewind(&mut self, to: Cursor) {
        let waiting = self.queue.renumber_waiting(self.queue_run());
        let Some(shared) = &self.queue.shared else {
            return;
        };
        for sent in self.queue.in_flight.iter().filter(|it| it.is_drawn_ahead()) {
            shared.withdraw(sent.item.clone());
        }
        let key = shared.rewind(to, waiting);
        if let Some(pending) = &mut self.pending_rewind {
            pending.key = Some(key);
        }
    }

    /// Sends what the tab had waiting as it asked for the cut and a run took
    /// just before, so it went with that run.
    pub(super) fn resend_cut(&mut self) {
        for (item, mut queued) in self.queue.take_resend() {
            if self.was_cut(&item) {
                queued.run_id = self.queue_run();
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
            if self.queue.is_unheard(item) {
                // Drawn as it commits, and those behind it too.
                return;
            }
            if let Some(QueuedMessage { text, images }) = self.queue.draw(item) {
                self.yield_plan_to_run();
                self.run_began();
                self.main_chat().show_user_message(text, images);
            }
        }
    }

    /// The session is in the run the tab knows as `run`, `None` for one it did
    /// not send. What went out behind a rewind runs under a newer id than the
    /// tab is at.
    pub(super) fn enter_run(&mut self, run: Option<u64>) {
        self.root_cut = run.is_some_and(|run| run < self.first_live);
        self.run_id = self.run_id.max(run.unwrap_or_default());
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
    ///
    /// The one place a fresh run starts: every path that emits
    /// `Action::SendMessage` must go through here so `run_id` bumps exactly
    /// once per run.
    pub(super) fn start_run(&mut self, message: QueuedMessage) -> Vec<Action> {
        self.yield_plan_to_run();
        self.run_id = self.queue_run() + 1;
        self.clear_exit_request();
        // New work supersedes text held for recovery after an agent error.
        let superseded = mem::take(&mut self.recoverable_queue);
        self.queue.take_back(superseded);
        self.status = Status::Streaming;
        let QueuedMessage { text, images } = message.clone();
        self.main_chat().show_user_message(text, images);
        vec![Action::SendMessage(message)]
    }
}
