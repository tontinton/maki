//! What the tab gets beside the stream of its host, which [`App::follow`] draws: the
//! restored rows of plugins and the inboxes of subagents. Then the asks of the host.

use maki_agent::{AgentEvent, Envelope};
use maki_config::ToolKey;
use maki_protocol::{
    Ask, AskId, PendingAsk, PermissionAsk, ProjectAnswers as ToldAnswers, SessionId,
};
#[cfg(test)]
use maki_protocol::{
    Mode, PromptInput, QueueItem, QueueItemId, QueuedWork, Seq, Sequenced, SessionEvent,
    SessionTotals, SessionView, SteerKind,
};
#[cfg(test)]
use maki_server::clock::{epoch_ms, now_ms};
#[cfg(test)]
use maki_server::projection::{Child, Input, Projected, Projection};
#[cfg(test)]
use maki_storage::id::MakiId;

use super::elsewhere::project_answers;
use super::{App, MAIN_CHAT, RESTORE_RUNS_FROM};
#[cfg(test)]
use crate::agent::Told;
use crate::components::permission_prompt::{Asker, ProjectAnswers};
use crate::components::{DisplayMessage, DisplayRole};
#[cfg(test)]
use crate::repaint::Dirty;

pub(super) const ANSWER_LOST: &str = "answered elsewhere first, your answer did not count";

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
        let is_restore = envelope.run_id >= RESTORE_RUNS_FROM;
        if !is_restore && envelope.run_id >= self.runs_from {
            self.store_alone(&envelope.event, envelope.subagent.as_ref());
        }
        // As the host does, whose subagents live on as it tells of them.
        let _speaker = envelope.subagent.clone();
        self.record(envelope.duplicate());
        // The host tells a missed rewind to the client that asked alone.
        if is_restore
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
        self.store_subagents();
        self.refresh();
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
        if envelope.run_id >= RESTORE_RUNS_FROM {
            self.restored(envelope.run_id, envelope.event);
            return;
        }
        if envelope.run_id >= self.runs_from && envelope.subagent.is_none() {
            self.least_run = self.least_run.max(envelope.run_id);
        }
    }

    /// The subagent the call `call` opened, the running one of several.
    pub(super) fn child_of(&self, call: &str) -> Option<SessionId> {
        let subagents = self.view.subagents.values();
        subagents
            .filter(|subagent| subagent.origin.parent_tool_call.0 == *call)
            .max_by_key(|subagent| subagent.ended.is_none())
            .map(|subagent| subagent.origin.child.clone())
    }

    /// Has the queue panel of chat `idx` show what waits for the subagent `call` opened.
    pub(super) fn show_inbox(&mut self, idx: usize, call: &str) {
        let inbox = self.queue.inbox(call);
        #[cfg(test)]
        let inbox = inbox.or_else(|| self.alone.inbox(call));
        self.chats[idx].show_inbox(inbox);
    }

    /// The chat of the subagent `call` opened was ended, and taken back since.
    pub(super) fn resume_chat(&mut self, idx: usize, call: &str) {
        self.show_inbox(idx, call);
        self.show_logins(|_, chat| chat == idx);
    }

    /// What Lua drew goes to the chat that asked under `run` alone. Another one
    /// can have a call of the same id, and so can the session before this one.
    fn restored(&mut self, run: u64, event: AgentEvent) {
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
        let mut chats = self.chats.iter_mut();
        let asker = chats.find(|chat| chat.restore_run() == run && chat.has_tool(&id));
        let Some(chat) = asker else {
            tracing::debug!(tool_id = %id, "restore snapshot dropped: the row that asked is gone");
            return;
        };
        if is_header {
            chat.tool_header_snapshot(&id, snapshot, theme_gen);
        } else {
            chat.tool_snapshot(&id, snapshot, theme_gen);
        }
    }

    fn ask_permission(
        &mut self,
        asker: Asker,
        tool: ToolKey,
        scopes: Vec<String>,
        reason: Option<String>,
        told: &ToldAnswers,
    ) {
        let project_answers = match self.elsewhere {
            Some(_) => project_answers(told),
            None => ProjectAnswers::new(self.permissions.project_is_trusted(), &self.trust),
        };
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
            project_answers,
            ..
        } = permission;
        let tool = ToolKey::parse(&tool).unwrap_or_else(|_| ToolKey::Native(tool.into()));
        let asker = Asker {
            id: tool_call.0,
            subagent_id: subagent,
            ask,
        };
        self.ask_permission(asker, tool, scopes, reason, &project_answers);
    }

    /// Any other ask of the host, for one of its forms.
    pub(crate) fn host_form(&mut self, ask: AskId, asked: Ask) {
        // In this process the plugin that asks draws its own.
        if self.elsewhere.is_none()
            || self.host_forms.holds(&ask)
            || self.answered_asks.contains(&ask)
        {
            return;
        }
        self.open_prompt(|app| app.host_forms.push(ask, asked));
    }

    /// The host settled `ask`. When another client answered it while it was
    /// on screen, or before the tab's own answer, `note` says where, and the
    /// guidance the user was typing for it stays as a draft in the input.
    pub(crate) fn ask_resolved(&mut self, ask: &AskId, note: Option<String>) {
        let answered = self.answered_asks.remove(ask);
        let withdrawn = self.permission_prompt.withdraw(ask);
        let withdrawn = withdrawn.or_else(|| self.host_forms.withdraw(ask));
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
            .chain(self.host_forms.asks())
            .filter(|ask| !standing.contains(ask))
            .cloned()
            .collect();
        for ask in &settled {
            self.ask_resolved(ask, None);
        }
        self.answered_asks.retain(|ask| standing.contains(ask));
    }

    /// Joins `draft` to what the input holds, below it, so neither is lost.
    pub(super) fn keep_draft(&mut self, draft: &str) {
        let buffer = &mut self.input_box.buffer;
        buffer.move_to_end();
        if !buffer.value().trim().is_empty() {
            buffer.add_line();
        }
        buffer.insert_text(draft);
    }

    /// The chat whose run waits on `pending`, an expired login. `None` for one the
    /// user answered, and for a run the tab left: the host withdraws that ask as the
    /// run ends.
    fn chat_of_login(&self, pending: &PendingAsk) -> Option<usize> {
        if !matches!(pending.ask, Ask::Auth { .. }) || self.answered_asks.contains(&pending.id) {
            return None;
        }
        let Some(origin) = &pending.origin else {
            return (!self.root_cut).then_some(MAIN_CHAT);
        };
        let idx = self.chat_of_subagent(origin)?;
        (self.follows_chat(idx) && !self.chats[idx].is_finished()).then_some(idx)
    }

    /// The logins that wait for the user's Enter, each with the chat of its run.
    pub(super) fn lapsed_logins(&self) -> impl Iterator<Item = (&AskId, usize)> {
        let asks = self.view.asks.iter();
        asks.filter_map(|pending| Some((&pending.id, self.chat_of_login(pending)?)))
    }

    /// Tells the user what the lapsed logins `picks` names wait for. One of a
    /// subagent shows in the main chat too, where the user is.
    pub(super) fn show_logins(&mut self, picks: impl Fn(&AskId, usize) -> bool) {
        let lapsed = self.lapsed_logins().filter(|&(ask, idx)| picks(ask, idx));
        let chats: Vec<usize> = lapsed.map(|(_, idx)| idx).collect();
        for idx in chats {
            let row = DisplayMessage::new(DisplayRole::Error, self.login_expired());
            if idx != MAIN_CHAT {
                self.main_chat().push(row.clone());
            }
            self.chats[idx].push(row);
            if self.chats[idx].plugin.is_none() {
                self.open_prompt(|_| {});
            }
        }
    }
}
