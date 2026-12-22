//! Queue for messages typed while the agent is busy, and the subagent
//! inbox a message typed in a subagent's chat goes to instead.

use std::borrow::Cow;

use maki_agent::{
    AgentInput, AgentMode, CompactTrigger, Delivery, ImageSource, InputSource, SessionMailbox,
};
use maki_protocol::{
    Cursor, Image, PromptInput, QueueItem as HostItem, QueueItemId, QueuedWork, RunRecord,
    SessionId,
};

use super::{Action, App, Status};

use crate::agent::shared_queue::{Compaction, QueueItem, QueuedInput, TabQueue};
use crate::components::queue_panel::QueueEntry;
use crate::theme;

pub(crate) use crate::agent::shared_queue::QueuedMessage;

pub(crate) const EMPTY_PROMPT_ERR: &str = "prompt is empty";
pub(crate) const NO_QUEUE_ERR: &str = "session cannot queue messages";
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
    /// What the tab sent to wait in the panel, to send it again behind a rewind.
    resend: Option<QueueItem>,
    /// Its run has yet to start, and the tab waits for that.
    awaited: bool,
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
        let sent_under = Some(queued.run_id());
        let (bubble, drawn) = match &queued {
            QueueItem::Message(prompt) => (Bubble::of(prompt), prompt.displayed),
            QueueItem::Compact(_) => (None, false),
        };
        let resend = (!drawn).then(|| queued.clone());
        if let Some(item) = shared.push(queued) {
            self.in_flight.push(InFlight {
                item,
                sent_under,
                bubble,
                drawn,
                resend,
                awaited: true,
            });
        }
        true
    }

    /// A run is about to take `queued`, or took it. One the tab sent itself
    /// is in flight already, unless Esc let go of it.
    pub(super) fn handed(&mut self, queued: &HostItem) {
        let input = match &queued.work {
            QueuedWork::Prompt { input, .. } => Some(input),
            QueuedWork::Compact { .. } | QueuedWork::Unknown(_) => None,
        };
        self.taken(&queued.id, input);
    }

    pub(super) fn taken(&mut self, item: &QueueItemId, input: Option<&PromptInput>) {
        let is_own = self.shared.as_ref().is_some_and(|shared| shared.sent(item));
        if is_own || self.in_flight.iter().any(|known| known.item == *item) {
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
        });
    }

    /// The bubble a run brings with `item`, unless it is on screen already.
    pub(super) fn draw(&mut self, item: &QueueItemId) -> Option<Bubble> {
        let taken = self
            .in_flight
            .iter_mut()
            .find(|sent| sent.item == *item && !sent.drawn)?;
        taken.drawn = true;
        taken.bubble.clone()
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
            sent.awaited &= !items.contains(&sent.item);
        }
    }

    pub(crate) fn settled(&mut self, items: &[QueueItemId]) {
        self.in_flight.retain(|sent| !items.contains(&sent.item));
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
    /// went to is cut too, but still shows, like any run of that client.
    pub(super) fn cancel(&mut self) {
        self.leave(u64::MAX);
        for sent in &mut self.in_flight {
            sent.awaited = false;
        }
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

    pub(crate) fn len(&self) -> usize {
        self.shared.as_ref().map_or(0, |s| s.len())
    }

    pub(crate) fn remove(&mut self, index: usize) {
        if let Some(ref shared) = self.shared
            && let Some(item) = shared.remove(index)
        {
            self.stop_awaiting(&[item]);
            self.clamp_focus();
        }
    }

    pub(crate) fn clear(&mut self) {
        let cleared = |shared: &TabQueue| shared.clear_through(u64::MAX);
        let removed = self.shared.as_ref().map(cleared);
        self.stop_awaiting(&removed.unwrap_or_default());
        self.focus = None;
    }

    /// Takes back all that waits in the panel, in its order.
    fn take_waiting(&mut self) -> Vec<QueueItem> {
        let removed = self.shared.as_ref().map(TabQueue::clear_panel);
        let removed = removed.unwrap_or_default();
        self.in_flight
            .extract_if(.., |sent| removed.contains(&sent.item))
            .filter_map(|sent| sent.resend)
            .collect()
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
            let len = self.len();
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

    /// See [`TabQueue::subagent`].
    pub(crate) fn subagent(&self, call: &str) -> Option<SessionId> {
        self.shared.as_ref()?.subagent(call)
    }

    pub(crate) fn send_to_subagent(&self, child: SessionId, input: PromptInput) {
        if let Some(shared) = &self.shared {
            shared.send_to_subagent(child, input);
        }
    }

    fn clamp_focus(&mut self) {
        let len = self.len();
        self.focus = match self.focus {
            Some(_) if len == 0 => None,
            Some(sel) if sel >= len => Some(len - 1),
            other => other,
        };
    }

    pub(crate) fn set_focus_at(&mut self, index: usize) {
        if index < self.len() {
            self.focus = Some(index);
        }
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
        let Some(control) = chat.control.as_ref() else {
            return vec![];
        };
        if let Some(child) = chat.task_id().and_then(|call| self.queue.subagent(call)) {
            let input = PromptInput {
                images: msg.images.iter().map(Image::from).collect(),
                text: msg.text,
            };
            self.queue.send_to_subagent(child, input);
            return vec![];
        }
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
        let input = self.build_agent_input(&msg);
        if let Some(shared) = &self.queue.shared {
            shared.sync_config(self.session_config());
        }
        self.queue.send(QueuedInput {
            text: msg.text,
            input,
            run_id: self.queue_run(),
            displayed: false,
        })
    }

    /// Push restored queue items only here, never in `restore_display`: on
    /// load or `/new` the display is restored before `attach` swaps the shared
    /// queue, so pushing earlier would fill a queue that is about to die.
    pub(crate) fn flush_restored_queue(&mut self) {
        // The live queue owns the text from here on, so the recovery
        // snapshot must stop overriding it on save.
        self.recoverable_queue.clear();
        // Read, not taken: the live queue is what the next checkpoint mirrors
        // back into the session, so emptying it here changes nothing on disk.
        for text in self.state.session.meta.queued_messages.clone() {
            self.queue_and_notify(QueuedMessage {
                text,
                images: Vec::new(),
            });
        }
    }

    /// A queued compaction looks like running work to Esc and the status bar.
    pub(crate) fn mark_compacting(&mut self) {
        self.status = Status::Streaming;
    }

    pub(crate) fn queue_compact(&mut self, trigger: CompactTrigger) {
        let Some(shared) = &self.queue.shared else {
            return;
        };
        shared.sync_config(self.session_config());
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

    /// What waits in the queue runs after the cut. It goes out again behind the
    /// rewind, under a run id the cut does not cover.
    pub(crate) fn send_rewind(&mut self, to: Cursor) {
        let waiting = self.queue.take_waiting();
        if let Some(shared) = &self.queue.shared {
            shared.rewind(to);
        }
        for mut queued in waiting {
            queued.set_run_id(self.queue_run());
            self.queue.post(queued);
        }
    }

    /// A run took `items`: time to draw the bubbles of those that waited.
    pub(super) fn run_takes(&mut self, items: &[QueueItemId]) {
        for item in items {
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
        self.root_cut = run.is_some_and(|run| run < self.run_id);
        self.run_id = self.run_id.max(run.unwrap_or_default());
    }

    /// Whether the session runs a turn or is about to.
    pub(super) fn in_turn(&self) -> bool {
        self.status == Status::Streaming || self.queue.awaits_run()
    }

    /// What the tab waited on is gone, and no run ends to say so.
    pub(crate) fn settle_status(&mut self) {
        let is_open = |run: &RunRecord| run.ended.is_none();
        let runs = self.view.root.runs.last().is_some_and(is_open);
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
        let preamble = self
            .live_mailbox()
            .map(SessionMailbox::claim_wake)
            .unwrap_or_default();
        if preamble.is_empty() {
            return Vec::new();
        }
        self.start_mailbox_run(preamble)
    }

    pub(super) fn start_mailbox_run(
        &mut self,
        preamble: Vec<maki_providers::Message>,
    ) -> Vec<Action> {
        let mut input = self.build_agent_input(&QueuedMessage {
            text: String::new(),
            images: Vec::new(),
        });
        input.preamble = preamble;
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
        self.recoverable_queue.clear();
        self.status = Status::Streaming;
        if !display.is_empty() || !input.images.is_empty() {
            self.main_chat()
                .show_user_message(display, input.images.clone());
        }
        vec![Action::SendMessage(Box::new(input))]
    }
}
