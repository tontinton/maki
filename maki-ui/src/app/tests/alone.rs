//! A tab without a host, for tests that feed it nothing but agent events. Each is projected
//! as a host would, and what the tab sends is only noted. The recorder of the host runs all
//! the same, on what the tab hears and what the test puts into its session, so what a test
//! reads back is what a host stores.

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
    AskAnswer, AskId, Command, CommittedMessage, ConfigChange, MessageId, Mode, PlanAct, PlanFile,
    PlanOffer, PromptInput, QueueItem, QueueItemId, QueuedWork, RunCause, Seq, Sequenced,
    SessionConfig, SessionEvent, SessionTotals, SessionView, SpentOn, SteerKind, ToolCallId,
};
use maki_providers::{Message, Model, ThinkingConfig};
use maki_server::clock::epoch_ms;
use maki_server::persist::{Recorder, Recording, StorageWriter};
use maki_server::projection::{
    Child, Input, Projected, Projection, changed_inboxes, spent_by_model,
};
use maki_server::stored_message_id;
use maki_server::testing::stored_view;
use maki_storage::id::MakiId;
use maki_storage::now_millis;
use maki_storage::plans::new_plan_path;
use maki_storage::sessions::{SessionClaim, StoredMode, StoredThinking};

use crate::AppSession;
use crate::agent::shared_queue::tests::Takes;
use crate::app::session_state::SessionState;
use crate::app::{App, CANCEL_MSG, FLASH_NO_PLAN, Mode as TabMode};
use crate::chat::Chat;
use crate::components::Action;
use crate::components::host_forms::HostForms;
use crate::repaint::Dirty;

const NOT_ALONE: &str = "a real host has the session of this tab";

/// What stands in for the host.
pub(crate) struct Alone {
    /// What the tab sent.
    host: Takes,
    /// How much of that the test looked at, see [`App::sent`].
    seen: usize,
    projection: TabProjection,
    /// What the host stores, for tests to read back, see [`App::refresh`].
    session: Arc<AppSession>,
    /// A test changed it behind the back of the host.
    is_touched: bool,
    writer: Arc<StorageWriter>,
    saved: Recorder,
    /// What the host stores the yolo of the session from.
    rights: Option<Arc<PermissionManager>>,
    /// Of the session that is saved, which the writer may still hold as the next recorder opens.
    claim: Option<SessionClaim>,
    /// What the agent publishes, if the test has one.
    pub(in crate::app) published: Option<SharedMessages>,
    /// The same, as the recorder reads it.
    transcript: SharedMessages,
    /// The inbox of each subagent, by the call that opened it, until its session closes.
    inboxes: HashMap<String, Arc<SessionControl>>,
    /// The newest run of the agent, as it counts them.
    pub(in crate::app) run: u64,
    /// What the agent says now is of a run that the user cut.
    pub(in crate::app) is_cut: bool,
}

impl Alone {
    pub(in crate::app) fn new(
        host: Takes,
        session: AppSession,
        writer: Arc<StorageWriter>,
    ) -> Self {
        Self {
            host,
            seen: 0,
            projection: projection(),
            session: Arc::new(session),
            is_touched: false,
            writer,
            saved: Recorder::default(),
            rights: None,
            claim: None,
            published: None,
            transcript: SharedMessages::default(),
            inboxes: HashMap::new(),
            run: 0,
            is_cut: false,
        }
    }

    /// It answers nothing that the tab sent so far.
    pub(in crate::app) fn goes_away(&self) {
        self.host.commands();
    }

    /// What the user did about the plan.
    pub(in crate::app) fn plan_acts(&self) -> Vec<PlanAct> {
        let sent = self.host.commands().into_iter();
        let acts = sent.filter_map(|command| match command {
            Command::Plan { act } => Some(act),
            _ => None,
        });
        acts.collect()
    }

    /// The one inbox of the subagent `info` is of. Tests give each event another, so the
    /// first stays.
    pub(in crate::app) fn inbox_of(&mut self, info: &SubagentInfo) -> Arc<SessionControl> {
        let inbox = self.inboxes.entry(info.parent_tool_use_id.clone());
        Arc::clone(inbox.or_insert_with(|| Arc::clone(&info.control)))
    }

    pub(in crate::app) fn inbox(&self, call: &str) -> Option<Arc<SessionControl>> {
        self.inboxes.get(call).cloned()
    }
}

/// Turns the agent's events into the session's without a host, for tests that
/// feed the tab nothing else.
pub(in crate::app) type TabProjection = Projection<fn() -> String>;

pub(in crate::app) fn projection() -> TabProjection {
    Projection::new(|| MakiId::generate().to_string(), SessionTotals::default())
}

/// No log numbers these events, and nothing reads their number.
fn unnumbered(Projected { origin, event }: Projected) -> Sequenced {
    Sequenced {
        seq: Seq(0),
        origin,
        by: None,
        event,
    }
}

/// What a host tells of `envelope`.
pub(in crate::app) fn project(
    projection: &mut TabProjection,
    envelope: Envelope,
) -> Vec<Sequenced> {
    let Envelope {
        event, subagent, ..
    } = envelope;
    let child = subagent.as_ref().map(|info| Child {
        info,
        started_at: epoch_ms(info.control.opened()),
    });
    let input = Input::Agent {
        event,
        subagent: child,
        at: now_millis(),
    };
    let projected = projection.project(input).into_iter();
    projected.map(unnumbered).collect()
}

/// What the host tells of a prompt a run read, which the agent says without
/// its item.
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

impl SessionState {
    /// What the host tells of `session` as it opens that on `model`.
    pub(in crate::app) fn from_session(session: &AppSession, model: &Model) -> Self {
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
    pub(in crate::app) fn alone(&self) -> &Alone {
        self.alone.as_ref().expect(NOT_ALONE)
    }

    pub(in crate::app) fn alone_mut(&mut self) -> &mut Alone {
        self.alone.as_mut().expect(NOT_ALONE)
    }

    /// The tab goes to `session`, which runs on `model`.
    pub(in crate::app) fn load_alone(&mut self, session: AppSession, model: &Model) {
        self.state = SessionState::from_session(&session, model);
        self.alone_mut().session = Arc::new(session);
    }

    pub(crate) fn session(&self) -> &Arc<AppSession> {
        &self.alone().session
    }

    pub(crate) fn session_mut(&mut self) -> &mut AppSession {
        let alone = self.alone_mut();
        alone.is_touched = true;
        Arc::make_mut(&mut alone.session)
    }

    /// Reads back what the host stored, into the session tests look at.
    pub(crate) fn refresh(&mut self) {
        self.keep_alone();
        if let Some(alone) = &mut self.alone
            && let Some(session) = alone.saved.session()
        {
            alone.session = session;
        }
    }

    /// Opens the recorder of a session that has none, and again when the test changed
    /// the session behind its back. No event tells of messages a test puts into the session
    /// or into the history of the agent, so the fold gets them here.
    fn keep_alone(&mut self) {
        let Some(alone) = &mut self.alone else {
            return;
        };
        let is_touched = mem::take(&mut alone.is_touched);
        if is_touched || alone.saved.session().is_none() {
            self.record_alone();
        }
        if is_touched {
            self.view.root.transcript = committed(self.session());
        }
        let alone = self.alone();
        let published = alone.published.as_ref().map(|it| it.load_full());
        let news = published.filter(|it| !Arc::ptr_eq(it, &alone.transcript.load()));
        if let Some(news) = news {
            self.view.root.transcript = committed_by(self.state.id, &news.messages);
            self.alone().transcript.store(news);
        }
    }

    /// What the host of a tab that opens the session would tell it first.
    pub(crate) fn open_alone(&mut self) {
        let mailbox = SessionMailbox::open(self.state.id).ok();
        let queued_end = |call: &str| mailbox.as_ref()?.queued_end(call);
        let mut view = stored_view(self.session(), queued_end);
        let meta = &self.session().meta;
        view.draft = meta.input_draft.clone().unwrap_or_default();
        view.draft_writers = meta.input_draft_writers;
        view.plan_file.clone_from(&self.view.plan_file);
        view.spend = self.spend_saved();
        // The files and servers they come from are not the session's.
        view.commands.clone_from(&self.view.commands);
        self.resync(Box::new(view));
        // The host measures the context only with the next turn.
        self.set_context_size(self.state.context_size);
        self.restore_draft();
    }

    fn record_alone(&mut self) {
        let id = self.state.id;
        let alone = self.alone.as_mut().expect(NOT_ALONE);
        name_messages(&mut alone.session);
        let stored = Arc::clone(&alone.session);
        let cwd = PathBuf::from(&stored.cwd);
        let had = alone.claim.take().filter(|had| had.id() == id);
        let Some(claim) = had.or_else(|| SessionClaim::acquire(id, &self.storage).ok()) else {
            return;
        };
        alone.claim = Some(claim.clone());
        alone.transcript.store(Arc::new(HistorySnapshot {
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
        alone.rights = Some(Arc::clone(&rights));
        let (saved, _) = Recorder::open(Recording {
            is_lasting: true,
            restores_rights: true,
            claim,
            stored: Some(stored),
            is_on_disk: false,
            cwd,
            model: self.state.model.clone(),
            transcript: Arc::clone(&alone.transcript),
            mailbox: SessionMailbox::register(id),
            permissions: rights,
            spend: SessionSpend::default(),
            writer: Arc::clone(&alone.writer),
        });
        // The box of the tab has them.
        saved.let_go_of_held();
        alone.saved = saved;
    }

    /// A plugin task of the session stays if it is still running.
    pub(in crate::app) fn reset_ui_chrome(&mut self) {
        self.reset_ui_chrome_keeping(Chat::is_live_plugin_task);
        self.close_all_overlays();
        self.host_forms = HostForms::default();
        self.queue.cancel(&self.view, false);
        self.sent_lines.clear();
    }

    /// The step of a host after something happened: the session has all the tab says, and
    /// goes to the writer.
    pub(crate) fn checkpoint(&mut self) {
        self.keep_alone();
        let is_cutting = self.pending_rewind.is_some();
        self.store_subagents();
        self.alone()
            .saved
            .checkpoint(&self.told_alone(), is_cutting);
        self.refresh();
    }

    /// The session ends, with what its last checkpoint held back.
    pub(in crate::app) fn end_alone(&self) {
        self.alone().saved.finish(&self.told_alone(), false);
    }

    /// What the host's fold would be.
    fn told_alone(&self) -> SessionView {
        if let Some(rights) = &self.alone().rights {
            rights.set_session_yolo(self.state.own_yolo);
        }
        let draft = self.draft();
        let queued = match self.recoverable_queue.is_empty() {
            true => self.queue.tab.text_messages(&self.view),
            false => {
                let kept = self.recoverable_queue.iter();
                kept.map(|(_, text)| text.clone()).collect()
            }
        };
        let mut view = self.view.clone();
        view.config = Some(self.state.config.clone());
        view.draft = draft.text;
        view.draft_writers = draft.writers;
        view.queue = queued.into_iter().enumerate().map(queued_as).collect();
        view
    }

    /// What the host stores of an event, ahead of telling it.
    pub(in crate::app) fn store_alone(
        &mut self,
        event: &AgentEvent,
        subagent: Option<&SubagentInfo>,
    ) {
        self.keep_alone();
        let alone = self.alone.as_mut().expect(NOT_ALONE);
        match (event, subagent) {
            (AgentEvent::StreamClosed, Some(info)) => {
                alone.inboxes.remove(&info.parent_tool_use_id);
            }
            (_, Some(info)) => {
                alone.inbox_of(info);
            }
            _ => {}
        }
        alone.saved.record(event, subagent, &self.view);
    }

    fn spend_saved(&self) -> Vec<SpentOn> {
        let saved = self.alone().saved.session();
        spent_by_model(saved.as_ref().unwrap_or(self.session()))
    }

    /// What the host tells once it stored a turn.
    pub(in crate::app) fn tell_spend_alone(&mut self) {
        let models = self.spend_saved();
        if models != self.view.spend {
            self.tell_alone(SessionEvent::Spend { models });
        }
    }

    /// Hands what the user typed to the subagent the call `call` opened, as a host does.
    /// `false` for one of a real host.
    pub(in crate::app) fn deliver_alone(&mut self, call: &str, text: &str) -> bool {
        let alone = self.alone.as_ref();
        let Some(inbox) = alone.and_then(|alone| alone.inbox(call)) else {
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
    pub(in crate::app) fn take_back_alone(&self, message: &QueueItemId) {
        let alone = self.alone.iter();
        let mut inboxes = alone.flat_map(|alone| alone.inboxes.values());
        let _ = inboxes.any(|inbox| inbox.take_back(&message.0));
    }

    /// What the host tells of the inboxes after each step.
    pub(in crate::app) fn tell_inboxes_alone(&mut self) {
        let changed = changed_inboxes(&self.view, |call| self.alone().inbox(call));
        for Projected { origin, event } in changed {
            self.follow(unnumbered(Projected { origin, event }));
        }
    }

    fn tell_alone(&mut self, event: SessionEvent) {
        let origin = None;
        self.follow(unnumbered(Projected { origin, event }));
    }

    /// The file a host names as the tab goes to plan mode.
    pub(in crate::app) fn name_plan_alone(&mut self, mode: TabMode) {
        if mode == TabMode::Plan && self.alone.is_some() && self.view.plan_file.is_none() {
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
    pub(in crate::app) fn plan_alone(&mut self, act: &PlanAct) {
        if self.alone.is_none() {
            return;
        }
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
                self.plan_taken();
            }
            (PlanAct::Offer | PlanAct::Take, None) => self.plan_refused(FLASH_NO_PLAN.into()),
        }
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
    pub(in crate::app) fn store_subagents(&mut self) {
        let deleted = self.deleted_tasks.iter().map(|id| ToolCallId(id.clone()));
        let forgotten: Vec<_> = deleted.collect();
        for call in forgotten {
            self.alone().saved.forget(&call.0);
            let event = SessionEvent::TaskForgotten { call, part: None };
            self.view.apply(&Sequenced {
                seq: Seq(0),
                origin: None,
                by: None,
                event,
            });
        }
        for subagent in self.view.subagents.values() {
            self.alone().saved.keep_subagent(subagent, &self.view);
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
        let alone = self.alone_mut();
        alone.is_touched |= name_messages(&mut alone.session);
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
            run_id: self.alone().run,
        };
        self.hear(envelope);
        self.tell_alone(SessionEvent::Usage {
            message: MessageId(String::new()),
            model: String::new(),
            turn: SessionTotals::default(),
            totals: self.view.root.totals.clone(),
            context_size: Some(context_size),
            context_window: 0,
            stop_reason: None,
        });
        self.alone().saved.delete_emptied();
    }

    /// What the tab sent since the last look.
    pub(crate) fn sent(&mut self) -> Vec<Command> {
        let alone = self.alone_mut();
        let sent = alone.host.commands().split_off(alone.seen);
        alone.seen += sent.len();
        sent
    }

    /// The prompts of [`Self::sent`].
    pub(crate) fn sent_prompts(&mut self) -> Vec<String> {
        let sent = self.sent().into_iter();
        let prompts = sent.filter_map(|command| match command {
            Command::Prompt { input } => Some(input.text),
            _ => None,
        });
        prompts.collect()
    }

    /// The answers of [`Self::sent`].
    pub(crate) fn sent_answers(&mut self) -> Vec<(AskId, AskAnswer)> {
        let sent = self.sent().into_iter();
        let answers = sent.filter_map(|command| match command {
            Command::Answer { ask, answer } => Some((ask, answer)),
            _ => None,
        });
        answers.collect()
    }

    /// Whether the event loop has nothing to do, and the host neither since the last look.
    pub(crate) fn is_still(&mut self, actions: &[Action]) -> bool {
        let acts = |command: &Command| {
            matches!(
                command,
                Command::Prompt { .. }
                    | Command::Compact { .. }
                    | Command::Shell { .. }
                    | Command::Btw { .. }
                    | Command::Rewind { .. }
                    | Command::Answer { .. }
                    | Command::Cancel { .. }
                    | Command::TaskStop { .. }
            )
        };
        actions.is_empty() && !self.sent().iter().any(acts)
    }

    /// How often the chat says that the user stopped all.
    pub(crate) fn cancels(&mut self) -> usize {
        let chat = self.main_chat();
        let rows = (0..chat.message_count()).filter_map(|at| chat.message_at(at));
        rows.filter(|row| row.text == CANCEL_MSG).count()
    }

    pub(crate) fn flash_text(&self) -> Option<&str> {
        self.status_bar.flash_text()
    }

    /// What the tab still waits to hear, by the field that holds it.
    pub(crate) fn tracked(&self) -> Vec<&'static str> {
        [
            ("pending_rewind", self.pending_rewind.is_some()),
            ("retry_info", self.retry_info.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, held)| held.then_some(name))
        .collect()
    }

    /// The tab without a host: each agent event is projected as the host would, and
    /// followed.
    pub(crate) fn hear(&mut self, mut envelope: Envelope) {
        if let Some(info) = &mut envelope.subagent {
            info.control = self.alone_mut().inbox_of(info);
        }
        self.store_alone(&envelope.event, envelope.subagent.as_ref());
        // The host tells a missed rewind to the client that asked alone.
        if matches!(envelope.event, AgentEvent::RewindMissed) {
            return;
        }
        // The agent names no prompt of a run, but it counts them, from one.
        if envelope.run_id > self.alone().run.max(1) {
            self.alone_mut().run = envelope.run_id;
            self.root_cut = false;
        }
        self.alone_mut().is_cut = self.root_cut;
        let read = match &envelope.event {
            AgentEvent::QueueItemConsumed { text, images } if envelope.subagent.is_none() => {
                let item = self.queue.tab.undrawn(text);
                let item = item.unwrap_or_else(|| QueueItemId(MakiId::generate().to_string()));
                let input = PromptInput {
                    text: text.clone(),
                    images: images.iter().map(Into::into).collect(),
                };
                Some(read_from_queue(item, input))
            }
            _ => None,
        };
        let mut told = project(&mut self.alone_mut().projection, envelope);
        for event in read.into_iter().flatten() {
            let event = Projected {
                origin: None,
                event,
            };
            told.push(unnumbered(event));
        }
        for mut told in told {
            // It is taken to have what is on screen.
            if let SessionEvent::RunStarted {
                cause: RunCause::Prompt { items },
                ..
            } = &mut told.event
            {
                items.extend(self.queue.on_screen());
            }
            self.follow_alone(told);
        }
        self.alone_mut().is_cut = false;
        self.store_subagents();
        self.refresh();
        self.tell_spend_alone();
        self.tell_inboxes_alone();
    }

    /// The events of the agent do not name the prompts of a run that the user cut, so the
    /// tab would take its start for that of another one. Only the fold hears of that.
    /// Any other run is taken to have what is on screen.
    pub(in crate::app) fn follow_alone(&mut self, mut told: Sequenced) {
        if let SessionEvent::RunStarted { cause, .. } = &mut told.event
            && told.origin.is_none()
        {
            if self.alone().is_cut {
                self.view.apply(&told);
                return;
            }
            let items = self.queue.on_screen();
            if !items.is_empty() {
                *cause = RunCause::Prompt { items };
            }
        }
        self.follow(told);
    }

    /// What the live tool bufs gained since the last look.
    pub(in crate::app) fn tick_projection(&mut self) -> Dirty {
        let Some(alone) = &mut self.alone else {
            return Dirty::NO;
        };
        let sampled = alone.projection.sample();
        let dirty = Dirty::from(!sampled.is_empty());
        for event in sampled {
            self.follow(unnumbered(event));
        }
        dirty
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
