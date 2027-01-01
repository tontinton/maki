//! A tab without a host, for tests that feed it nothing but agent events. The recorder
//! of the host runs all the same, on what the tab hears and what the test puts into
//! its session, so what a test reads back is what a host stores.

use std::collections::HashMap;
use std::fs;
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use maki_agent::permissions::PermissionManager;
use maki_agent::{
    AgentEvent, AgentInput, AgentMode, Delivery, Envelope, HistorySnapshot, InputSource,
    SessionControl, SessionDefaults, SessionMailbox, SessionSpend, SharedMessages, SubagentInfo,
};
use maki_config::PermissionsConfig;
use maki_config::project::ProjectConfig;
use maki_protocol::{
    CommittedMessage, ConfigChange, DraftWriters, MessageId, Mode, PlanAct, PlanFile, PlanOffer,
    PromptInput, QueueItem, QueueItemId, QueuedWork, Seq, Sequenced, SessionConfig, SessionEvent,
    SessionView, SpentOn, ToolCallId,
};
use maki_providers::{Message, Model, ThinkingConfig};
use maki_server::persist::{Recorder, Recording};
use maki_server::projection::{Projected, changed_inboxes, spent_by_model};
use maki_server::stored_message_id;
use maki_server::testing::stored_view;
use maki_storage::id::MakiId;
use maki_storage::plans::new_plan_path;
use maki_storage::sessions::{SessionClaim, StoredMode, StoredThinking, StoredWriters};

use super::session_state::SessionState;
use super::{App, FLASH_NO_PLAN, MAIN_CHAT, Mode as TabMode};
use crate::AppSession;
use crate::agent::Resync;
use crate::chat::Chat;
use crate::components::Action;
use crate::components::host_forms::HostForms;

const NOT_ALONE: &str = "a real host has the session of this tab";

/// What stands in for the host.
#[derive(Default)]
pub(crate) struct Alone {
    /// What the host stores, for tests to read back, see [`App::refresh`].
    session: Option<Arc<AppSession>>,
    /// A test changed it behind the back of the host.
    is_touched: bool,
    saved: Recorder,
    /// What the host stores the yolo of the session from.
    rights: Option<Arc<PermissionManager>>,
    /// Of the session that is saved, which the writer may still hold as the next recorder opens.
    claim: Option<SessionClaim>,
    /// What the agent publishes, if the test has one.
    pub(super) published: Option<SharedMessages>,
    /// The same, as the recorder reads it.
    transcript: SharedMessages,
    /// The inbox of each subagent, by the call that opened it, until its session closes.
    inboxes: HashMap<String, Arc<SessionControl>>,
    /// A real host has the session.
    pub(crate) is_hosted: bool,
    /// What the user did about the plan.
    pub(super) plan_acts: Vec<PlanAct>,
    /// The newest run of the agent, as it counts them.
    pub(super) run: u64,
    /// What the agent says now is of a run that the user cut.
    pub(super) is_cut: bool,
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

impl SessionState {
    /// What the host tells of `session` as it opens that on `model`.
    pub(super) fn from_session(session: &AppSession, model: &Model) -> Self {
        let meta = &session.meta;
        let mut state = Self::blank(session.id, Path::new(&session.cwd), None);
        state.config = SessionConfig {
            model: model.spec(),
            mode: match meta.mode {
                Some(StoredMode::Plan) => Mode::Plan { path: None },
                _ => Mode::Build,
            },
            thinking: meta.thinking.map(|level| level.to_string()),
            thinking_picked: meta.thinking_explicit,
            fast: meta.fast && model.may_have_fast(),
            yolo: meta.yolo.unwrap_or_default(),
            workflow: meta.workflow,
            context_window: meta.context_window,
        };
        state.own_yolo = meta.yolo;
        state.context_size = meta.context_size;
        state.update_model(model);
        state
    }
}

impl App {
    /// The tab goes to `session`, which runs on `model`.
    pub(super) fn load_alone(&mut self, session: AppSession, model: &Model) {
        self.state = SessionState::from_session(&session, model);
        self.alone.session = Some(Arc::new(session));
    }

    pub(crate) fn session(&self) -> &Arc<AppSession> {
        self.alone.session.as_ref().expect(NOT_ALONE)
    }

    pub(crate) fn session_mut(&mut self) -> &mut AppSession {
        self.alone.is_touched = true;
        Arc::make_mut(self.alone.session.as_mut().expect(NOT_ALONE))
    }

    /// Reads back what the host stored, into the session tests look at.
    pub(crate) fn refresh(&mut self) {
        self.keep_alone();
        if let Some(session) = self.alone.saved.session() {
            self.alone.session = Some(session);
        }
    }

    /// Opens the recorder of a session that has none, and again when the test changed
    /// the session behind its back. No event tells of messages a test puts into the session
    /// or into the history of the agent, so the fold gets them here.
    fn keep_alone(&mut self) {
        let is_touched = mem::take(&mut self.alone.is_touched);
        if self.alone.is_hosted {
            return;
        }
        if is_touched || self.alone.saved.session().is_none() {
            self.record_alone();
        }
        if is_touched {
            self.view.root.transcript = committed(self.session());
        }
        let published = self.alone.published.as_ref().map(|it| it.load_full());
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
        let mailbox = SessionMailbox::open(self.state.id).ok();
        let queued_end = |call: &str| mailbox.as_ref()?.queued_end(call);
        let mut view = stored_view(self.session(), queued_end);
        let meta = &self.session().meta;
        view.draft = meta.input_draft.clone().unwrap_or_default();
        view.draft_writers = meta.input_draft_writers.map(told_writers);
        view.plan_file.clone_from(&self.view.plan_file);
        view.spend = self.spend_saved();
        // The files and servers they come from are not the session's.
        view.commands.clone_from(&self.view.commands);
        self.resync(Resync {
            view: Box::new(view),
            attached: false,
            missed_end: false,
            rewind_taken: None,
        });
        // The host measures the context only with the next turn.
        self.set_context_size(MAIN_CHAT, self.state.context_size);
        self.restore_draft();
    }

    fn record_alone(&mut self) {
        let id = self.state.id;
        let session = self.alone.session.as_mut().expect(NOT_ALONE);
        name_messages(session);
        let (stored, cwd) = (Arc::clone(session), session.cwd.clone().into());
        let had = self.alone.claim.take().filter(|had| had.id() == id);
        let Some(claim) = had.or_else(|| SessionClaim::acquire(id, &self.storage).ok()) else {
            return;
        };
        self.alone.claim = Some(claim.clone());
        self.alone.transcript.store(Arc::new(HistorySnapshot {
            messages: Arc::clone(stored.shared_messages()),
            frame: stored.frame().cloned(),
            ..HistorySnapshot::default()
        }));
        let rights = Arc::new(PermissionManager::new(
            PermissionsConfig::default(),
            PathBuf::new(),
            ProjectConfig::discover(Path::new("")),
            Arc::default(),
        ));
        self.alone.rights = Some(Arc::clone(&rights));
        let (saved, _) = Recorder::open(Recording {
            is_lasting: true,
            restores_rights: true,
            claim,
            stored: Some(stored),
            is_on_disk: false,
            cwd,
            model: self.state.model.clone(),
            transcript: Arc::clone(&self.alone.transcript),
            mailbox: SessionMailbox::register(id),
            permissions: rights,
            spend: SessionSpend::default(),
            writer: Arc::clone(&self.storage_writer),
        });
        // The box of the tab has them.
        saved.let_go_of_held();
        self.alone.saved = saved;
    }

    /// A plugin task of the session stays if it is still running.
    pub(super) fn reset_ui_chrome(&mut self) {
        self.reset_ui_chrome_keeping(Chat::is_live_plugin_task);
        self.close_all_overlays();
        self.host_forms = HostForms::default();
        self.queue.cancel(None, Vec::new(), false);
        self.sent_lines.clear();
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
        self.alone.saved.checkpoint(&self.told_alone(), is_cutting);
        self.refresh();
    }

    /// The session ends, with what its last checkpoint held back.
    pub(super) fn end_alone(&self) {
        self.alone.saved.finish(&self.told_alone(), false);
    }

    /// What the host's fold would be.
    fn told_alone(&self) -> SessionView {
        if let Some(rights) = &self.alone.rights {
            rights.set_session_yolo(self.state.own_yolo);
        }
        let draft = self.draft();
        let queued = match self.recoverable_queue.is_empty() {
            true => self.queue.text_messages(),
            false => {
                let kept = self.recoverable_queue.iter();
                kept.map(|(_, text)| text.clone()).collect()
            }
        };
        let mut view = self.view.clone();
        view.config = Some(self.state.config.clone());
        view.draft = draft.text;
        view.draft_writers = draft.writers.map(told_writers);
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
            self.alone.saved.record(event, subagent, &self.view);
        }
    }

    fn spend_saved(&self) -> Vec<SpentOn> {
        let saved = self.alone.saved.session();
        spent_by_model(saved.as_ref().unwrap_or(self.session()))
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
            self.follow(event, |_| {});
        }
    }

    fn tell_alone(&mut self, event: SessionEvent) {
        let event = Sequenced {
            seq: Seq(0),
            origin: None,
            by: None,
            event,
        };
        self.follow(event, |_| {});
    }

    /// The file a host names as the tab goes to plan mode.
    pub(super) fn name_plan_alone(&mut self, mode: TabMode) {
        if mode == TabMode::Plan && !self.alone.is_hosted && self.view.plan_file.is_none() {
            let path = new_plan_path(&self.storage).unwrap();
            let shown = false;
            self.view.plan_file = Some(PlanFile { path, shown });
        }
    }

    fn plan_on_disk(&self) -> Option<String> {
        fs::read_to_string(self.plan_path()?).ok()
    }

    fn offer_alone(&mut self, text: String) {
        let path = self.plan_path().map(Path::to_path_buf);
        self.tell_alone(SessionEvent::PlanFile { path, shown: true });
        let offer = PlanOffer::Open { text };
        self.tell_alone(SessionEvent::PlanOffer { offer });
    }

    /// What the host does once a run that went well left nothing to run.
    pub(crate) fn read_plan_alone(&mut self) {
        let Some(text) = self.plan_on_disk() else {
            return;
        };
        let shown = self.shown_plan.as_ref();
        let is_known = shown.is_some_and(|(path, shown)| {
            self.plan_path() == Some(path.as_path()) && *shown == text
        });
        if self.state.mode() == TabMode::Plan && !is_known {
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
                self.state.config.mode = Mode::Build;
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
            self.alone.saved.forget(&call.0);
            let event = SessionEvent::TaskForgotten { call, part: None };
            self.view.apply(&Sequenced {
                seq: Seq(0),
                origin: None,
                by: None,
                event,
            });
        }
        for subagent in self.view.subagents.values() {
            self.alone.saved.keep_subagent(subagent, &self.view);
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
        if name_messages(self.alone.session.as_mut().expect(NOT_ALONE)) {
            self.session_mut();
        }
        self.keep_alone();
        let session = Arc::clone(self.session());
        let committed = committed(&session);
        let names = committed.iter().map(|committed| &committed.id.0);
        let keep = names.take_while(|name| **name != at).count();
        if let Ok(mailbox) = SessionMailbox::open(self.state.id) {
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
        let envelope = Envelope {
            event,
            subagent: None,
            run_id: self.alone.run,
        };
        self.hear(envelope, |_| {});
        self.alone.saved.delete_emptied();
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
    }
}
