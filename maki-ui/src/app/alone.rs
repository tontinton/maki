//! A tab without a host, for tests that feed it nothing but agent events. The recorder
//! of the host runs all the same, on what the tab hears and what the test puts into
//! its session, so what a test reads back is what a host stores.

use std::collections::HashMap;
use std::fs;
use std::mem;
use std::path::Path;
use std::sync::Arc;

use maki_agent::{
    AgentEvent, AgentInput, AgentMode, Delivery, Envelope, HistorySnapshot, InputSource,
    SessionControl, SessionDefaults, SessionMailbox, SessionSpend, SharedMessages, SubagentInfo,
};
use maki_lua::SessionEndReason;
use maki_protocol::{
    CommittedMessage, ConfigChange, DraftWriters, MessageId, Mode, PlanAct, PlanOffer, PromptInput,
    QueueItem, QueueItemId, QueuedWork, Seq, Sequenced, SessionEvent, SessionView, SpentOn,
    ToolCallId,
};
use maki_providers::{Message, Model, ThinkingConfig};
use maki_server::persist::{Recorder, Recording};
use maki_server::projection::{Projected, changed_inboxes, spent_by_model};
use maki_server::stored_message_id;
use maki_server::testing::stored_view;
use maki_storage::id::MakiId;
use maki_storage::sessions::{SessionClaim, SessionMeta, StoredThinking, StoredWriters};

use super::plugin_picker::PluginPicker;
use super::session_state::SessionState;
use super::{App, FLASH_NO_PLAN, MAIN_CHAT, Mode as TabMode, PlanState, agent_events};
use crate::agent::{Resync, Told};
use crate::components::Action;
use crate::components::host_forms::HostForms;
use crate::{AppSession, OpenSession};

/// What stands in for the host.
#[derive(Default)]
pub(crate) struct Alone {
    /// The right to write the session, and whether its file has it, until its recorder opens.
    pub(super) claimed: Option<(SessionClaim, bool)>,
    /// What the agent published, as the recorder reads it.
    transcript: SharedMessages,
    /// The inbox of each subagent, by the call that opened it, until its session closes.
    inboxes: HashMap<String, Arc<SessionControl>>,
    /// A real host has the session.
    pub(crate) is_hosted: bool,
    /// What the user did about the plan.
    pub(super) plan_acts: Vec<PlanAct>,
}

impl Alone {
    /// The one inbox of the subagent `info` is of. Tests give each event another, so the
    /// first stays.
    pub(super) fn inbox_of(&mut self, info: &SubagentInfo) -> Arc<SessionControl> {
        let inbox = self.inboxes.entry(info.parent_tool_use_id.clone());
        Arc::clone(inbox.or_insert_with(|| Arc::clone(&info.control)))
    }

    pub(super) fn inbox(&self, call: &str) -> Option<Arc<SessionControl>> {
        self.inboxes.get(call).cloned()
    }
}

impl App {
    /// Whether the queue leads to a host. Between a swap and its attach it still leads to the
    /// session before, which must hear nothing of this one.
    pub(super) fn has_host(&self) -> bool {
        match &self.mailbox {
            Some(_) => self.live_mailbox().is_some(),
            None => self.alone.is_hosted,
        }
    }

    /// An attached tab is on a session its host stores with `saved`.
    pub(crate) fn show_saved(&mut self, saved: Recorder) {
        self.saved = saved;
        self.alone.is_hosted = true;
        self.refresh();
        // A test can put a tab on a session it did not open.
        self.state.id = self.state.session.id;
    }

    /// Draws a session as the host of an attached tab opened it.
    pub(crate) fn show_opened(&mut self, told: Resync) {
        self.resync(Resync {
            attached: false,
            ..told
        });
        // The host measures the context only with the next turn.
        self.set_context_size(MAIN_CHAT, self.state.context_size);
        self.restore_draft();
    }

    /// Whether the session an attached tab starts on has something to bring back. One without
    /// a message still has what waited in it, a draft or prompts no run took.
    pub(crate) fn has_something_to_restore(&self) -> bool {
        self.has_content() || !self.view.draft.is_empty() || !self.stored_queue().is_empty()
    }

    /// Resume of an attached tab, whose agent has the history already.
    pub(crate) fn restore_resumed_session(&mut self) {
        self.open_alone();
        self.flush_restored_queue();
        for w in self.state.warnings.drain(..) {
            self.status_bar.flash(w);
        }
    }

    /// The mailbox of the session on screen. `None` until an agent serves it,
    /// which includes the gap between a session swap and its attach, so no
    /// session reads another's receipts.
    pub(super) fn live_mailbox(&self) -> Option<&SessionMailbox> {
        self.mailbox
            .as_ref()
            .filter(|mailbox| mailbox.session_id() == self.state.id)
    }

    /// The calls of the session that an agent of an attached tab still owes an answer.
    pub(super) fn owed_calls(&self) -> Vec<String> {
        let mailbox = self.live_mailbox();
        mailbox.map(SessionMailbox::unsettled).unwrap_or_default()
    }

    /// The host of an attached tab may hear of an Esc late.
    pub(super) fn cancel_wake(&self, stops_wake: bool) {
        match self.live_mailbox() {
            Some(mailbox) if stops_wake => mailbox.drop_due(),
            Some(mailbox) => mailbox.end_wake(),
            None => {}
        }
    }

    /// Nothing fires for the session any more. Returns it, for its `SessionEnd`, which has
    /// to be the last that plugins hear.
    pub(crate) fn silence_plugins(&mut self) -> MakiId {
        mem::take(&mut self.plugins).silence();
        self.state.id
    }

    /// What an attached tab knows better than the host as it leaves.
    pub(super) fn leave_attached(&mut self) {
        let shared = self.queue.leave_session();
        let mut leaving = shared.map(|shared| shared.left()).unwrap_or_default();
        // Only once the host takes nothing more, or it could claim the wake again.
        if let Some(mailbox) = self.live_mailbox() {
            mailbox.give_back_wake();
        }
        leaving.draft = Some(self.kept().draft);
        // Of a session whose agent died, whose queue the panel has no more.
        leaving
            .waiting
            .extend(self.recoverable_queue.iter().cloned());
        // The host may never get to some, or its agent died before.
        leaving.forgotten = self.deleted_tasks.iter().cloned().collect();
        self.saved.leave(leaving);
    }

    /// What the subagents spent that no host tells of. One whose process went before it had a
    /// chat has nothing to open, and only the file knows its cost.
    pub(super) fn untold_cost(&self) -> f64 {
        let is_told = |id: &str| {
            let mut told = self.view.subagents.values();
            told.any(|subagent| subagent.origin.parent_tool_call.0 == id)
        };
        let stored = self.saved.session();
        let kept = stored.iter().flat_map(|stored| stored.subagents());
        let untold = kept.filter(|kept| !is_told(&kept.tool_use_id));
        untold.filter_map(|kept| kept.cost).sum()
    }

    /// Reads back what the host stored, into the session tests look at.
    pub(crate) fn refresh(&mut self) {
        self.keep_alone();
        if let Some(session) = self.saved.session() {
            self.state.session = session;
        }
    }

    /// Opens the recorder of a session that has none, and again when the test changed
    /// the session behind its back. No event tells of messages a test puts into the session
    /// or into the history of the agent, so the fold gets them here.
    fn keep_alone(&mut self) {
        let is_touched = self.state.take_touched();
        if self.alone.is_hosted {
            return;
        }
        if is_touched || self.saved.session().is_none() {
            self.record_alone();
        }
        if is_touched {
            self.view.root.transcript = committed(&self.state.session);
        }
        let published = self.shared_history.as_ref().map(|it| it.load_full());
        let news = published.filter(|it| !Arc::ptr_eq(it, &self.alone.transcript.load()));
        if let Some(news) = news {
            self.view.root.transcript = committed_by(self.state.id, &news.messages);
            self.alone.transcript.store(news);
        }
    }

    /// What the host of a tab that opens the session would tell it first.
    pub(crate) fn open_alone(&mut self) {
        if self.alone.is_hosted {
            return;
        }
        let mailbox = self.live_mailbox().cloned();
        let queued_end = |call: &str| mailbox.as_ref()?.queued_end(call);
        let mut view = stored_view(&self.state.session, queued_end);
        let meta = &self.state.session.meta;
        view.draft = meta.input_draft.clone().unwrap_or_default();
        view.draft_writers = meta.input_draft_writers.map(told_writers);
        view.plan_file = self.kept().plan;
        view.spend = self.spend_saved();
        // The files and servers they come from are not the session's.
        view.commands.clone_from(&self.view.commands);
        self.show_opened(Resync {
            view: Box::new(view),
            run: None,
            attached: true,
            missed_end: false,
            rewind_taken: None,
        });
    }

    fn record_alone(&mut self) {
        let session = &mut self.state.session;
        let id = session.id;
        name_messages(session);
        let had = self.saved.session().filter(|had| had.id == id);
        let had = had.and_then(|_| self.saved.take());
        let had = had.map(|taken| (taken.claim, false));
        let claimed = had.or_else(|| self.alone.claimed.take().filter(|it| it.0.id() == id));
        let acquire = || SessionClaim::acquire(id, &self.storage).ok();
        let claimed = claimed.or_else(|| Some((acquire()?, false)));
        let Some((claim, is_on_disk)) = claimed else {
            return;
        };
        self.alone.transcript.store(Arc::new(HistorySnapshot {
            messages: Arc::clone(session.shared_messages()),
            frame: session.frame().cloned(),
            ..HistorySnapshot::default()
        }));
        let (saved, _) = Recorder::open(Recording {
            is_lasting: true,
            restores_rights: true,
            claim,
            stored: Some(Arc::clone(session)),
            is_on_disk,
            cwd: session.cwd.clone().into(),
            model: self.state.model.clone(),
            transcript: Arc::clone(&self.alone.transcript),
            mailbox: self
                .mailbox
                .clone()
                .unwrap_or_else(|| SessionMailbox::register(id)),
            permissions: Arc::clone(&self.permissions),
            spend: SessionSpend::default(),
            writer: Arc::downgrade(&self.storage_writer),
        });
        saved.frontend_leads();
        self.saved = saved;
    }

    /// Takes another session into the tab, for the model of the tabs, whose tabs are not opened
    /// by a request yet. Returns it for the host to take over.
    pub(crate) fn apply_loaded_session(
        &mut self,
        mut open: OpenSession,
        model: &Model,
    ) -> OpenSession {
        self.leave();
        self.saved = Recorder::default();
        let is_another = open.session.id != self.state.id;
        if is_another {
            let ended = self.silence_plugins();
            let handle = &self.lua_event_handle;
            handle.end_session(ended, SessionEndReason::Load);
        }
        self.permissions = Arc::new(self.permissions.fork());
        self.apply_stored_permissions(&open.session.meta);
        self.state = SessionState::from_session(&mut open.session, model, &self.storage);
        for w in self.state.warnings.drain(..) {
            self.status_bar.flash(w);
        }
        self.reset_ui_chrome_of(is_another);
        self.start_view();
        self.shared_history = None;
        self.pending_rewind = None;
        self.open_alone();
        open
    }

    /// The same with a new session, on the settings of the one before.
    pub(crate) fn apply_new_session(&mut self) -> OpenSession {
        let state = &self.state;
        let cwd = state.cwd.to_string_lossy();
        let mut open = OpenSession::fresh(&state.model.spec(), &cwd, &self.storage);
        open.session.meta = SessionMeta {
            mode: Some(state.mode.into()),
            thinking: Some(state.thinking_intent().into()),
            thinking_explicit: state.thinking_explicit,
            fast: state.fast_intent(),
            workflow: state.workflow,
            yolo: self.permissions.yolo_without_rules(),
            ..SessionMeta::default()
        };
        let model = state.catalog_model().clone();
        self.apply_loaded_session(open, &model)
    }

    pub(super) fn reset_ui_chrome(&mut self) {
        self.reset_ui_chrome_of(false);
    }

    /// A plugin task of the session stays if it is still running, but not in another one.
    fn reset_ui_chrome_of(&mut self, is_another: bool) {
        self.reset_ui_chrome_keeping(|chat| !is_another && chat.is_live_plugin_task());
        self.close_all_overlays();
        self.host_forms = HostForms::default();
        self.queue.clear();
        self.sent_lines.clear();
    }

    /// The fold of the session just swapped in starts here.
    pub(super) fn start_view(&mut self) {
        self.view = SessionView::default();
        self.host_windows.leave(&mut self.float_mgr);
        self.plugin_picker = PluginPicker::default();
        self.projection = agent_events::projection();
        self.root_cut = false;
        self.is_deleted = false;
    }

    /// The session with the right to write it, for a host that takes it over.
    pub(crate) fn claim_alone(&mut self) -> OpenSession {
        let taken = self.saved.take().map(|taken| taken.claim);
        let kept = self.alone.claimed.take().map(|(claim, _)| claim);
        let id = self.state.session.id;
        let claim = taken.or(kept).filter(|claim| claim.id() == id);
        OpenSession {
            session: AppSession::clone(&self.state.session),
            claim: claim.unwrap_or_else(|| {
                SessionClaim::acquire(id, &self.storage).expect("nobody else has the session")
            }),
            is_on_disk: false,
        }
    }

    /// The step of a host after something happened: the session has all the tab says, and
    /// goes to the writer.
    pub(crate) fn checkpoint(&mut self) {
        if self.alone.is_hosted {
            return self.refresh();
        }
        self.keep_alone();
        let is_cutting = self.pending_rewind.is_some();
        self.store_subagents();
        self.saved.checkpoint(&self.told_alone(), is_cutting);
        self.saved.save_now();
        self.refresh();
    }

    /// What the host's fold would be.
    fn told_alone(&self) -> SessionView {
        let kept = self.kept();
        let queued = match self.recoverable_queue.is_empty() {
            true => self.queue.text_messages(),
            false => {
                let kept = self.recoverable_queue.iter();
                kept.map(|(_, text)| text.clone()).collect()
            }
        };
        let mut view = self.view.clone();
        view.config = Some(self.session_config());
        view.plan_file = kept.plan;
        view.draft = kept.draft.text;
        view.draft_writers = kept.draft.writers.map(told_writers);
        view.queue = queued.into_iter().enumerate().map(queued_as).collect();
        view
    }

    /// What the host stores of an event, ahead of telling it.
    pub(super) fn store_alone(&mut self, event: &AgentEvent, subagent: Option<&SubagentInfo>) {
        self.keep_alone();
        match (event, subagent) {
            (AgentEvent::StreamClosed, Some(info)) => {
                self.alone.inboxes.remove(&info.parent_tool_use_id);
            }
            (_, Some(info)) => {
                self.alone.inbox_of(info);
            }
            _ => {}
        }
        if !self.alone.is_hosted {
            self.saved.record(event, subagent, &self.view);
        }
    }

    fn spend_saved(&self) -> Vec<SpentOn> {
        let saved = self.saved.session();
        spent_by_model(saved.as_ref().unwrap_or(&self.state.session))
    }

    /// What the host tells once it stored a turn.
    pub(super) fn tell_spend_alone(&mut self) {
        let models = self.spend_saved();
        if models != self.view.spend {
            self.tell_alone(SessionEvent::Spend { models });
        }
    }

    /// Hands what the user typed to the subagent the call `call` opened, as a host does.
    /// `false` for one of a real host.
    pub(super) fn deliver_alone(&mut self, call: &str, text: &str) -> bool {
        let Some(inbox) = self.alone.inbox(call) else {
            return false;
        };
        let message = AgentInput::from_defaults(
            text.to_owned(),
            AgentMode::Build,
            Vec::new(),
            SessionDefaults::default(),
            InputSource::Tui,
        );
        if let Err(reason) = inbox.send(message, Delivery::NextTurn) {
            self.subagent_refused(&reason.to_string());
        }
        self.tell_inboxes_alone();
        true
    }

    /// The host drops a message that a subagent has yet to read.
    pub(super) fn take_back_alone(&mut self, message: &QueueItemId) {
        let mut inboxes = self.alone.inboxes.values();
        let _ = inboxes.any(|inbox| inbox.take_back(&message.0));
    }

    /// What the host tells of the inboxes after each step.
    pub(super) fn tell_inboxes_alone(&mut self) {
        let changed = changed_inboxes(&self.view, |call| self.alone.inbox(call));
        for Projected { origin, event } in changed {
            let event = Sequenced {
                seq: Seq(0),
                origin,
                by: None,
                event,
            };
            self.follow(Told { event, run: None }, |_| {});
        }
    }

    fn tell_alone(&mut self, event: SessionEvent) {
        let event = Sequenced {
            seq: Seq(0),
            origin: None,
            by: None,
            event,
        };
        self.follow(Told { event, run: None }, |_| {});
    }

    /// The one thing of plan mode that a tab does itself whose session was not opened by a
    /// request.
    pub(super) fn name_plan_alone(&mut self) {
        if !self.alone.is_hosted || self.mailbox.is_some() {
            self.state.plan.allocate_path(&self.storage);
        }
    }

    fn plan_on_disk(&self) -> Option<String> {
        fs::read_to_string(self.state.plan.path()?).ok()
    }

    fn offer_alone(&mut self, text: String) {
        let path = self.state.plan.path().map(Path::to_path_buf);
        self.tell_alone(SessionEvent::PlanFile { path, shown: true });
        let offer = PlanOffer::Open { text };
        self.tell_alone(SessionEvent::PlanOffer { offer });
    }

    /// What the host does once a run that went well left nothing to run.
    pub(crate) fn read_plan_alone(&mut self) {
        let Some(text) = self.plan_on_disk() else {
            return;
        };
        let is_known = matches!(
            &self.state.plan,
            PlanState::Ready { revision: Some(shown), .. } if *shown == text
        );
        if self.state.mode == TabMode::Plan && !is_known {
            self.offer_alone(text);
        }
    }

    /// What the host does about the plan as the user asks for `act`.
    pub(super) fn plan_alone(&mut self, act: &PlanAct) -> Vec<Action> {
        self.alone.plan_acts.push(act.clone());
        match (act, self.plan_on_disk()) {
            (PlanAct::Edit, _) => {}
            (PlanAct::Dismiss, _) => {
                let offer = PlanOffer::Closed;
                self.tell_alone(SessionEvent::PlanOffer { offer });
            }
            (PlanAct::Offer, Some(text)) => self.offer_alone(text),
            (PlanAct::Take, Some(text)) => {
                let taking = self.plan_answers.taking.as_ref();
                if taking.is_some_and(|taking| taking.text.as_ref() != Some(&text)) {
                    let offer = PlanOffer::Open { text };
                    self.tell_alone(SessionEvent::PlanOffer { offer });
                }
                self.state.mode = TabMode::Build;
                let (path, shown) = (None, false);
                self.tell_alone(SessionEvent::PlanFile { path, shown });
                return self.plan_taken();
            }
            (PlanAct::Offer | PlanAct::Take, None) => self.plan_refused(FLASH_NO_PLAN.into()),
        }
        Vec::new()
    }

    /// What the host does as a plugin sets the level. The hunts and tests have none.
    pub(crate) fn pick_thinking(&mut self, level: &str) -> Result<ThinkingConfig, String> {
        let level = ThinkingConfig::parse(level, self.state.thinking).map_err(str::to_owned)?;
        let level = StoredThinking::from(level.clamped(&self.state.model));
        let thinking = Some(level.to_string());
        self.change(ConfigChange::Thinking { thinking });
        Ok(self.state.thinking)
    }

    /// What the host did about the subagents it told of and the tasks it forgot.
    pub(super) fn store_subagents(&mut self) {
        if self.alone.is_hosted {
            return;
        }
        let deleted = self.deleted_tasks.iter().map(|id| ToolCallId(id.clone()));
        let forgotten: Vec<_> = deleted.collect();
        for call in forgotten {
            self.saved.forget(&call.0);
            let event = SessionEvent::TaskForgotten { call, part: None };
            self.view.apply(&Sequenced {
                seq: Seq(0),
                origin: None,
                by: None,
                event,
            });
        }
        for subagent in self.view.subagents.values() {
            self.saved.keep_subagent(subagent, &self.view);
        }
    }

    /// The agent and its host cut the session as the tab asked, and what is left
    /// measures `context_size`. The tab has yet to hear that this was its rewind.
    pub(crate) fn host_cuts(&mut self, context_size: u32) {
        let asked = self
            .pending_rewind
            .as_ref()
            .expect("the tab asks for a cut");
        let at = asked.cursor.message.0.clone();
        if name_messages(&mut self.state.session) {
            self.state.session_mut();
        }
        self.keep_alone();
        let session = Arc::clone(&self.state.session);
        let committed = committed(&session);
        let names = committed.iter().map(|committed| &committed.id.0);
        let keep = names.take_while(|name| **name != at).count();
        if let Some(mailbox) = &self.mailbox {
            let (kept, cut) = session.messages().split_at(keep);
            match keep {
                0 => mailbox.forget_every_call(),
                _ => mailbox.forget_calls(cut),
            }
            mailbox.put_back(kept, cut);
        }
        let last = keep.checked_sub(1);
        let kept = last.map(|last| committed[last].id.0.clone());
        self.view.root.transcript = committed;
        let event = AgentEvent::HistoryCut {
            keep_through: kept,
            context_size,
        };
        let run_id = self.run_id;
        let envelope = Envelope {
            event,
            subagent: None,
            run_id,
        };
        self.hear(envelope, |_| {});
        self.saved.delete_emptied();
    }
}

/// As the agent restores them, which names what an older build left unnamed. Says
/// whether there was any.
fn name_messages(session: &mut Arc<AppSession>) -> bool {
    let messages = session.messages();
    let named = messages.iter().enumerate().map(|(index, message)| Message {
        message_id: stored_message_id(messages, session.id, index),
        ..message.clone()
    });
    let named: Vec<Message> = named.collect();
    let is_unnamed = session.messages().iter().any(|it| it.message_id.is_none());
    if is_unnamed {
        Arc::make_mut(session).replace_messages(named);
    }
    is_unnamed
}

fn committed(session: &AppSession) -> Vec<CommittedMessage> {
    committed_by(session.id, session.messages())
}

/// `messages` of the session `id`, under the names its host gives them.
fn committed_by(id: MakiId, messages: &[Message]) -> Vec<CommittedMessage> {
    let named = messages.iter().enumerate().map(|(index, message)| {
        let id = stored_message_id(messages, id, index).unwrap_or_default();
        CommittedMessage {
            id: MessageId(id.clone()),
            message: Arc::new(Message {
                message_id: Some(id),
                ..message.clone()
            }),
        }
    });
    named.collect()
}

fn told_writers(writers: StoredWriters) -> DraftWriters {
    match writers {
        StoredWriters::Agent => DraftWriters::Agent,
        StoredWriters::Unknown => DraftWriters::Unvouched,
    }
}

fn queued_as((index, text): (usize, String)) -> QueueItem {
    QueueItem {
        id: QueueItemId(index.to_string()),
        by: None,
        work: QueuedWork::Prompt {
            input: PromptInput {
                text,
                images: Vec::new(),
            },
            mode: Mode::Build,
            workflow: false,
            command: None,
        },
        steer: false,
    }
}
