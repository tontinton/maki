//! Queue for messages typed while the agent is busy, and the subagent
//! inbox a message typed in a subagent's chat goes to instead.

use std::borrow::Cow;
use std::mem;
use std::path::PathBuf;
use std::time::Duration;

use maki_agent::{
    AgentInput, AgentMode, CompactTrigger, Delivery, ImageSource, InputSource, SessionMailbox,
};
use maki_lua::MoveOutcome;
use maki_protocol::{
    Cursor, DoneReason, Image, PermissionRule, PromptInput, QueueItem as HostItem, QueueItemId,
    QueuedWork, RunCause, RunId, RunOutcome, RunRecord, SessionId, ToolCallId,
};
use maki_server::persist::{Leaving, Waiting};
use tokio::sync::oneshot::{Receiver, channel};
use tracing::info;

use super::{Action, App, Status};

use crate::agent::DRAFT_GAP;
use crate::agent::shared_queue::{Compaction, QueueItem, QueuedInput, Shown, TabQueue};
use crate::components::queue_panel::QueueEntry;
use crate::theme;

pub(crate) use crate::agent::shared_queue::QueuedMessage;

pub(crate) const EMPTY_PROMPT_ERR: &str = "prompt is empty";
pub(crate) const NO_QUEUE_ERR: &str = "session cannot queue messages";
const MCP_PROMPT_KEPT_MSG: &str = "MCP prompt not sent, no server has it now";
pub(crate) const SUBAGENT_REFUSED_PREFIX: &str = "Message not delivered, subagent ";

pub(crate) enum SubmitOutcome {
    Started(Vec<Action>),
    Queued,
    Rejected(&'static str),
}

/// The user's side of a prompt in the main chat.
#[derive(Clone)]
pub(super) struct Bubble {
    pub(super) text: String,
    pub(super) images: Vec<ImageSource>,
}

impl Bubble {
    /// `None` for a wake, which asks nothing.
    fn of(prompt: &QueuedInput) -> Option<Self> {
        let images = &prompt.input.images;
        (!prompt.text.is_empty() || !images.is_empty()).then(|| Self {
            text: prompt.text.clone(),
            images: images.clone(),
        })
    }
}

/// A prompt or compaction from the moment it is sent, or another client's
/// prompt from the moment it leaves the host's queue, until its run ends or it
/// drops. It keeps what the host's `RunStarted` leaves out, so each bubble is
/// drawn once.
struct InFlight {
    item: QueueItemId,
    /// The run the tab sent it under, `None` for another client's.
    sent_under: Option<u64>,
    /// `None` for a compaction and a wake, which have none.
    bubble: Option<Bubble>,
    /// Drawn as it was typed, or since a run took it.
    drawn: bool,
    /// What the tab sent, to send it again behind a rewind if it still waits in
    /// the panel by then.
    resend: Option<QueueItem>,
    /// Its run has yet to start, and the tab waits for that.
    awaited: bool,
    /// A rebuilt catch-up named it nowhere. The next run to start either has it
    /// or proves that it dropped.
    lost: bool,
}

impl InFlight {
    fn of(item: QueueItemId, queued: &QueueItem) -> Self {
        let (bubble, drawn) = match queued {
            QueueItem::Message(prompt) => (Bubble::of(prompt), prompt.displayed),
            QueueItem::Compact(_) => (None, false),
        };
        Self {
            item,
            sent_under: Some(queued.run_id()),
            bubble,
            drawn,
            resend: Some(queued.waiting()),
            awaited: true,
            lost: false,
        }
    }

    /// Drawn as it was typed, before the tab heard of its run.
    fn is_drawn_ahead(&self) -> bool {
        self.drawn && (self.awaited || self.lost) && self.sent_under.is_some()
    }
}

#[derive(Default)]
pub(crate) struct MessageQueue {
    shared: Option<TabQueue>,
    focus: Option<usize>,
    in_flight: Vec<InFlight>,
}

impl MessageQueue {
    pub(crate) fn set_shared(&mut self, shared: TabQueue) {
        self.shared = Some(shared);
        self.in_flight.clear();
    }

    /// `false` when there is no shared queue, so the prompt went nowhere.
    pub(crate) fn send(&mut self, prompt: QueuedInput) -> bool {
        self.post(QueueItem::Message(prompt))
    }

    fn post(&mut self, queued: QueueItem) -> bool {
        let Some(shared) = &self.shared else {
            return false;
        };
        let sent = queued.clone();
        if let Some(item) = shared.push(queued) {
            self.in_flight.push(InFlight::of(item, &sent));
        }
        true
    }

    /// See [`TabQueue::push_all`].
    fn post_all(&mut self, queued: Vec<QueueItem>) {
        let Some(shared) = &self.shared else {
            return;
        };
        let items = shared.push_all(queued.clone());
        let sent = items.into_iter().zip(&queued);
        let sent = sent.filter_map(|(item, queued)| Some(InFlight::of(item?, queued)));
        self.in_flight.extend(sent);
    }

    /// A run is about to take `queued`. What the tab sent itself it knows
    /// already, or let go of.
    pub(super) fn handed(&mut self, queued: &HostItem) {
        let shared = self.shared.as_ref();
        if shared.is_some_and(|shared| shared.is_own(&queued.id, queued.by.as_ref())) {
            return;
        }
        let input = match &queued.work {
            QueuedWork::Prompt { input, .. } => Some(input),
            QueuedWork::Compact { .. } | QueuedWork::Unknown(_) => None,
        };
        self.taken(&queued.id, input);
    }

    /// A run takes `item`, one the tab let go of too, so it still shows.
    pub(super) fn taken(&mut self, item: &QueueItemId, input: Option<&PromptInput>) {
        if self.in_flight.iter().any(|known| known.item == *item) {
            return;
        }
        let bubble = input.map(|input| Bubble {
            text: input.text.clone(),
            images: input
                .images
                .iter()
                .cloned()
                .filter_map(|image| ImageSource::try_from(image).ok())
                .collect(),
        });
        self.in_flight.push(InFlight {
            item: item.clone(),
            sent_under: None,
            bubble,
            drawn: false,
            resend: None,
            awaited: true,
            lost: false,
        });
    }

    /// The bubble a run brings with `item`, unless it is on screen already.
    pub(super) fn draw(&mut self, item: &QueueItemId) -> Option<Bubble> {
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
    pub(super) fn hold_back(&mut self, running: &[QueueItemId]) -> Vec<Bubble> {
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
    pub(super) fn drawn(&self) -> impl Iterator<Item = (&QueueItemId, &Bubble)> {
        self.in_flight
            .iter()
            .filter(|sent| sent.drawn)
            .filter_map(|sent| Some((&sent.item, sent.bubble.as_ref()?)))
    }

    /// Their run started, or none is coming. They stay until the host said
    /// which, so a run that takes one after all still finds its bubble.
    pub(crate) fn stop_awaiting(&mut self, items: &[QueueItemId]) {
        for sent in &mut self.in_flight {
            let is_done = items.contains(&sent.item);
            sent.awaited &= !is_done;
            sent.lost &= !is_done;
        }
    }

    /// The user took `items` out, so they never go out again. One a run took
    /// first still shows.
    fn give_up(&mut self, items: &[QueueItemId]) {
        self.stop_awaiting(items);
        for sent in &mut self.in_flight {
            sent.resend.take_if(|_| items.contains(&sent.item));
        }
    }

    /// The tab hears no more of `item`, unless a run takes it after all.
    pub(crate) fn lose(&mut self, item: &QueueItemId) {
        for sent in self.in_flight.iter_mut().filter(|sent| sent.item == *item) {
            sent.awaited = false;
            sent.lost = true;
        }
    }

    /// After a rebuilt catch-up, which has all the host lists or runs.
    pub(super) fn lose_unnamed(&mut self, running: &[QueueItemId], queued: &[HostItem]) {
        for sent in self.in_flight.iter_mut().filter(|sent| !sent.awaited) {
            let is_queued = queued.iter().any(|queued| queued.id == sent.item);
            sent.lost = !is_queued && !running.contains(&sent.item);
        }
    }

    pub(super) fn forget_lost(&mut self, running: &[QueueItemId]) {
        self.in_flight
            .retain(|sent| !sent.lost || running.contains(&sent.item));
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
    pub(super) fn draw_committed(&mut self, item: &QueueItemId, text: &str) -> Option<Bubble> {
        if self.is_unheard(item) {
            let mut in_flight = self.in_flight.iter_mut();
            in_flight.find(|sent| sent.item == *item)?.bubble = Some(Bubble {
                text: text.to_owned(),
                // They come with the commit.
                images: Vec::new(),
            });
        }
        self.draw(item)
    }

    pub(crate) fn settled(&mut self, items: &[QueueItemId]) {
        self.forget_where(|item| items.contains(item));
    }

    pub(super) fn forget_where(&mut self, is_over: impl Fn(&QueueItemId) -> bool) {
        self.in_flight.retain(|sent| !is_over(&sent.item));
    }

    /// Whether something waits for its run. Between leaving the host's queue
    /// and its run it is in neither, and work started then would take a newer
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
    /// the run on screen.
    pub(super) fn cancel(&mut self, open: Option<RunId>) {
        if let Some(shared) = &self.shared {
            let sent = self.in_flight.iter();
            // One the host lost may run after all, but the user no longer waits
            // for it.
            let others = sent.filter(|sent| sent.awaited && sent.sent_under.is_none());
            shared.shows(Shown {
                run: open,
                handed: others.map(|sent| sent.item.clone()).collect(),
            });
        }
        self.leave(u64::MAX);
        for sent in &mut self.in_flight {
            sent.awaited = false;
        }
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

    pub(crate) fn remove(&mut self, index: usize) {
        if let Some(ref shared) = self.shared
            && let Some(item) = shared.remove(index)
        {
            self.give_up(&[item]);
            self.clamp_focus();
        }
    }

    /// See [`TabQueue::recover`].
    pub(super) fn recover(&mut self) -> Vec<Waiting> {
        let all: Vec<_> = self.in_flight.iter().map(|it| it.item.clone()).collect();
        self.give_up(&all);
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

    pub(crate) fn clear(&mut self) {
        let cleared = |shared: &TabQueue| shared.clear_through(u64::MAX);
        let removed = self.shared.as_ref().map(cleared);
        self.give_up(&removed.unwrap_or_default());
        self.focus = None;
    }

    /// All that waits undrawn runs as `run` from here on, so no cut of an older
    /// run covers it. Returns it as it would go out again.
    fn renumber_waiting(&mut self, run: u64) -> Vec<(QueueItemId, QueueItem)> {
        let Some(shared) = &self.shared else {
            return Vec::new();
        };
        let waits = |sent: &&mut InFlight| !sent.drawn && (sent.awaited || sent.lost);
        self.in_flight
            .iter_mut()
            .filter(waits)
            .filter_map(|sent| {
                let mut queued = sent.resend.clone()?;
                queued.set_run_id(run);
                sent.sent_under = Some(run);
                shared.renumber(&sent.item, run);
                Some((sent.item.clone(), queued))
            })
            .collect()
    }

    /// See [`TabQueue::take_resend`].
    pub(super) fn take_resend(&self) -> Vec<(QueueItemId, QueueItem)> {
        let shared = self.shared.as_ref();
        shared.map(TabQueue::take_resend).unwrap_or_default()
    }

    pub(crate) fn focus(&self) -> Option<usize> {
        self.focus
    }

    pub(crate) fn set_focus(&mut self) {
        self.set_focus_at(0);
    }

    pub(crate) fn unfocus(&mut self) {
        self.focus = None;
    }

    pub(crate) fn move_focus_up(&mut self) {
        if let Some(sel) = self.focus
            && sel > 0
        {
            self.focus = Some(sel - 1);
        }
    }

    pub(crate) fn move_focus_down(&mut self) {
        if let Some(sel) = self.focus {
            let len = self.panel_len();
            if sel + 1 < len {
                self.focus = Some(sel + 1);
            }
        }
    }

    pub(crate) fn remove_focused(&mut self) {
        if let Some(sel) = self.focus {
            self.remove(sel);
        }
    }

    pub(crate) fn panel_len(&self) -> usize {
        self.shared.as_ref().map_or(0, |s| s.panel_len())
    }

    pub(crate) fn panel_entries(&self) -> Vec<QueueEntry<'static>> {
        self.shared.as_ref().map_or(vec![], |s| s.panel_entries())
    }

    pub(crate) fn text_messages(&self) -> Vec<String> {
        self.shared.as_ref().map_or(vec![], |s| s.text_messages())
    }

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

    /// What is queued stays that of the session the tab leaves, see [`TabQueue::close`]
    /// and [`TabQueue::left`]. The next one brings a queue of its own.
    pub(super) fn leave_session(&mut self) -> Leaving {
        let Some(shared) = self.shared.take() else {
            return Leaving::default();
        };
        shared.close();
        shared.left()
    }

    /// See [`TabQueue::read_permission_rules`].
    pub(super) fn read_permission_rules(&self) {
        if let Some(shared) = &self.shared {
            shared.read_permission_rules();
        }
    }

    /// See [`TabQueue::remove_permission_rule`].
    pub(super) fn remove_permission_rule(&self, rule: PermissionRule) {
        if let Some(shared) = &self.shared {
            shared.remove_permission_rule(rule);
        }
    }

    pub(super) fn forget_task(&self, call: ToolCallId, part: Option<String>) {
        if let Some(shared) = &self.shared {
            shared.forget_task(call, part);
        }
    }

    /// See [`TabQueue::subagent`].
    pub(crate) fn subagent(&self, call: &str) -> Option<SessionId> {
        self.shared.as_ref()?.subagent(call)
    }

    pub(crate) fn send_to_subagent(&self, child: SessionId, input: PromptInput) {
        if let Some(shared) = &self.shared {
            shared.send_to_subagent(child, input);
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

    fn clamp_focus(&mut self) {
        let len = self.panel_len();
        self.focus = match self.focus {
            Some(_) if len == 0 => None,
            Some(sel) if sel >= len => Some(len - 1),
            other => other,
        };
    }

    pub(crate) fn set_focus_at(&mut self, index: usize) {
        if index < self.panel_len() {
            self.focus = Some(index);
        }
    }
}

/// Whether `name` is one an MCP server gives a prompt, `/server:prompt`. A path is none.
fn is_mcp_prompt(name: &str) -> bool {
    let named = name.strip_prefix('/').and_then(|name| name.split_once(':'));
    named.is_some_and(|(server, prompt)| {
        !server.is_empty() && !server.contains('/') && !prompt.is_empty()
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
            SubmitOutcome::Started(self.start_from_queue(&msg))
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
    ///
    /// A plugin's own session runs off the host, and a subagent the host has
    /// not announced yet is not its to name, so those take the message from
    /// the chat's own control.
    pub(super) fn queue_for_subagent(&mut self, msg: QueuedMessage) -> Vec<Action> {
        let chat = &self.chats[self.active_chat];
        if let Some(child) = chat.task_id().and_then(|call| self.queue.subagent(call)) {
            let input = PromptInput {
                images: msg.images.iter().map(Image::from).collect(),
                text: msg.text,
            };
            self.queue.send_to_subagent(child, input);
            return vec![];
        }
        let Some(control) = chat.control.as_ref() else {
            return vec![];
        };
        let (thinking, fast) = chat
            .opts
            .map_or((self.state.thinking, self.state.fast), |o| {
                (o.thinking, o.fast)
            });
        let sent = control.send(
            AgentInput {
                message: msg.text,
                mode: AgentMode::Build,
                images: msg.images,
                preamble: Vec::new(),
                earlier: Vec::new(),
                thinking,
                fast,
                workflow: false,
                prompt: None,
                source: InputSource::Tui,
            },
            Delivery::NextTurn,
        );
        if let Err(reason) = sent {
            self.subagent_refused(&reason.to_string());
        }
        vec![]
    }

    /// The subagent's session refused a message typed for it, which then
    /// never reaches it.
    pub(crate) fn subagent_refused(&mut self, reason: &str) {
        self.flash(format!("{SUBAGENT_REFUSED_PREFIX}{reason}"));
    }

    /// The panel above the input shows the queue of the chat in front: the
    /// session's for the main chat, the subagent's inbox otherwise.
    pub(super) fn active_queue_len(&self) -> usize {
        if self.is_main_chat() {
            return self.queue.panel_len();
        }
        self.chats[self.active_chat]
            .control
            .as_ref()
            .map_or(0, |control| control.len())
    }

    pub(super) fn active_queue_entries(&self) -> Vec<QueueEntry<'static>> {
        if self.is_main_chat() {
            return self.queue.panel_entries();
        }
        let color = theme::current().foreground;
        self.chats[self.active_chat]
            .control
            .as_ref()
            .map_or_else(Vec::new, |control| control.texts())
            .into_iter()
            .map(|text| QueueEntry {
                text: Cow::Owned(text),
                color,
            })
            .collect()
    }

    pub(super) fn pop_active_queue(&mut self) {
        if self.is_main_chat() {
            return self.queue.remove(0);
        }
        if let Some(ref control) = self.chats[self.active_chat].control {
            control.remove(0);
        }
    }

    /// Deferred path: the agent is busy, so park the message until a run
    /// takes it, which draws it, see [`Self::run_takes`]. Returns
    /// false when there is no shared queue, meaning the message was dropped.
    pub(super) fn queue_and_notify(&mut self, msg: QueuedMessage) -> bool {
        let queued = self.waiting_prompt(msg);
        self.send_prompt(queued)
    }

    /// The settings go ahead of the prompt that runs under them, and the box it was
    /// typed in right behind. The other way around, a crash in between would lose it.
    pub(crate) fn send_prompt(&mut self, prompt: QueuedInput) -> bool {
        if let Some(shared) = self.attached_queue() {
            shared.sync_config(self.session_config());
        }
        let is_sent = self.queue.send(prompt);
        self.sync_host_now();
        is_sent
    }

    fn waiting_prompt(&self, msg: QueuedMessage) -> QueuedInput {
        QueuedInput {
            input: self.build_agent_input(&msg),
            text: msg.text,
            run_id: self.queue_run(),
            displayed: false,
        }
    }

    /// Tells the host what of the session it does not know yet, the settings first.
    /// The event loop calls this on every pass and before anything goes out, so code
    /// that changes any of it never has to remember to, and an idle tab says
    /// nothing.
    pub(crate) fn sync_host(&self) {
        self.sync_host_within(DRAFT_GAP);
    }

    /// With the draft of a keystroke ago too, for a session the tab is about to
    /// leave.
    pub(crate) fn sync_host_now(&self) {
        self.sync_host_within(Duration::ZERO);
    }

    fn sync_host_within(&self, draft_gap: Duration) {
        if let Some(shared) = self.attached_queue() {
            shared.sync_config(self.session_config());
            shared.sync_kept(self.kept(), draft_gap);
            if self.elsewhere.is_some() {
                shared.sync_hold(self.holds_wakes());
            }
        }
    }

    /// Between a swap and its attach the queue still leads to the session before,
    /// which must hear nothing of this one.
    fn attached_queue(&self) -> Option<&TabQueue> {
        // A tab on another host never swaps its session, and has no mailbox.
        let is_attached = self.elsewhere.is_some() || self.live_mailbox().is_some();
        self.queue.shared.as_ref().filter(|_| is_attached)
    }

    /// Push restored queue items only here, never in `restore_display`: on
    /// load or `/new` the display is restored before `attach` swaps the shared
    /// queue, so pushing earlier would fill a queue that is about to die.
    pub(crate) fn flush_restored_queue(&mut self) {
        // The live queue owns the text from here on.
        self.recoverable_queue.clear();
        let stored = self.state.session.meta.queued_messages.clone();
        let mut waiting = Vec::new();
        for text in &stored {
            match self.restored_prompt(text) {
                Some(prompt) => waiting.push(QueueItem::Message(prompt)),
                None => self.give_back(text),
            }
        }
        if waiting.is_empty() && !stored.is_empty() {
            self.saved.queue_to_draft(self.kept().draft);
        }
        self.sync_host();
        self.queue.post_all(waiting);
    }

    /// A stored prompt goes the way a typed one goes, so one of an MCP server is resolved
    /// again. `None` when its server or the prompt is not there. The file has only the text,
    /// so what rode along, like the output of a `!cmd`, is gone.
    pub(super) fn restored_prompt(&self, text: &str) -> Option<QueuedInput> {
        let (name, args) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        let prompt = match self.command_palette.find_mcp_prompt(name) {
            Some(prompt) => Some(Box::new(prompt.resolve(args).ok()?)),
            None if is_mcp_prompt(name) => return None,
            None => None,
        };
        let mut queued = self.waiting_prompt(QueuedMessage {
            text: text.to_owned(),
            images: Vec::new(),
        });
        queued.input.prompt = prompt;
        Some(queued)
    }

    /// A restored prompt nobody can run goes to the end of the input, for the user to send.
    fn give_back(&mut self, text: &str) {
        let buffer = &mut self.input_box.buffer;
        buffer.move_to_end();
        if !buffer.is_empty() {
            buffer.insert_text("\n");
        }
        buffer.insert_text(text);
        self.flash(MCP_PROMPT_KEPT_MSG.into());
    }

    /// A queued compaction looks like running work to Esc and the status bar.
    pub(crate) fn mark_compacting(&mut self) {
        self.status = Status::Streaming;
    }

    pub(crate) fn queue_compact(&mut self, trigger: CompactTrigger) {
        self.sync_host();
        let compaction = Compaction {
            run_id: self.queue_run(),
            trigger,
            workflow: self.state.workflow,
        };
        self.queue.post(QueueItem::Compact(compaction));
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
                queued.set_run_id(self.queue_run());
                self.queue.post(queued);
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
        for Bubble { text, .. } in self.queue.hold_back(items) {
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
            if let Some(Bubble { text, images }) = self.queue.draw(item) {
                self.plan_answers.yield_to_run();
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
        if self.exits_on_done() {
            self.clear_exit_request();
        }
        self.status = Status::Streaming;
    }

    /// Immediate path: kick off the agent and draw the bubble in the same
    /// frame, so the user sees their message land where it will stay.
    pub(super) fn start_from_queue(&mut self, msg: &QueuedMessage) -> Vec<Action> {
        let input = self.build_agent_input(msg);
        self.start_run(input, msg.text.clone())
    }

    pub(crate) fn start_woken_run(&mut self) -> Vec<Action> {
        if !self.takes_wake() {
            return Vec::new();
        }
        if !self.live_mailbox().is_some_and(SessionMailbox::claim_wake) {
            return Vec::new();
        }
        info!(session = %self.state.session.id, "a background result starts a run");
        self.start_mailbox_run()
    }

    /// The run reads the results out of the mailbox itself.
    pub(super) fn start_mailbox_run(&mut self) -> Vec<Action> {
        let input = self.build_agent_input(&QueuedMessage {
            text: String::new(),
            images: Vec::new(),
        });
        self.start_run(input, String::new())
    }

    /// The one place a fresh run starts: every path that emits
    /// `Action::SendMessage` must go through here so `run_id` bumps exactly
    /// once per run.
    pub(super) fn start_run(&mut self, input: AgentInput, display: String) -> Vec<Action> {
        self.plan_answers.yield_to_run();
        self.run_id = self.queue_run() + 1;
        self.clear_exit_request();
        // New work supersedes text held for recovery after an agent error.
        let superseded = mem::take(&mut self.recoverable_queue);
        self.queue.take_back(superseded);
        self.status = Status::Streaming;
        if !display.is_empty() || !input.images.is_empty() {
            self.main_chat()
                .show_user_message(display, input.images.clone());
        }
        vec![Action::SendMessage(Box::new(input))]
    }
}
