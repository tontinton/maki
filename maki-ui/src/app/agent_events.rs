//! What the agent says that no `SessionEvent` carries yet, kept from the
//! tab's own copy of its events: stored outputs with their plugin state,
//! subagent transcripts, usage by model, autocmds, a subagent's live handles
//! and lapsed logins. [`App::follow`] draws all the rest from the host's
//! stream. The two run apart, either ahead of the other, so what is drawn
//! here waits under its call or thread until the stream got there.

use std::collections::{HashMap, HashSet, VecDeque};
use std::mem;
use std::sync::Arc;

use maki_agent::session::tool_use_ids;
use maki_agent::tools::MAIN_TASK_ID;
use maki_agent::{
    AgentEvent, Envelope, RunOrigin, SharedBuf, SubagentInfo, ToolDoneEvent, ToolOutput,
};
use maki_config::ToolKey;
use maki_lua::agent_autocmd::{self, host_event_for};
use maki_protocol::{AskId, PermissionAsk, SessionId};
#[cfg(test)]
use maki_protocol::{
    Mode, PromptInput, QueueItem, QueueItemId, QueuedWork, Seq, Sequenced, SessionEvent,
    SessionTotals, SessionView, SteerKind,
};
#[cfg(test)]
use maki_server::clock::{epoch_ms, now_ms};
#[cfg(test)]
use maki_server::projection::{Child, Input, Projected, Projection};
use maki_storage::id::MakiId;

use super::session::running_ids;
use super::{AUTH_EXPIRED_MSG, App, MAIN_CHAT, RESTORE_RUN_ID};
#[cfg(test)]
use crate::agent::Told;
use crate::chat::is_of_a_run;
use crate::components::messages::CallFacts;
use crate::components::permission_prompt::{Asker, ProjectAnswers};
use crate::components::{DisplayMessage, DisplayRole};
#[cfg(test)]
use crate::repaint::Dirty;

pub(super) const ANSWER_LOST: &str = "answered elsewhere first, your answer did not count";

/// What the tab holds of its agent's own events until the stream got there.
#[derive(Default)]
pub(super) struct Tapped {
    /// By the call that opened it, the session's own by [`MAIN_TASK_ID`].
    threads: HashMap<String, Thread>,
    /// Final results with a plugin state, by thread and call.
    results: HashMap<(String, String), Arc<ToolOutput>>,
    /// The calls that moved to the background, and what runs under them or
    /// was opened off any turn.
    off_the_turn: HashSet<String>,
    /// The agent is in a run of the session.
    in_run: bool,
    /// How many of the session's runs its agent said ended. The stream tells
    /// each of them once too, and several can share a run id. A failure outside
    /// any run counts as none, since the stream may skip it in a gap.
    ends_heard: usize,
    /// What plugins have yet to hear: the end of a run the stream has yet to
    /// tell, then all that came after it.
    unannounced: VecDeque<Announcement>,
}

impl Tapped {
    /// Which run of the session ends with `event`, `None` for no end of one.
    fn end_of_run(&mut self, event: &AgentEvent) -> Option<usize> {
        match event {
            AgentEvent::RunStarted { .. } => {
                self.in_run = true;
                None
            }
            AgentEvent::Done { .. } | AgentEvent::Error { .. } => {
                mem::take(&mut self.in_run).then(|| {
                    self.ends_heard += 1;
                    self.ends_heard
                })
            }
            _ => None,
        }
    }

    /// The run of `thread` went on or is over, so it waits on no login.
    pub(super) fn forget_login(&mut self, thread: &str) {
        if let Some(thread) = self.threads.get_mut(thread) {
            thread.lapsed = None;
        }
    }

    #[cfg(test)]
    pub(super) fn holds_results(&self) -> bool {
        !self.results.is_empty()
    }

    #[cfg(test)]
    pub(super) fn awaits_no_login(&self) -> bool {
        self.threads.values().all(|thread| thread.lapsed.is_none())
    }
}

#[derive(Default)]
struct Thread {
    /// How to reach a subagent that has no chat yet. A chat has its own.
    info: Option<SubagentInfo>,
    /// The live bufs of a subagent that has no chat yet, by call.
    bufs: Vec<(String, Arc<SharedBuf>)>,
    /// The message it committed last.
    last_commit: Option<String>,
    /// Its chat cannot be parked while Esc has it swept, only once the receipt
    /// of its call adopts it.
    lapsed: Option<LapsedLogin>,
}

/// An event for the plugins.
struct Announcement {
    /// Which end of a run it is, see [`Tapped::end_of_run`]. `None` for any
    /// other event, which only waits for those before it.
    end: Option<usize>,
    session: MakiId,
    envelope: Envelope,
    origin: Option<RunOrigin>,
}

/// A run that waits on expired credentials.
struct LapsedLogin {
    /// How to retry it once its chat is taken back.
    info: Option<SubagentInfo>,
    /// What its thread committed last, so the row goes below that.
    after: Option<String>,
    parked: bool,
}

/// The task an event belongs to: a transcript names it itself, every other
/// event through its subagent stamp.
fn task_id_of(envelope: &Envelope) -> Option<&str> {
    match &envelope.event {
        AgentEvent::SubagentHistory { tool_use_id, .. } => Some(tool_use_id.as_str()),
        _ => envelope
            .subagent
            .as_ref()
            .map(|s| s.parent_tool_use_id.as_str()),
    }
}

/// The message a history ends with after `event` changed it.
fn last_commit(event: &AgentEvent) -> Option<&String> {
    match event {
        AgentEvent::HistoryAppended { message } => message.message_id.as_ref(),
        AgentEvent::HistoryReplaced { messages } => messages.last()?.message_id.as_ref(),
        AgentEvent::HistoryCut { keep_through, .. } => keep_through.as_ref(),
        _ => None,
    }
}

/// Whether `known` already has all that `info` brings.
fn is_known(known: &SubagentInfo, info: &SubagentInfo) -> bool {
    Arc::ptr_eq(&known.control, &info.control)
        && (known.answer_tx.is_some() || info.answer_tx.is_none())
        && (known.opts.is_some() || info.opts.is_none())
}

/// Turns the agent's events into the session's without a host, for tests that
/// feed the tab nothing else.
#[cfg(test)]
pub(super) type TabProjection = Projection<fn() -> String>;

#[cfg(test)]
pub(super) fn projection() -> TabProjection {
    Projection::new(|| MakiId::generate().to_string(), SessionTotals::default())
}

/// No log numbers these events, and nothing reads their number.
#[cfg(test)]
fn unnumbered(Projected { origin, event }: Projected, run: Option<u64>) -> Told {
    let event = Sequenced {
        seq: Seq(0),
        origin,
        by: None,
        event,
    };
    Told { event, run }
}

/// What a host tells of `envelope`, whose run goes by the same id there.
#[cfg(test)]
pub(super) fn project(projection: &mut TabProjection, envelope: Envelope) -> Vec<Told> {
    let Envelope {
        event,
        subagent,
        run_id,
    } = envelope;
    let child = subagent.as_ref().map(|info| Child {
        info,
        started_at: epoch_ms(info.control.opened()),
    });
    let input = Input::Agent {
        event,
        subagent: child,
        at: now_ms(),
    };
    let projected = projection.project(input).into_iter();
    projected
        .map(|event| unnumbered(event, Some(run_id)))
        .collect()
}

/// What the host tells of a prompt a run read, which the agent says without
/// its item.
#[cfg(test)]
fn read_from_queue(item: QueueItemId, input: PromptInput) -> [SessionEvent; 2] {
    let text = input.text.clone();
    let queued = QueueItem {
        id: item.clone(),
        by: None,
        work: QueuedWork::Prompt {
            input,
            mode: Mode::Build,
            workflow: false,
            command: None,
        },
        steer: false,
    };
    let steered = SessionEvent::Steered {
        kind: SteerKind::Interrupted,
        text,
        item: Some(item),
    };
    let queue = SessionEvent::Queue {
        items: vec![queued],
    };
    [queue, steered]
}

#[cfg(test)]
impl App {
    pub(crate) fn told(&self) -> &SessionView {
        &self.view
    }

    pub(crate) fn flash_text(&self) -> Option<&str> {
        self.status_bar.flash_text()
    }

    /// What the tab still waits to hear, by the field that holds it.
    pub(crate) fn tracked(&self) -> Vec<&'static str> {
        [
            ("results", !self.tapped.results.is_empty()),
            ("unannounced", !self.tapped.unannounced.is_empty()),
            ("pending_rewind", self.pending_rewind.is_some()),
            ("unforgotten", !self.unforgotten.is_empty()),
            ("retry_info", self.retry_info.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, held)| held.then_some(name))
        .collect()
    }

    /// The tab without a host: each agent event is recorded, projected as the
    /// host would, and followed. `heard` is that of [`App::follow`].
    pub(crate) fn hear(&mut self, envelope: Envelope, mut heard: impl FnMut(&SessionEvent)) {
        // Nothing here reorders runs, so all before the tab's own are left.
        self.first_live = self.first_live.max(self.run_id);
        self.record(envelope.duplicate());
        // The host tells a missed rewind to the client that asked alone.
        if envelope.run_id == RESTORE_RUN_ID
            || envelope.run_id < self.runs_from
            || matches!(envelope.event, AgentEvent::RewindMissed)
        {
            return;
        }
        let run_id = envelope.run_id;
        self.root_cut = run_id < self.first_live;
        if matches!(envelope.event, AgentEvent::RunStarted { .. }) {
            self.queue.start_drawn();
        }
        let read = match &envelope.event {
            AgentEvent::QueueItemConsumed { text, images } if envelope.subagent.is_none() => {
                let item = self.queue.waiting(text);
                let item = item.unwrap_or_else(|| QueueItemId(MakiId::generate().to_string()));
                let input = PromptInput {
                    text: text.clone(),
                    images: images.iter().map(Into::into).collect(),
                };
                Some(read_from_queue(item, input))
            }
            _ => None,
        };
        let mut told = project(&mut self.projection, envelope);
        for event in read.into_iter().flatten() {
            let event = Projected {
                origin: None,
                event,
            };
            told.push(unnumbered(event, Some(run_id)));
        }
        for told in told {
            self.follow(told, &mut heard);
        }
    }

    /// What the live tool bufs gained since the last look.
    pub(super) fn tick_projection(&mut self) -> Dirty {
        let sampled = self.projection.sample();
        let dirty = Dirty::from(!sampled.is_empty());
        for event in sampled {
            self.follow(unnumbered(event, None), |_| {});
        }
        dirty
    }
}

impl App {
    /// One event of the tab's agent, or of what runs under it.
    ///
    /// The stream outlives a session swap, so what the session before this
    /// one still runs in the background speaks here too.
    pub(crate) fn record(&mut self, envelope: Envelope) {
        if envelope.run_id == RESTORE_RUN_ID {
            self.restored(envelope.event);
            return;
        }
        if envelope.run_id < self.runs_from {
            return;
        }
        if let AgentEvent::TurnComplete(turn) = &envelope.event {
            // A run the tab stopped following still bills.
            let billed = turn
                .usage
                .billed_with_subsidised_list_cost(turn.cost, turn.subsidised_list_cost);
            self.state
                .session_mut()
                .add_model_usage(&turn.model, &turn.provider, billed);
        }
        let mut end = None;
        let is_root = envelope.subagent.is_none();
        if is_root {
            self.least_run = self.least_run.max(envelope.run_id);
            end = self.tapped.end_of_run(&envelope.event);
            if matches!(envelope.event, AgentEvent::HistoryReplaced { .. }) {
                self.outlived.extend(running_ids(&self.chats));
            }
        }
        let is_followed = self.records(&envelope);
        if is_followed {
            self.store(&envelope);
        }
        self.keep(&envelope);
        // Plugins hear every turn start and end, one Esc cut too.
        let starts = is_root && matches!(envelope.event, AgentEvent::RunStarted { .. });
        if is_followed || starts || end.is_some() {
            self.announce(envelope, end);
        }
    }

    /// Keeps what the session file needs.
    fn store(&mut self, envelope: &Envelope) {
        match &envelope.event {
            AgentEvent::SubagentHistory {
                tool_use_id,
                messages,
            } => self.state.session_mut().set_subagent_messages(
                tool_use_id.clone(),
                messages.clone(),
                tool_use_ids,
            ),
            AgentEvent::ToolDone(done) => self
                .state
                .session_mut()
                .insert_tool_output(done.id.clone(), Arc::clone(&done.output)),
            _ => {}
        }
    }

    /// The autocmds of `envelope`, which is the `end` of that many runs. An end
    /// waits until the stream told it, or a handler that submits a prompt meets
    /// a tab that still reads as streaming. What comes after waits behind it, so
    /// plugins hear all in order.
    fn announce(&mut self, envelope: Envelope, end: Option<usize>) {
        let is_due =
            self.tapped.unannounced.is_empty() && end.is_none_or(|end| end <= self.ends_told());
        let origin = self.runs.observe(&envelope);
        let session = self.state.session.id;
        if is_due {
            agent_autocmd::dispatch(&self.lua_event_handle, &session, &envelope, origin);
        } else if host_event_for(&envelope.event, task_id_of(&envelope), origin).is_some() {
            let origin = origin.cloned();
            self.tapped.unannounced.push_back(Announcement {
                end,
                session,
                envelope,
                origin,
            });
        }
    }

    /// How many of the session's runs the stream told the end of so far. A
    /// rebuilt catch-up tells every run again, so none is ever missed.
    fn ends_told(&self) -> usize {
        let runs = self.view.root.runs.iter();
        runs.filter(|record| record.ended.is_some()).count()
    }

    /// The autocmds that waited on an end the stream told since.
    pub(super) fn announce_told(&mut self) {
        if self.tapped.unannounced.is_empty() {
            return;
        }
        let told = self.ends_told();
        let waiting = &mut self.tapped.unannounced;
        let is_due = |waiting: &&Announcement| waiting.end.is_none_or(|end| end <= told);
        let due = waiting.iter().take_while(is_due).count();
        let due: Vec<Announcement> = waiting.drain(..due).collect();
        self.dispatch_announcements(due);
    }

    fn dispatch_announcements(&self, due: impl IntoIterator<Item = Announcement>) {
        for announcement in due {
            agent_autocmd::dispatch(
                &self.lua_event_handle,
                &announcement.session,
                &announcement.envelope,
                announcement.origin.as_ref(),
            );
        }
    }

    /// Another session takes the tab, so what still waits on the stream of the
    /// one before waits for nothing.
    pub(super) fn forget_tapped(&mut self) {
        let tapped = mem::take(&mut self.tapped);
        self.dispatch_announcements(tapped.unannounced);
    }

    /// Whether an event is of the run the tab follows, or of a task that is
    /// off the turn. The receipt of a move racing Esc lands after the run it
    /// moved out of, and its task lives on.
    fn records(&mut self, envelope: &Envelope) -> bool {
        let is_followed = envelope.run_id >= self.first_live;
        let Some(task) = task_id_of(envelope) else {
            let AgentEvent::ToolDone(done) = &envelope.event else {
                return is_followed;
            };
            let is_moved =
                done.backgrounded && (is_followed || self.chats[MAIN_CHAT].has_tool(&done.id));
            if is_moved {
                self.tapped.off_the_turn.insert(done.id.clone());
            }
            return is_followed || is_moved;
        };
        if self.deleted_tasks.contains(task) {
            return false;
        }
        let off_the_turn = &mut self.tapped.off_the_turn;
        let started_by = envelope
            .subagent
            .as_ref()
            .and_then(|info| info.parent_call.as_ref());
        let opened_there = matches!(envelope.event, AgentEvent::SubagentOpened)
            || started_by.is_some_and(|call| off_the_turn.contains(call));
        if opened_there && !off_the_turn.contains(task) {
            off_the_turn.insert(task.to_owned());
        }
        is_followed || off_the_turn.contains(task) || self.is_off_the_turn(task)
    }

    /// Keeps what the chats need and no `SessionEvent` has, and gives it to
    /// them when the stream got there first.
    fn keep(&mut self, envelope: &Envelope) {
        let Envelope {
            event,
            subagent,
            run_id,
        } = envelope;
        if let AgentEvent::MovedCallEnded {
            id,
            done: Some(done),
            ..
        } = event
        {
            self.keep_result(subagent.as_ref(), id, &done.output);
        }
        // Only a thread of its own outlives the run the tab stopped following.
        if subagent.is_none() && *run_id < self.first_live {
            return;
        }
        let thread = subagent
            .as_ref()
            .map_or(MAIN_TASK_ID, |info| info.parent_tool_use_id.as_str());
        if let Some(info) = subagent {
            self.keep_handles(info, event);
        }
        if let Some(message) = last_commit(event) {
            self.tap(thread).last_commit = Some(message.clone());
        }
        // The run went on, or it is gone.
        if is_of_a_run(event) || matches!(event, AgentEvent::StreamClosed) {
            self.tapped.forget_login(thread);
            if let Some(idx) = self.chat_of_thread(thread) {
                self.chats[idx].unpark(event);
            }
        }
        match event {
            AgentEvent::ToolDone(done) => self.bring_stored(thread, done),
            AgentEvent::LiveToolBuf { id, body } => match self.chat_of_thread(thread) {
                Some(idx) => self.chats[idx].watch_buf(id.clone(), Arc::clone(body)),
                None => self.tap(thread).bufs.push((id.clone(), Arc::clone(body))),
            },
            AgentEvent::AuthRequired => {
                let thread = self.tap(thread);
                thread.lapsed = Some(LapsedLogin {
                    info: subagent.clone(),
                    after: thread.last_commit.clone(),
                    parked: false,
                });
                self.park_lapsed();
            }
            _ => {}
        }
    }

    fn tap(&mut self, thread: &str) -> &mut Thread {
        self.tapped.threads.entry(thread.to_owned()).or_default()
    }

    /// The chat that draws `thread`. `None` for one the tab does not follow, or
    /// not yet.
    fn chat_of_thread(&self, thread: &str) -> Option<usize> {
        if thread == MAIN_TASK_ID {
            return Some(MAIN_CHAT);
        }
        self.tab_of_call(None, thread)
            .filter(|&idx| self.follows_chat(idx))
    }

    /// The subagent session behind `thread`, `None` for the session's own and
    /// one the stream has yet to name.
    fn child_of(&self, thread: &str) -> Option<SessionId> {
        let mut subagents = self.view.subagents.values();
        subagents
            .find(|subagent| subagent.origin.parent_tool_call.0 == *thread)
            .map(|subagent| subagent.origin.child.clone())
    }

    /// The thread `child` is, the reverse of [`Self::child_of`].
    pub(super) fn thread_of(&self, child: Option<&SessionId>) -> &str {
        child
            .and_then(|child| self.view.subagents.get(child))
            .map_or(MAIN_TASK_ID, |subagent| {
                subagent.origin.parent_tool_call.0.as_str()
            })
    }

    /// Every event of a subagent brings them, so only news is kept.
    fn keep_handles(&mut self, info: &SubagentInfo, event: &AgentEvent) {
        let id = &info.parent_tool_use_id;
        if let Some(idx) = self.chat_of_thread(id) {
            self.chats[idx].take_handles(info);
            return;
        }
        if matches!(event, AgentEvent::StreamClosed) {
            return;
        }
        let kept = &mut self.tap(id).info;
        if kept.as_ref().is_none_or(|known| !is_known(known, info)) {
            *kept = Some(info.clone());
        }
    }

    /// Gives the chat of the subagent `id` opened what was kept for it.
    pub(super) fn hand_over(&mut self, idx: usize, id: &str) {
        let Some(thread) = self.tapped.threads.get_mut(id) else {
            return;
        };
        if let Some(info) = thread.info.take() {
            self.chats[idx].take_handles(&info);
        }
        for (call, buf) in thread.bufs.drain(..) {
            self.chats[idx].watch_buf(call, buf);
        }
    }

    /// The chat of the subagent `id` opened was ended, and taken back since.
    pub(super) fn resume_chat(&mut self, idx: usize, id: &str) {
        let thread = self.tapped.threads.get_mut(id);
        if let Some(lapsed) = thread.and_then(|thread| thread.lapsed.as_mut()) {
            lapsed.parked = false;
            if let Some(info) = &lapsed.info {
                self.chats[idx].take_handles(info);
            }
        }
        self.hand_over(idx, id);
    }

    /// The subagent `id` opened said its last word.
    pub(super) fn forget_subagent(&mut self, id: &str) {
        self.tapped.threads.remove(id);
    }

    /// Draws `call` again if the stream drew it before its output was stored,
    /// so its row shares that output and has the plugin state in it. The row of
    /// a moved call converts its output anyway, so only state is news to it.
    fn bring_stored(&mut self, thread: &str, done: &ToolDoneEvent) {
        let child = self.child_of(thread);
        let has_state = done.output.state().is_some();
        let drawn = self
            .call_in(child.as_ref(), &done.id)
            .filter(|state| state.call.output.is_some())
            .filter(|state| state.call.moved_at.is_none() || has_state)
            .map(|state| state.call.clone());
        if let Some(call) = drawn
            && let Some(idx) = self.chat_of_thread(thread)
        {
            self.draw_call(idx, child.as_ref(), &call);
        }
    }

    /// The final result of a moved call, for the plugin state in it.
    fn keep_result(&mut self, subagent: Option<&SubagentInfo>, id: &str, output: &Arc<ToolOutput>) {
        if output.state().is_none() {
            return;
        }
        let thread = subagent.map_or(MAIN_TASK_ID, |info| info.parent_tool_use_id.as_str());
        let child = self.child_of(thread);
        let ended = self
            .call_in(child.as_ref(), id)
            .filter(|state| state.call.ended_at.is_some())
            .map(|state| state.call.clone());
        let Some(call) = ended else {
            let key = (thread.to_owned(), id.to_owned());
            self.tapped.results.insert(key, Arc::clone(output));
            return;
        };
        if let Some(tab) = self.tab_of_call(child.as_ref(), id) {
            let facts = CallFacts {
                stored: Some(output),
                ..CallFacts::default()
            };
            self.chats[tab].moved_call_ended(&call, facts);
        }
    }

    /// See [`Self::keep_result`].
    pub(super) fn take_result(&mut self, thread: &str, call: &str) -> Option<Arc<ToolOutput>> {
        let key = (thread.to_owned(), call.to_owned());
        self.tapped.results.remove(&key)
    }

    /// Lets go of the results of the session's calls that are over, but for those `waits`
    /// names. A call a rewind cut goes on until its work ends, and nothing tells of that
    /// end, so nobody else would take what it left.
    pub(super) fn drop_results(&mut self, waits: impl Fn(&str) -> bool) {
        let results = &mut self.tapped.results;
        results.retain(|(thread, call), _| thread != MAIN_TASK_ID || waits(call));
    }

    /// A restore reply goes to the chats that have the tool.
    fn restored(&mut self, event: AgentEvent) {
        let (id, snapshot, theme_gen, is_header) = match event {
            AgentEvent::ToolSnapshot {
                id,
                snapshot,
                theme_gen,
            } => (id, snapshot, theme_gen, false),
            AgentEvent::ToolHeaderSnapshot {
                id,
                snapshot,
                theme_gen,
            } => (id, snapshot, theme_gen, true),
            _ => return,
        };
        let mut delivered = false;
        for chat in self.chats.iter_mut().filter(|chat| chat.has_tool(&id)) {
            delivered = true;
            if is_header {
                chat.tool_header_snapshot(&id, snapshot.clone(), theme_gen);
            } else {
                chat.tool_snapshot(&id, snapshot.clone(), theme_gen);
            }
        }
        if !delivered {
            tracing::debug!(tool_id = %id, "restore snapshot dropped: no chat has this tool");
        }
    }

    fn ask_permission(
        &mut self,
        asker: Asker,
        tool: ToolKey,
        scopes: Vec<String>,
        reason: Option<String>,
    ) {
        let project_answers =
            ProjectAnswers::new(self.permissions.project_is_trusted(), &self.trust);
        self.open_prompt(|app| {
            app.permission_prompt
                .push(asker, tool, scopes, project_answers, reason);
        });
    }

    /// The host asks about a call of the session, or of the subagent the
    /// call `subagent` opened. The answer goes back as a command, so every
    /// client sees it settled. A resubscribe can announce an ask again, even
    /// one whose answer is on its way.
    pub(crate) fn host_permission(
        &mut self,
        ask: AskId,
        subagent: Option<String>,
        permission: PermissionAsk,
    ) {
        if self.permission_prompt.holds(&ask) || self.answered_asks.contains(&ask) {
            return;
        }
        let PermissionAsk {
            tool_call,
            tool,
            scopes,
            reason,
            ..
        } = permission;
        let tool = ToolKey::parse(&tool).unwrap_or_else(|_| ToolKey::Native(tool.into()));
        let asker = Asker {
            id: tool_call.0,
            subagent_id: subagent,
            ask,
        };
        self.ask_permission(asker, tool, scopes, reason);
    }

    /// The host settled `ask`. When another client answered it while it was
    /// on screen, or before the tab's own answer, `note` says where, and the
    /// guidance the user was typing for it stays as a draft in the input.
    pub(crate) fn ask_resolved(&mut self, ask: &AskId, note: Option<String>) {
        let answered = self.answered_asks.remove(ask);
        let withdrawn = self.permission_prompt.withdraw(ask);
        if !answered && withdrawn.is_none() {
            return;
        }
        if let Some(draft) = withdrawn.and_then(|withdrawn| withdrawn.draft) {
            self.keep_draft(&draft);
        }
        if let Some(note) = note {
            self.flash(note);
        }
    }

    /// The host refused the tab's answer to `ask`, which another answer
    /// settled first. Said only when its `AskResolved` has not said it.
    pub(crate) fn answer_lost(&mut self, ask: &AskId) {
        if self.answered_asks.remove(ask) {
            self.flash(ANSWER_LOST.to_owned());
        }
    }

    /// A catch-up the host rebuilt from its fold announced `standing`, the
    /// only asks still pending, so every other one was settled while the
    /// tab was away.
    pub(crate) fn asks_standing(&mut self, standing: &[AskId]) {
        let settled: Vec<AskId> = self
            .permission_prompt
            .asks()
            .filter(|ask| !standing.contains(ask))
            .cloned()
            .collect();
        for ask in &settled {
            self.ask_resolved(ask, None);
        }
        self.answered_asks.retain(|ask| standing.contains(ask));
    }

    /// Joins `draft` to what the input holds, below it, so neither is lost.
    fn keep_draft(&mut self, draft: &str) {
        let buffer = &mut self.input_box.buffer;
        buffer.move_to_end();
        if !buffer.value().trim().is_empty() {
            buffer.add_line();
        }
        buffer.insert_text(draft);
    }

    /// Parks the chats whose login lapsed, each once its stream told all that
    /// came before.
    pub(super) fn park_lapsed(&mut self) {
        let due: Vec<(String, usize)> = self
            .tapped
            .threads
            .iter()
            .filter_map(|(id, thread)| Some((id, thread.lapsed.as_ref()?)))
            .filter(|(_, lapsed)| !lapsed.parked)
            .filter_map(|(thread, lapsed)| {
                let idx = self.chat_of_thread(thread)?;
                let told = if idx == MAIN_CHAT {
                    &self.view.root
                } else {
                    self.view.children.get(&self.child_of(thread)?)?
                };
                let caught_up = lapsed.after.as_ref().is_none_or(|after| {
                    let mut newest_first = told.transcript.iter().rev();
                    newest_first.any(|committed| committed.id.0 == *after)
                });
                caught_up.then(|| (thread.clone(), idx))
            })
            .collect();
        for (thread, idx) in due {
            if let Some(lapsed) = &mut self.tap(&thread).lapsed {
                lapsed.parked = true;
            }
            self.park_for_auth(idx);
        }
    }

    fn park_for_auth(&mut self, chat_idx: usize) {
        self.chats[chat_idx].push(DisplayMessage::new(
            DisplayRole::Error,
            AUTH_EXPIRED_MSG.into(),
        ));
        if self.answer_channel(chat_idx).is_none() {
            return;
        }
        if chat_idx != MAIN_CHAT {
            self.main_chat().push(DisplayMessage::new(
                DisplayRole::Error,
                AUTH_EXPIRED_MSG.into(),
            ));
        }
        let park = |app: &mut Self| app.chats[chat_idx].auth_parked = true;
        if self.chats[chat_idx].plugin.is_none() {
            self.open_prompt(park);
        } else {
            park(self);
        }
    }
}
