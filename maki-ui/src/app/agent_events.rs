//! What the agent says that no `SessionEvent` carries yet, kept from the
//! tab's own copy of its events: stored outputs with their plugin state,
//! subagent transcripts, usage by model, autocmds, a subagent's live handles
//! and lapsed logins. The rest is projected to `SessionEvent`s here, and
//! [`App::follow`] draws those.

use std::sync::Arc;

use maki_agent::{AgentEvent, Envelope, SharedBuf, SubagentInfo, ToolOutput};
use maki_config::ToolKey;
use maki_protocol::{
    AskId, Image, Mode, PermissionAsk, PromptInput, QueueItem, QueueItemId, QueuedWork, Seq,
    Sequenced, SessionEvent, SessionTotals, SteerKind,
};
use maki_server::clock::{epoch_ms, now_ms};
use maki_server::projection::{Child, Input, Projected, Projection};
use maki_storage::id::MakiId;

use super::{AUTH_EXPIRED_MSG, App, MAIN_CHAT, RESTORE_RUN_ID};
use crate::chat::is_of_a_run;
use crate::components::permission_prompt::{Asker, ProjectAnswers};
use crate::components::{DisplayMessage, DisplayRole};
use crate::repaint::Dirty;

pub(super) const ANSWER_LOST: &str = "answered elsewhere first, your answer did not count";

/// Turns the agent's events into the session's inside the tab, until the tab
/// reads the host's stream.
pub(super) type TabProjection = Projection<fn() -> String>;

pub(super) fn projection() -> TabProjection {
    Projection::new(|| MakiId::generate().to_string(), SessionTotals::default())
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

/// No log numbers the tab's own events, and nothing reads their number.
fn unnumbered(Projected { origin, event }: Projected) -> Sequenced {
    Sequenced {
        seq: Seq(0),
        origin,
        by: None,
        event,
    }
}

/// The host's queue says which item a run read, and the agent only what it
/// said, so an item is made up for it.
fn read_from_queue(text: &str, images: &[Image]) -> [SessionEvent; 2] {
    let id = QueueItemId(MakiId::generate().to_string());
    let input = PromptInput {
        text: text.to_owned(),
        images: images.to_vec(),
    };
    let queued = QueueItem {
        id: id.clone(),
        by: None,
        work: QueuedWork::Prompt {
            input,
            mode: Mode::Build,
            workflow: false,
            command: None,
        },
        steer: false,
    };
    [
        SessionEvent::Queue {
            items: vec![queued],
        },
        SessionEvent::Steered {
            kind: SteerKind::Interrupted,
            text: text.to_owned(),
            item: Some(id),
        },
    ]
}

/// What an event hands the tab that its projection drops.
enum Handed {
    Nothing,
    Read { text: String, images: Vec<Image> },
    LoginLapsed,
    Buf { call: String, buf: Arc<SharedBuf> },
}

impl Handed {
    fn by(event: &AgentEvent, is_root: bool) -> Self {
        match event {
            AgentEvent::QueueItemConsumed { text, images } if is_root => Self::Read {
                text: text.clone(),
                images: images.iter().map(Image::from).collect(),
            },
            AgentEvent::AuthRequired => Self::LoginLapsed,
            AgentEvent::LiveToolBuf { id, body } => Self::Buf {
                call: id.clone(),
                buf: Arc::clone(body),
            },
            _ => Self::Nothing,
        }
    }
}

impl App {
    /// One event of the tab's agent, or of what runs under it. `told` hears
    /// the events of the session's own run that the tab follows.
    ///
    /// The stream outlives a session swap, so what the session before this
    /// one still runs in the background speaks here too.
    pub(crate) fn hear(&mut self, envelope: Envelope, mut told: impl FnMut(&SessionEvent)) {
        if envelope.run_id == RESTORE_RUN_ID {
            self.restored(envelope.event);
            return;
        }
        // Its host flashes why, see `App::rewind_skipped`.
        if envelope.run_id < self.runs_from || matches!(envelope.event, AgentEvent::RewindMissed) {
            return;
        }
        self.record(&envelope);
        let cut = envelope.run_id != self.run_id;
        let Envelope {
            event, subagent, ..
        } = envelope;
        let is_root = subagent.is_none();
        let handed = Handed::by(&event, is_root);
        let final_output = self.final_output(&event, subagent.as_ref());
        // The subagent went on, or it is gone.
        if let Some(info) = &subagent
            && (is_of_a_run(&event) || matches!(event, AgentEvent::StreamClosed))
        {
            self.lapsed_logins.remove(&info.parent_tool_use_id);
        }
        if let Some(idx) = self.speaker(subagent.as_ref(), cut) {
            self.chats[idx].unpark(&event);
        }
        let child = subagent.as_ref().map(|info| Child {
            info,
            started_at: epoch_ms(info.control.opened()),
        });
        let mut projected = self.projection.project(Input::Agent {
            event,
            subagent: child,
            at: now_ms(),
        });
        if let Handed::Read { text, images } = &handed {
            projected.extend(read_from_queue(text, images).map(|event| Projected {
                origin: None,
                event,
            }));
        }
        for event in projected.into_iter().map(unnumbered) {
            if is_root && !cut && event.origin.is_none() {
                told(&event.event);
            }
            self.follow(event, cut, final_output.clone());
        }
        if matches!(handed, Handed::LoginLapsed)
            && let Some(info) = &subagent
        {
            self.lapsed_logins
                .insert(info.parent_tool_use_id.clone(), info.clone());
        }
        let Some(idx) = self.speaker(subagent.as_ref(), cut) else {
            return;
        };
        if let Some(info) = &subagent {
            self.take_handles(idx, info);
        }
        match handed {
            Handed::LoginLapsed => self.park_for_auth(idx),
            Handed::Buf { call, buf } => self.chats[idx].watch_buf(call, buf),
            Handed::Nothing | Handed::Read { .. } => {}
        }
    }

    /// The final result of the moved call whose end `event` tells, for the
    /// plugin state in it, which no `SessionEvent` carries. An end that beat
    /// its receipt is told along with the receipt.
    fn final_output(
        &self,
        event: &AgentEvent,
        subagent: Option<&SubagentInfo>,
    ) -> Option<Arc<ToolOutput>> {
        match event {
            AgentEvent::MovedCallEnded { done, .. } => {
                done.as_ref().map(|done| Arc::clone(&done.output))
            }
            AgentEvent::ToolDone(receipt) => {
                let session = subagent.map(|info| info.parent_tool_use_id.as_str());
                self.projection.held_result(session, &receipt.id).cloned()
            }
            _ => None,
        }
    }

    /// The chat an event of `subagent`, or of the session itself, is drawn
    /// in. `None` for a run or a subagent the tab no longer follows.
    fn speaker(&self, subagent: Option<&SubagentInfo>, cut: bool) -> Option<usize> {
        let Some(info) = subagent else {
            return (!cut).then_some(MAIN_CHAT);
        };
        self.tab_of_call(None, &info.parent_tool_use_id)
            .filter(|&idx| self.follows_chat(idx))
    }

    /// What the live tool bufs gained since the last look.
    pub(super) fn tick_projection(&mut self) -> Dirty {
        let sampled = self.projection.sample();
        let dirty = Dirty::from(!sampled.is_empty());
        for event in sampled.into_iter().map(unnumbered) {
            self.follow(event, false, None);
        }
        dirty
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

    /// Keeps what the session file and the plugins need. A run the tab
    /// stopped following still bills, and says nothing else.
    fn record(&mut self, envelope: &Envelope) {
        if let AgentEvent::TurnComplete(turn) = &envelope.event {
            let billed = turn
                .usage
                .billed_with_subsidised_list_cost(turn.cost, turn.subsidised_list_cost);
            self.state
                .session_mut()
                .add_model_usage(&turn.model, &turn.provider, billed);
        }
        if !self.records(envelope) {
            return;
        }
        let origin = self.runs.observe(envelope);
        maki_lua::agent_autocmd::dispatch(
            &self.lua_event_handle,
            &self.state.session.id,
            envelope,
            origin,
        );
        match &envelope.event {
            AgentEvent::SubagentHistory {
                tool_use_id,
                messages,
            } => self.state.session_mut().set_subagent_messages(
                tool_use_id.clone(),
                messages.clone(),
                |m| m.tool_uses().map(|(id, _, _)| id.to_owned()).collect(),
            ),
            AgentEvent::ToolDone(done) => self
                .state
                .session_mut()
                .insert_tool_output(done.id.clone(), Arc::clone(&done.output)),
            _ => {}
        }
    }

    /// Whether an event is of the run the tab follows, or of a task that is
    /// off the turn. The receipt of a move racing Esc lands after the run it
    /// moved out of, and its task lives on.
    fn records(&self, envelope: &Envelope) -> bool {
        let task = task_id_of(envelope);
        if task.is_some_and(|id| self.deleted_tasks.contains(id)) {
            return false;
        }
        let is_racing_receipt = || {
            task.is_none()
                && matches!(&envelope.event, AgentEvent::ToolDone(done)
                    if done.backgrounded && self.chats[MAIN_CHAT].has_tool(&done.id))
        };
        envelope.run_id == self.run_id
            || task.is_some_and(|id| self.is_off_the_turn(id))
            || is_racing_receipt()
    }

    /// A chat can open before its session speaks, and an ending takes the
    /// handles along, so each fills in from the first stamp that brings it.
    pub(super) fn take_handles(&mut self, idx: usize, info: &SubagentInfo) {
        let chat = &mut self.chats[idx];
        if chat.is_finished() {
            return;
        }
        if chat.answer_tx.is_none() {
            chat.answer_tx.clone_from(&info.answer_tx);
        }
        if chat.control.is_none() {
            chat.control = Some(Arc::clone(&info.control));
        }
        chat.opts = chat.opts.or(info.opts);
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

    pub(super) fn park_for_auth(&mut self, chat_idx: usize) {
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
