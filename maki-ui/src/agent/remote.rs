//! A tab on a session it reaches by [`SessionApi`] alone, whichever process the host is. Its
//! commands wait in its [`TabTask`] while the host is out of reach, and its stream comes back
//! once the host does. If that one ended meanwhile the tab is over too, and another one on the
//! next host takes its place, see [`RemoteTab::starts_over`].
//!
//! Such a tab has nothing its host does not tell it: no file, no mailbox, and so no run
//! of its own making. A prompt goes out as it was typed, and the host expands a command
//! in it.

use std::path::Path;
use std::sync::{Arc, OnceLock};

use futures::StreamExt;
use maki_agent::channel::try_recv;
use maki_protocol::{
    ApiError, EventStream, HostLink, Seq, Sequenced, SessionApi, SessionEvent, SessionId,
    SessionView, Subscription,
};
use maki_storage::id::MakiId;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio_util::task::AbortOnDropHandle;
use tracing::warn;

use super::host::{DROPPED, HostUpdate, TabHost};
use super::settings::told_draft;
use super::shared_queue::{QueuedMessage, Start, TabQueue, queue};
use super::task::{Over, TabTask, Unanswered, request};
use crate::app::{App, Client};

const BAD_ID: &str = "the host named a session no tab can be on";
const NO_CONFIG: &str = "the host told no settings of the session";

/// What the user has to hear of a session the tab left.
#[derive(Default)]
pub(crate) struct Left {
    /// One line for each thing that never got there.
    pub(crate) notes: Vec<String>,
    /// All the tab posted got there, its draft too.
    pub(crate) is_told: bool,
    /// Another client wrote a draft over that since.
    pub(crate) is_overwritten: bool,
}

/// A tab's end of a session that a request opened.
pub(crate) struct RemoteTab {
    session: MakiId,
    /// The tab's intents for the host: prompts, removals, rewinds and Esc,
    /// which is a watermark on the tab's run ids, and its settings.
    pub(crate) queue: TabQueue,
    /// All the host tells the tab, in order: every event of the session, and
    /// right behind it what the tab has to do about it.
    pub(crate) host_rx: UnboundedReceiver<HostUpdate>,
    over: Arc<OnceLock<Over>>,
    unanswered: Arc<Unanswered>,
    /// `true` once all the tab posted got there.
    task: AbortOnDropHandle<bool>,
}

impl RemoteTab {
    /// A tab on `session`, which its host serves already, and the session as the host has it.
    /// `link` leads to `host`.
    pub(crate) async fn open(
        host: Arc<dyn SessionApi>,
        link: Arc<dyn HostLink>,
        session: SessionId,
    ) -> Result<(Self, SessionView), ApiError> {
        let id = session.0.parse().map_err(|_| ApiError::Internal {
            message: format!("{BAD_ID}: {session}"),
        })?;
        let (subscription, told, view) = attach(&*host, &session).await?;
        let Some(config) = view.config.clone() else {
            let message = NO_CONFIG.into();
            return Err(ApiError::Internal { message });
        };
        let draft = told_draft(&view);
        let (queue, feed, words) = queue(Start { config, draft });
        let (updates, host_rx) = unbounded_channel();
        let mut tab = TabHost::new(feed, updates);
        tab.attached(subscription.id.clone(), &told, &view);
        let seq = told.last().map_or(Seq(0), |told| told.seq);
        let task = TabTask::new((host, link), session, (&subscription, seq), (tab, words));
        let tab = Self {
            session: id,
            queue,
            host_rx,
            over: Arc::clone(&task.over),
            unanswered: Arc::clone(&task.unanswered),
            task: AbortOnDropHandle::new(tokio::spawn(task.run(subscription.events))),
        };
        Ok((tab, view))
    }

    pub(crate) fn session(&self) -> MakiId {
        self.session
    }

    /// The app of the tab, whose host runs the session in `cwd`, with `view` as [`Self::open`]
    /// returned it.
    pub(crate) fn app(&self, cwd: &Path, view: SessionView, client: Client) -> App {
        let unanswered = Arc::clone(&self.unanswered);
        let mut app = App::on(self.session(), cwd, client, self.queue.clone(), unanswered);
        app.show_told(view);
        app
    }

    /// The host answered all that the tab posted so far.
    #[cfg(test)]
    pub(crate) async fn until_heard(&self) {
        self.queue.until_heard().await;
    }

    /// The tab hears no more of the session: it left, the session is over or its host is
    /// gone for good.
    pub(crate) fn is_finished(&self) -> bool {
        self.task.is_finished()
    }

    /// Why the tab hears no more of the session, if its host said so.
    pub(crate) fn why_over(&self) -> Option<&str> {
        match self.over.get()? {
            Over::Session(why) => Some(why),
            Over::Host => None,
        }
    }

    /// The host ended, and with it all it had only in memory. So the tab hears no more, and
    /// its session is to be opened again as after a `/reload`, by
    /// [`open_again`](crate::event_loop::open_again). Nobody heard of the prompts that
    /// [`TabQueue::take_unrun`] has.
    pub(crate) fn starts_over(&self) -> bool {
        matches!(self.over.get(), Some(Over::Host))
    }

    /// The host ends next, so as the tab leaves it only loses sight of its client. One that it
    /// knows to have left holds no wakes any more, and a session that nobody is on ends by
    /// itself, for another reason than its host.
    ///
    /// Comes ahead of [`App::leave`], as the tab is on its way from there on.
    pub(crate) fn host_ends(&self) {
        self.queue.host_ends();
    }

    /// The session goes on without the tab. Waits a moment for what was posted to get
    /// there.
    pub(crate) async fn leave(mut self) -> Left {
        self.queue.close();
        let is_told = (&mut self.task).await.unwrap_or_else(|error| {
            warn!(%error, "the task of a remote tab failed");
            false
        });
        let mut notes = Vec::new();
        while let Ok(update) = try_recv(&mut self.host_rx) {
            notes.extend(update.note().map(str::to_owned));
        }
        // Nobody opens the session again for them.
        if self.starts_over() {
            let unrun = self.queue.take_unrun(false).into_iter();
            notes.extend(unrun.map(|(_, QueuedMessage { text, .. })| format!("{DROPPED}: {text}")));
        }
        // One Esc can stop several things.
        notes.dedup();
        Left {
            notes,
            is_told,
            is_overwritten: self.queue.is_draft_overwritten(),
        }
    }
}

/// Subscribes and reads the catch-up. Returns it with its fold.
async fn attach(
    host: &dyn SessionApi,
    session: &SessionId,
) -> Result<(Subscription, Vec<Sequenced>, SessionView), ApiError> {
    let mut rebind = None;
    loop {
        let request = request(session, None, rebind);
        let mut subscription = host.subscribe(request).await?;
        let Some(told) = caught_up(&mut subscription.events).await else {
            rebind = Some(subscription.id);
            continue;
        };
        let mut view = SessionView::default();
        for event in &told {
            view.apply(event);
        }
        return Ok((subscription, told, view));
    }
}

/// `None` if the link was lost in the middle of it.
async fn caught_up(events: &mut EventStream) -> Option<Vec<Sequenced>> {
    let mut told = Vec::new();
    loop {
        let event = events.next().await?;
        let is_last = matches!(event.event, SessionEvent::ReplayComplete);
        told.push(event);
        if is_last {
            return Some(told);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashSet, VecDeque};
    use std::fs;
    use std::mem;
    use std::path::PathBuf;
    use std::time::Duration;

    use crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use maki_agent::user_shell::told_as;
    use maki_agent::{SnapshotLine, ToolOutput};
    use maki_config::{
        DEFAULT_INPUT_HISTORY_SIZE, ModelDefaults, UiConfig, install_model_settings,
    };
    use maki_lua::{InputSubmit, PackCommand, PluginPermissions, PluginReach};
    use maki_protocol::{
        Ask, AskAnswer, AskId, AskResolver, BackgroundTask, CallState, CancelTarget, Command,
        CommandAck, CommandInfo, CommittedMessage, ConfigChange, ContextFill, Cursor, CursorSide,
        FileSearch, LinkState, Location, MessageId, Mode, ModelInfo, ModelList, OpenSession,
        PermissionAnswer, PermissionAsk, PermissionRule, PermissionRules, PlanAct, PlanFile,
        ProjectAnswers, PromptInput, Question, QuestionOption, QueueItem, QueueItemId, QueuedWork,
        RejectCode, RuleEffect, RuleLayer, SessionConfig, ShellEnd, ShellId, ShellUpdate,
        StartConfig, SubscriptionId, TerminalProgram, ToolBodyPatch, ToolCall, ToolCallId,
        ToolStatus, UiCallId,
    };
    use maki_providers::{
        ContentBlock, ImageMediaType, ImageSource, Message, Model, ModelTier, Role,
    };
    use maki_storage::StateDir;
    use maki_storage::input_history::InputHistory;
    use maki_storage::sessions::{DEFAULT_TITLE, Effort, StoredThinking};
    use maki_storage::state_writer::StateWriter;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use serde_json::Value;
    use strum::IntoEnumIterator;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::sync::{oneshot, watch};
    use tokio::time::Instant;

    use super::super::host::Resync;
    use super::super::shared_queue::{Asked, QueueFeed, Word};
    use super::super::task::refused;
    use super::*;
    use crate::app::host::{YOLO_NOT_TAKEN_MSG, model_not_taken};
    use crate::app::session::policy;
    use crate::app::tests::{enter_runtime, open_pack_review, plugin_writes, test_app};
    use crate::app::{ByUser, MessageQueue, Mode as AppMode, Msg, NOT_HERE_MSG, QueuedMessage};
    use crate::chat::Chat;
    use crate::components::command::BUILTIN_COMMANDS;
    use crate::components::input::Submission;
    use crate::components::rewind_picker::RewindEntry;
    use crate::components::{
        Action, ActionDiscriminants, DisplayRole, ExitRequest, Needs, Status, buffer_text, key,
    };

    mod mcp;
    mod pickers;
    mod plan;
    mod tasks;
    mod waiting;
    mod windows;

    const SESSION: &str = "3n1JkqdKt4wRBXkNUyC5Ev";
    const CWD: &str = "/srv/project";
    const SHOWN_FOLDER: &str = "~/project";
    const BRANCH: &str = "main";
    const OTHER_BRANCH: &str = "feature/foo";
    const HOSTS_MODEL: &str = "hosts-plugin/secret-1";
    const KNOWN_MODEL: &str = "anthropic/claude-sonnet-4-20250514";
    const WINDOW: u32 = 123_000;
    const CAP: u32 = 50_000;
    const PLAN: &str = "/state/plans/calm-red-fox.md";
    const HOSTS_LEVEL: &str = "a-level-of-a-newer-maki";
    const HIGH: &str = "high";
    const DRAFT: &str = "half a thought";
    const PROMPT: &str = "run the build";
    const NEXT_PROMPT: &str = "and the tests";
    const GREET: &str = "project:greet";
    const FIX: &str = "user:fix";
    const BASH: &str = "bash";
    const CALL: &str = "toolu_bash";
    const ASK: &str = "ask-1";
    const OWN: &str = "s-own";
    const ANOTHER: &str = "s-another";
    const ANSWERED_BY_ANOTHER: &str = "answered on another client";
    const HOST: &str = "box";
    const REASON: &str = "No route to host";
    const SAID_BY_SSH: &str = "ssh: connect to host box port 22: No route to host";
    const LOGIN_ON_HOST: &str =
        "Token expired. Type /login to sign in on box, then press Enter to retry.";
    const BAD_KEY: &str = "authentication failed, run `maki auth login` or check your API key";
    const HOSTS_IMAGE: &str = "/srv/project/no-such-file-here/shot.png";
    const SCREEN: (u16, u16) = (120, 40);
    const LINE: &str = "yes, and then";
    const TYPED: &str = "neither";
    const QUESTION: &str = "Which color?";
    const OPTIONS: [&str; 2] = ["Red", "Blue"];
    const NO_THUMB: &str = "a long form has a scrollbar";
    const NOT_COVERED: &str = "the test leaves an action out";
    const SAYS_NOTHING: &str = "a tab must not tell its host what nobody asked for";
    const WRONG_MACHINE: &str = "acts on the machine of the tab";
    const BLANK: &str = "the test opens a new app on it";
    const NOT_RUN: &str = "the user typed a shell line";
    const NO_PICK: &str = "the user picked a model";
    const SHOWN_LINE: &str = "! make";
    const HIDDEN_LINE: &str = "!! make";
    const MAKE: &str = "make";
    const NAMED: &str = "the release";
    const MOVED_TO: &str = "/srv/other";
    const COPIED: &str = "only the fold has the messages";

    struct There {
        app: App,
        link: watch::Sender<LinkState>,
        unanswered: Arc<Unanswered>,
        /// What the host says to each command, if it does not take them.
        refuses: Option<ApiError>,
        queue: TabQueue,
        feed: QueueFeed,
        words: UnboundedReceiver<Word>,
        /// What the host got and no test looked at yet.
        got: Vec<Command>,
        /// What the commands it got were for, oldest first.
        asked: VecDeque<Asked>,
        laptop: TempDir,
    }

    fn config() -> SessionConfig {
        SessionConfig {
            model: HOSTS_MODEL.into(),
            mode: Mode::Build,
            thinking: Some(HIGH.into()),
            thinking_picked: true,
            fast: false,
            yolo: false,
            workflow: false,
            context_window: None,
        }
    }

    fn on_branch(branch: &str) -> Location {
        Location {
            folder: SHOWN_FOLDER.into(),
            branch: Some(branch.into()),
        }
    }

    fn view_with(config: SessionConfig) -> SessionView {
        let mut view = SessionView {
            context: Some(ContextFill {
                size: Some(10),
                window: WINDOW,
            }),
            location: Some(on_branch(BRANCH)),
            ..SessionView::default()
        };
        view.apply(&Sequenced {
            seq: maki_protocol::Seq(1),
            origin: None,
            by: None,
            event: SessionEvent::Config { config },
        });
        view
    }

    fn said(texts: &[&str]) -> Vec<CommittedMessage> {
        let messages = texts.iter().enumerate();
        messages
            .map(|(at, text)| CommittedMessage {
                id: MessageId(format!("m-{at}")),
                message: Message::user((*text).into()).into(),
            })
            .collect()
    }

    fn moved() -> BackgroundTask {
        BackgroundTask {
            call: ToolCallId(CALL.into()),
            tool: BASH.into(),
            name: BASH.into(),
            status: ToolStatus::Running,
            started_at: 0,
        }
    }

    impl There {
        fn open(view: SessionView) -> Self {
            Self::on(None, view)
        }

        /// On a host that `refuses` whatever it gets.
        fn on(refuses: Option<ApiError>, view: SessionView) -> Self {
            Self {
                refuses,
                ..Self::at(TempDir::new().unwrap(), view)
            }
        }

        fn at(laptop: TempDir, view: SessionView) -> Self {
            let _runtime = enter_runtime();
            let storage = StateDir::from_path(laptop.path().to_path_buf());
            let link = watch::channel(LinkState::Up).0;
            let client = Client {
                state_writer: StateWriter::new(storage.clone()),
                storage,
                ui_config: UiConfig::default(),
                input_history_size: DEFAULT_INPUT_HISTORY_SIZE,
                picker_memory: Arc::default(),
                host: Some(HOST.into()),
                link: link.subscribe(),
                own_host: None,
            };
            let unanswered = Arc::<Unanswered>::default();
            let (queue, feed, words) = queue(Start {
                config: view.config.clone().unwrap(),
                draft: told_draft(&view),
            });
            let id = SESSION.parse().unwrap();
            let heard = Arc::clone(&unanswered);
            let mut app = App::on(id, Path::new(CWD), client, queue.clone(), heard);
            app.show_told(view);
            Self {
                app,
                link,
                unanswered,
                refuses: None,
                queue,
                feed,
                words,
                got: Vec::new(),
                asked: VecDeque::new(),
                laptop,
            }
        }

        /// A tab on a session of this process, which reaches its host by the same port.
        fn here(mut view: SessionView) -> Self {
            view.config.as_mut().unwrap().model = KNOWN_MODEL.into();
            Self::open(view.clone()).in_this_process(view)
        }

        fn in_this_process(self, view: SessionView) -> Self {
            let mut there = self;
            let mut app = test_app();
            app.alone = None;
            app.queue = MessageQueue::new(there.queue.clone());
            app.resync(Resync {
                view: Box::new(view),
                missed_end: false,
                rewind_taken: None,
            });
            there.app = app;
            there
        }

        /// All the event loop does between two events, and what reached the host by then.
        fn posts(&mut self) -> Vec<Command> {
            let _ = self.app.tick();
            self.app.sync_host();
            self.queue.follow_config(&mut self.app);
            self.app.sync_host();
            let _ = self.app.tell_plugins();
            self.sends();
            mem::take(&mut self.got)
        }

        /// The host gets all that was sent.
        fn sends(&mut self) {
            while let Ok(word) = self.words.try_recv() {
                if let Word::Send { command, asked, .. } = word {
                    self.got.push(command);
                    self.asked.push_back(asked);
                }
            }
        }

        /// The host answers all that was sent. Returns what the tab hears of that.
        fn answers(mut self) -> (App, UnboundedReceiver<HostUpdate>) {
            self.sends();
            let (updates, heard) = unbounded_channel();
            let mut tab = TabHost::new(self.feed, updates);
            for asked in self.asked {
                let acked = match &self.refuses {
                    Some(error) => Err(error.clone()),
                    None => Ok(CommandAck::Accepted),
                };
                tab.answered(asked, acked);
            }
            (self.app, heard)
        }

        fn changes(&mut self) -> Vec<ConfigChange> {
            let posts = self.posts().into_iter();
            posts
                .map(|command| match command {
                    Command::Config { change } => change,
                    other => panic!("{SAYS_NOTHING}: {other:?}"),
                })
                .collect()
        }

        fn run(&mut self, name: &str, args: &str) -> Vec<Action> {
            self.app.input_box.set_input(&format!("{name} {args}"));
            self.app.update(Msg::Key(key(KeyCode::Enter)))
        }

        fn pick_the_hosts_model(&mut self) {
            self.run("/model", "");
            assert_eq!(self.posts(), [Command::ReadModels]);
            for typed in "secret".chars() {
                self.app.update(Msg::Key(key(KeyCode::Char(typed))));
            }
            self.pick_model();
        }

        /// Enter in the model picker, and what the event loop does about it.
        fn pick_model(&mut self) {
            let actions = self.app.update(Msg::Key(key(KeyCode::Enter)));
            let Ok([Action::ChangeModel(model)]) = <[Action; 1]>::try_from(actions) else {
                panic!("{NO_PICK}");
            };
            self.app.change(ConfigChange::Model { model });
        }

        /// Enter on `line`, and what the event loop does about it.
        fn run_line(&mut self, line: &str) -> ShellId {
            self.app.input_box.set_input(line);
            let mut actions = self.app.update(Msg::Key(key(KeyCode::Enter)));
            let Some(Action::ShellCommand {
                id,
                line,
                command,
                visible,
            }) = actions.pop()
            else {
                panic!("{NOT_RUN}");
            };
            self.queue.run_shell(id.clone(), line, command, visible);
            id
        }

        fn tell(&mut self, event: SessionEvent) {
            let event = Sequenced {
                seq: maki_protocol::Seq(2),
                origin: None,
                by: None,
                event,
            };
            self.app.follow(event, |_| {});
        }

        fn raise(&mut self, asked: Ask) {
            self.tell(SessionEvent::Ask {
                id: ask(),
                ask: asked,
            });
        }

        /// The client `by` answered the ask.
        fn hear_answer(&mut self, by: SubscriptionId) {
            let event = Sequenced {
                seq: maki_protocol::Seq(3),
                origin: None,
                by: Some(by),
                event: SessionEvent::AskResolved {
                    id: ask(),
                    resolver: AskResolver::Answered,
                },
            };
            self.app.follow(event, |_| {});
        }

        /// The host tells its fold anew, in which nothing is asked any more.
        fn fall_behind(&mut self) {
            self.app.resync(Resync {
                view: Box::new(view_with(config())),
                missed_end: false,
                rewind_taken: None,
            });
        }

        /// The host tells its settings, which reach the feed of the tab ahead of the screen.
        fn announce(&mut self, config: SessionConfig) {
            self.feed.announced(config.clone());
            self.tell(SessionEvent::Config { config });
        }

        fn tell_shell(&mut self, id: &ShellId, update: ShellUpdate) {
            let id = id.clone();
            self.tell(SessionEvent::Shell { id, update });
        }

        fn start_shell(&mut self, id: &ShellId, hide_from_model: bool) {
            let transcript = &self.app.told().root.transcript;
            let started = ShellUpdate::Started {
                command: MAKE.into(),
                hide_from_model,
                after: transcript.last().map(|last| last.id.clone()),
            };
            self.tell_shell(id, started);
        }

        fn rows(&mut self) -> Vec<(DisplayRole, String, Option<String>)> {
            let chat = self.app.main_chat();
            let rows = (0..chat.message_count()).filter_map(|at| chat.message_at(at));
            rows.map(|row| (row.role.clone(), row.text.clone(), row.annotation.clone()))
                .collect()
        }

        fn flash(&self) -> &str {
            self.app.flash_text().unwrap_or_default()
        }

        fn screen(&mut self) -> String {
            let mut terminal = Terminal::new(TestBackend::new(SCREEN.0, SCREEN.1)).unwrap();
            let drawn = terminal.draw(|frame| {
                self.app.view(frame);
            });
            buffer_text(drawn.unwrap().buffer)
        }

        fn files(&self) -> usize {
            fs::read_dir(self.laptop.path()).unwrap().count()
        }
    }

    /// Whether the event loop acts on this machine for it, whatever [`Action::needs`] says.
    /// No wildcard, so a new one has to pick.
    fn acts_here(action: &Action) -> bool {
        match action {
            Action::RebuildModel
            | Action::RefreshProvider { .. }
            | Action::AssignTier(..)
            | Action::UnassignTier(..)
            | Action::OpenUrl(_)
            | Action::PreparePack(_) => true,
            // The editor gets the text of the input box, which is of this machine, or a copy.
            // A model is kept here only for an own host, see `SpawnCtx::pick_model`.
            Action::ChangeModel(_)
            | Action::EditInputInEditor
            | Action::EditForPlugin { .. }
            | Action::SendMessage(_)
            | Action::ShellCommand { .. }
            | Action::ManualExit
            | Action::CancelAgent
            | Action::CancelSubagent { .. }
            | Action::StopTask(_)
            | Action::Rewind(_)
            | Action::AnswerAsk { .. }
            | Action::AnswerForm { .. }
            | Action::OpenElsewhere { .. }
            | Action::OpenSession { .. }
            | Action::Flash(_)
            | Action::ListFiles { .. }
            | Action::Compact(_)
            | Action::Btw(_)
            | Action::RenewHost { .. }
            | Action::MoveThere(_)
            | Action::OpenTerminal { .. }
            | Action::Suspend => false,
        }
    }

    fn model_named(spec: &str) -> ModelInfo {
        ModelInfo {
            spec: spec.into(),
            ..ModelInfo::default()
        }
    }

    /// As its host tells them once every provider answered.
    fn list_of(models: Vec<ModelInfo>) -> ModelList {
        ModelList {
            models,
            ..ModelList::default()
        }
    }

    /// What this machine would do with the host's model, were it asked.
    fn settings_of_this_machine() {
        let ours = ModelDefaults {
            thinking: Some(StoredThinking::Effort { level: Effort::Low }),
            context_window: Some(CAP),
        };
        let models = [HOSTS_MODEL, KNOWN_MODEL].map(|spec| (spec.to_owned(), ours.clone()));
        install_model_settings(Some(CAP), BTreeMap::from(models));
    }

    /// Nothing a tab has by itself is a wish of its user: no model it cannot resolve, no
    /// level it cannot read, no plan file it would name itself.
    #[test_case(|_| {} ; "a_model_only_the_host_knows")]
    #[test_case(|it| it.model = KNOWN_MODEL.into() ; "a_model_this_machine_has_settings_for")]
    #[test_case(|it| it.model = "no-slash".into() ; "a_model_named_in_no_way_we_know")]
    #[test_case(|it| it.thinking = None ; "no_level")]
    #[test_case(|it| it.thinking = Some(HOSTS_LEVEL.into()) ; "a_level_of_a_newer_host")]
    #[test_case(|it| it.mode = Mode::Plan { path: Some(PLAN.into()) } ; "plan_mode")]
    #[test_case(|it| it.mode = Mode::Plan { path: None } ; "plan_mode_without_a_file")]
    #[test_case(|it| (it.model, it.fast) = (KNOWN_MODEL.into(), true) ; "fast_on_a_model_we_deny_it")]
    #[test_case(|it| it.context_window = Some(CAP) ; "a_cap")]
    #[test_case(|it| (it.yolo, it.workflow) = (true, true) ; "yolo_and_workflow")]
    fn the_settings_are_those_of_the_host(set: fn(&mut SessionConfig)) {
        settings_of_this_machine();
        let mut told = config();
        set(&mut told);
        let mut opened = There::open(view_with(told.clone()));
        assert_eq!(opened.posts(), [], "{SAYS_NOTHING}");
        assert_eq!(opened.app.state.config, told);
        assert_eq!(opened.files(), 0);

        let mut changed = There::open(view_with(config()));
        changed.announce(told.clone());
        assert_eq!(changed.posts(), [], "{SAYS_NOTHING}");
        assert_eq!(changed.app.state.config, told);
        changed.announce(config());
        assert_eq!(changed.posts(), [], "{SAYS_NOTHING}");
        assert_eq!(changed.app.state.config, config());
    }

    /// The spec and the window are the host's, whatever this machine would make of them.
    #[test_case(HOSTS_MODEL ; "known_to_the_host_alone")]
    #[test_case(KNOWN_MODEL ; "known_here_with_another_window")]
    fn a_model_shows_as_the_host_has_it(spec: &str) {
        settings_of_this_machine();
        let mut there = There::open(view_with(SessionConfig {
            model: spec.into(),
            ..config()
        }));
        assert_eq!(there.app.state.model.spec(), spec);
        assert_eq!(there.app.state.model.context_window, WINDOW);
        let screen = there.screen();
        assert!(screen.contains(spec), "{screen}");
        assert!(screen.contains("123.0k"), "{screen}");
        let place = format!("{HOST}:{SHOWN_FOLDER}");
        assert!(screen.contains(&place), "{screen}");
    }

    /// This machine knows the model as well, and its host serves it in another way.
    #[test]
    fn what_a_model_can_do_is_the_word_of_its_host() {
        const LOW: &str = "low";
        settings_of_this_machine();
        let mut there = There::open(SessionView {
            models: list_of(vec![ModelInfo {
                spec: KNOWN_MODEL.into(),
                context_window: Some(WINDOW),
                levels: Some(vec![LOW.into(), HIGH.into()]),
                fast: Some(true),
                images: Some(false),
                ..ModelInfo::default()
            }]),
            ..view_with(config())
        });
        let model = KNOWN_MODEL.to_owned();
        there.app.change(ConfigChange::Model { model });

        let model = &there.app.state.model;
        assert_eq!(model.context_window, WINDOW);
        assert!(model.supports_fast() && model.supports_thinking());
        assert!(!model.supports_vision());
    }

    /// A pick says the model and nothing else, as the host finds the level itself.
    #[test]
    fn a_picked_model_brings_no_level_of_this_machine() {
        settings_of_this_machine();
        let view = SessionView {
            models: list_of([HOSTS_MODEL, KNOWN_MODEL].map(model_named).into()),
            ..view_with(config())
        };
        let mut there = There::open(view);
        assert!(there.run("/model", "").is_empty());
        assert_eq!(there.posts(), [Command::ReadModels]);
        let screen = there.screen();
        assert!(screen.contains("hosts-plugin "), "{screen}");
        for typed in "sonnet".chars() {
            there.app.update(Msg::Key(key(KeyCode::Char(typed))));
        }
        there.pick_model();
        let model = KNOWN_MODEL.to_owned();
        assert_eq!(there.changes(), [ConfigChange::Model { model }]);
        assert_eq!(there.changes(), []);
        assert_eq!(there.files(), 0);
    }

    #[test_case("/yolo", "", ConfigChange::Yolo { on: true } ; "yolo")]
    #[test_case("/workflow", "", ConfigChange::Workflow { on: true } ; "workflow")]
    #[test_case("/fast", "", ConfigChange::Fast { on: true } ; "fast")]
    #[test_case("/context", "50000", ConfigChange::ContextWindow { tokens: Some(CAP) } ; "context")]
    fn what_the_user_sets_goes_to_the_host(name: &str, args: &str, change: ConfigChange) {
        let mut there = There::open(view_with(config()));
        assert!(!there.run(name, args).iter().any(acts_here));
        assert_eq!(there.changes(), [change]);
        assert_eq!(there.changes(), []);
    }

    /// The tab shows it already, but another client can have changed it a moment ago.
    #[test_case(|it| { it.app.pick_thinking(HIGH).unwrap(); }, ConfigChange::Thinking { thinking: Some(HIGH.into()) } ; "thinking")]
    #[test_case(There::pick_the_hosts_model, ConfigChange::Model { model: HOSTS_MODEL.into() } ; "model")]
    #[test_case(|it| drop(it.run("/context", "default")), ConfigChange::ContextWindow { tokens: None } ; "context")]
    #[test_case(|it| it.app.set_fast(false).unwrap(), ConfigChange::Fast { on: false } ; "fast")]
    #[test_case(|it| it.app.set_mode(AppMode::Build), ConfigChange::Mode { mode: Mode::Build } ; "mode")]
    fn what_the_user_sets_again_goes_to_the_host_too(set: fn(&mut There), change: ConfigChange) {
        let mut there = There::open(SessionView {
            models: list_of(vec![model_named(HOSTS_MODEL)]),
            ..view_with(config())
        });
        set(&mut there);
        assert_eq!(there.changes(), [change]);
        assert_eq!(there.changes(), []);
    }

    /// Only told. It would change the session of whoever else is on it.
    #[test_case(false, YOLO_NOT_TAKEN_MSG ; "off_on_the_host")]
    #[test_case(true, "" ; "on_there")]
    fn a_yolo_the_host_did_not_take_is_told(yolo: bool, told: &str) {
        let mut there = There::open(view_with(SessionConfig { yolo, ..config() }));
        there.app.check_yolo_taken();
        assert_eq!(there.app.main_chat().last_message_text(), told);
        assert_eq!(there.changes(), []);
    }

    #[test_case(KNOWN_MODEL, &model_not_taken(KNOWN_MODEL, HOSTS_MODEL) ; "another_on_the_host")]
    #[test_case(HOSTS_MODEL, "" ; "in_use_there")]
    fn a_model_the_host_did_not_take_is_told(asked: &str, told: &str) {
        let mut there = There::open(view_with(config()));
        there.app.check_model_taken(asked);
        assert_eq!(there.app.main_chat().last_message_text(), told);
        assert_eq!(there.changes(), []);
    }

    /// The list is the host's, a rule goes by a command, and no file of this machine has a
    /// say.
    #[test]
    fn a_remote_tab_lists_and_removes_the_rules_of_its_host() {
        let mut there = There::open(view_with(config()));
        assert!(there.run("/permissions", "").is_empty());
        assert_eq!(there.posts(), [Command::ReadPermissionRules]);

        let rule = PermissionRule {
            layer: RuleLayer::Session,
            tool: BASH.into(),
            scope: Some(PROMPT.into()),
            effect: RuleEffect::Allow,
        };
        let event = Sequenced {
            seq: maki_protocol::Seq(2),
            origin: None,
            by: None,
            event: SessionEvent::PermissionRules(PermissionRules {
                rules: vec![rule.clone()],
                project_read_only: false,
                error: None,
            }),
        };
        there.app.follow(event, |_| {});
        let screen = there.screen();
        assert!(screen.contains(PROMPT), "{screen}");
        for _ in 0..2 {
            assert_eq!(there.posts(), []);
            let remove = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
            assert!(there.app.update(Msg::Key(remove)).is_empty());
        }

        let rule = Box::new(rule);
        assert_eq!(there.posts(), [Command::RemovePermissionRule { rule }]);
        assert_eq!(there.files(), 0);
    }

    /// Also back to the level that was shown for one this build cannot read.
    #[test]
    fn a_level_goes_out_however_the_last_one_showed() {
        let mut there = There::open(view_with(SessionConfig {
            thinking: Some(HOSTS_LEVEL.into()),
            ..config()
        }));
        for level in ["low", "off"] {
            there.app.pick_thinking(level).unwrap();
            let thinking = Some(level.to_owned());
            assert_eq!(there.changes(), [ConfigChange::Thinking { thinking }]);
        }
        assert_eq!(there.files(), 0);
    }

    /// The host names the plan file, and no file of this machine is taken for it.
    #[test_case(There::open ; "on_another_host")]
    #[test_case(There::here ; "in_this_process")]
    fn the_host_picks_the_plan_file(open: fn(SessionView) -> There) {
        let mut there = open(view_with(config()));
        there.app.update(Msg::Key(key(KeyCode::Tab)));
        let plan = |path: Option<&str>| Mode::Plan {
            path: path.map(PathBuf::from),
        };
        assert_eq!(there.changes(), [ConfigChange::Mode { mode: plan(None) }]);
        there.app.submit_prompt(crate::app::QueuedMessage {
            text: PROMPT.into(),
            images: Vec::new(),
        });
        let Some(Asked::Change(key)) = there.asked.pop_front() else {
            panic!("{SAYS_NOTHING}");
        };
        let told = SessionConfig {
            mode: plan(Some(PLAN)),
            ..config()
        };
        there.announce(told.clone());
        there.feed.settled(&key);
        assert_eq!(there.posts(), []);
        assert_eq!(there.app.state.config, told);
        assert_eq!(there.app.plan_path(), Some(Path::new(PLAN)));
        assert_eq!(there.files(), 0);
    }

    /// A plan file of the same name can be on this machine too.
    #[test]
    fn a_plan_of_this_machine_is_never_shown_for_the_hosts() {
        let here = TempDir::new().unwrap();
        let path = here.path().join("plan.md");
        fs::write(&path, PROMPT).unwrap();
        let mut there = There::open(SessionView {
            plan_file: Some(PlanFile {
                path: path.clone(),
                shown: true,
            }),
            ..view_with(SessionConfig {
                mode: Mode::Plan { path: Some(path) },
                ..config()
            })
        });
        let toggle = KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL);
        there.app.update(Msg::Key(toggle));
        let act = PlanAct::Offer;
        assert_eq!(there.posts(), [Command::Plan { act }]);
        assert!(!there.screen().contains(PROMPT));
        assert_eq!(there.app.main_chat().message_count(), 0);
    }

    /// As after `/new`, and as in another maki on this machine.
    #[test]
    fn the_next_session_there_recalls_what_was_typed() {
        let mut left = There::open(view_with(config()));
        left.run(PROMPT, "");
        left.app.save_input_history();

        let mut next = There::at(left.laptop, view_with(config()));
        next.app.update(Msg::Key(key(KeyCode::Up)));

        assert_eq!(next.app.input_box.buffer.value(), PROMPT);
        let same_folder_here = InputHistory::load(
            &StateDir::from_path(next.laptop.path().to_path_buf()),
            Path::new(CWD),
            DEFAULT_INPUT_HISTORY_SIZE,
        );
        assert!(same_folder_here.is_empty());
    }

    /// Every command, typed in every way it takes.
    #[test]
    fn no_command_acts_on_this_machine() {
        let folder = std::env::current_dir().unwrap();
        for command in BUILTIN_COMMANDS {
            for (args, bang) in [
                ("", false),
                ("", true),
                ("model 5000", false),
                ("/tmp", false),
            ] {
                let mut there = There::open(SessionView {
                    root: maki_protocol::ThreadView {
                        transcript: said(&[PROMPT]),
                        ..Default::default()
                    },
                    ..view_with(config())
                });
                let bang_or_not = if bang { "!" } else { "" };
                let actions = there.run(&format!("{}{bang_or_not}", command.name), args);
                let name = command.name;
                assert!(
                    !actions.iter().any(acts_here),
                    "{name} {args} {WRONG_MACHINE}"
                );
                let is_run = args.split_whitespace().count() <= command.max_args;
                if command.needs == Needs::OwnHost && is_run && (command.bang || !bang) {
                    assert_eq!(there.flash(), NOT_HERE_MSG, "{name}");
                    assert!(actions.is_empty(), "{name}");
                    assert_eq!(there.app.exit_request, ExitRequest::None);
                }
                assert_eq!(there.files(), 0, "{name} {args} {WRONG_MACHINE}");
            }
        }
        assert_eq!(std::env::current_dir().unwrap(), folder);
    }

    /// Whatever key reaches the chat, or a list the user can open.
    #[test_case(None ; "in_the_chat")]
    #[test_case(Some("/model") ; "in_the_model_picker")]
    #[test_case(Some("/usage") ; "in_the_usage")]
    #[test_case(Some("/help") ; "in_the_help")]
    fn no_key_acts_on_this_machine(opens: Option<&str>) {
        let chars = ('a'..='z').chain('0'..='9').map(KeyCode::Char);
        let named = [
            KeyCode::Tab,
            KeyCode::Enter,
            KeyCode::Esc,
            KeyCode::Up,
            KeyCode::Delete,
        ];
        let codes: Vec<KeyCode> = chars.chain(named).collect();
        let modifiers = [KeyModifiers::NONE, KeyModifiers::CONTROL, KeyModifiers::ALT];
        for (code, modifier) in codes
            .iter()
            .flat_map(|code| modifiers.map(|modifier| (*code, modifier)))
        {
            let mut there = There::open(SessionView {
                models: list_of(vec![model_named(KNOWN_MODEL)]),
                ..view_with(config())
            });
            if let Some(command) = opens {
                there.run(command, "");
                there.app.update(Msg::Key(key(KeyCode::Down)));
            }
            let pressed = KeyEvent::new(code, modifier);
            let actions = there.app.update(Msg::Key(pressed));
            assert!(
                !actions.iter().any(acts_here),
                "{pressed:?} {WRONG_MACHINE}"
            );
            assert_eq!(there.files(), 0, "{pressed:?} {WRONG_MACHINE}");
        }
    }

    #[test_case(SHOWN_LINE, false ; "shown_to_the_model")]
    #[test_case(HIDDEN_LINE, true ; "hidden_from_it")]
    fn a_shell_line_goes_to_the_host(line: &str, hide_from_model: bool) {
        let mut there = There::open(view_with(config()));
        there.run_line(line);
        let command = MAKE.into();
        let sent = Command::Shell {
            command,
            hide_from_model,
        };
        assert_eq!(there.posts(), [sent]);
        assert_eq!(there.rows(), [(DisplayRole::User, line.into(), None)]);
        assert_eq!(there.app.input_box.buffer.value(), "");
    }

    /// The host never asks about a `!`, so what the tab checks is all there is.
    #[test]
    fn a_plugins_shell_line_is_refused_on_a_remote_tab() {
        let mut there = There::open(view_with(config()));
        plugin_writes(&mut there.app, SHOWN_LINE);
        let actions = there.app.update(Msg::Key(key(KeyCode::Enter)));
        assert!(actions.is_empty());
        assert_eq!(there.app.input_box.buffer.value(), SHOWN_LINE);
        assert_eq!(there.app.main_chat().message_count(), 0);
    }

    /// No cancel of a run stops a command, so the tab names each: one that runs and one the
    /// host has yet to tell of, but none that ended.
    #[test]
    fn esc_stops_a_shell_line_too() {
        let mut there = There::open(running_call());
        let lines = [SHOWN_LINE, SHOWN_LINE, HIDDEN_LINE];
        let [running, ended, sent] = lines.map(|line| there.run_line(line));
        for id in [&running, &ended] {
            there.start_shell(id, false);
        }
        let end = ShellEnd {
            status: ToolStatus::Done,
            message: None,
        };
        there.tell_shell(&ended, ShellUpdate::Ended(end));
        there.posts();

        for _ in 0..2 {
            there.app.update(Msg::Key(key(KeyCode::Esc)));
        }
        let posts = there.posts().into_iter();
        let cancels = posts.filter(|it| matches!(it, Command::Cancel { .. }));
        let stop = |id| Command::Cancel {
            target: CancelTarget::Shell { id },
        };
        let expected = [running, sent].map(stop);
        assert_eq!(cancels.collect::<Vec<_>>(), expected);
    }

    /// What the tab was told since may say that it ran, and then its row is all there is.
    #[test_case(false ; "that_never_ran")]
    #[test_case(true ; "that_ran_all_the_same")]
    fn a_refused_shell_line_is_told(has_run: bool) {
        let mut there = There::open(view_with(config()));
        let id = there.run_line(SHOWN_LINE);
        if has_run {
            there.start_shell(&id, false);
        }
        there.app.shell_refused(&id, REASON);
        let is_told = there.rows().iter().any(|(_, text, _)| text == REASON);
        assert_eq!(is_told, !has_run);
        there.app.redraw();
        let rows = there.rows();
        let lines = rows.iter().filter(|(_, text, _)| text == SHOWN_LINE);
        assert_eq!(lines.count(), usize::from(has_run));
    }

    /// The message that tells the model comes later, and the chat reads the same whether it
    /// was drawn as things happened or from the fold.
    #[test]
    fn a_shell_line_shows_once_where_it_ran() {
        let mut there = There::open(SessionView {
            root: maki_protocol::ThreadView {
                transcript: said(&[PROMPT]),
                ..Default::default()
            },
            ..view_with(config())
        });
        let failed = there.run_line(SHOWN_LINE);
        there.start_shell(&failed, false);
        let running = there.run_line(HIDDEN_LINE);
        there.start_shell(&running, true);
        for id in [&failed, &running] {
            let delta = NEXT_PROMPT.into();
            there.tell_shell(id, ShellUpdate::Output { delta });
        }
        let end = ShellEnd {
            status: ToolStatus::Error,
            message: Some(REASON.into()),
        };
        there.tell_shell(&failed, ShellUpdate::Ended(end));
        let told = told_as(MAKE, NEXT_PROMPT, true);
        there.tell(SessionEvent::MessageCommitted(CommittedMessage {
            id: MessageId(failed.0),
            message: Message::user_display(told, SHOWN_LINE.into()).into(),
        }));

        let live = there.rows();
        let texts: Vec<&str> = live.iter().map(|(_, text, _)| text.as_str()).collect();
        let body = format!("{MAKE}\n{NEXT_PROMPT}");
        let body = body.as_str();
        assert_eq!(texts, [PROMPT, SHOWN_LINE, body, HIDDEN_LINE, body]);
        assert_eq!(live[2].2.as_deref(), Some(REASON));
        assert_eq!(there.app.main_chat().in_progress_count(), 1);
        there.app.redraw();
        assert_eq!(there.rows(), live);
        assert_eq!(there.app.main_chat().in_progress_count(), 1);
    }

    /// The host expands them, so they go out as they were typed.
    #[test_case(There::open, GREET, "world" ; "a_custom_command")]
    #[test_case(There::open, FIX, "" ; "one_that_takes_no_arguments")]
    #[test_case(There::here, GREET, "world" ; "a_custom_command_of_this_process")]
    #[test_case(There::here, FIX, "" ; "one_of_this_process_that_takes_no_arguments")]
    fn the_palette_has_what_the_host_offers(
        open: fn(SessionView) -> There,
        name: &str,
        args: &str,
    ) {
        let offered = |name: &str, hint: Option<&str>| CommandInfo {
            name: name.into(),
            description: PROMPT.into(),
            hint: hint.map(str::to_owned),
            max_args: hint.is_none().then_some(0),
            plugin: false,
        };
        let mut there = open(SessionView {
            commands: vec![
                offered("compact", Some("[what]")),
                offered(GREET, Some("<who>")),
                offered(FIX, None),
            ],
            ..view_with(config())
        });
        there.app.input_box.set_input("/");
        let _ = there.app.tick();
        assert!(there.screen().contains(PROMPT));

        let line = format!("/{name} {args}");
        let actions = there.run(&format!("/{name}"), args);
        let [Action::SendMessage(message)] = &actions[..] else {
            panic!("{line} starts a run");
        };
        assert_eq!(message.text, line.trim_end());
        assert!(matches!(
            &there.run("/compact", "")[..],
            [] | [Action::Compact(None)]
        ));
    }

    /// The host's config gives it, and gives the next model another one.
    #[test_case(true, Some(HIGH) ; "a_picked_one_goes_along")]
    #[test_case(false, None ; "one_of_the_config_does_not")]
    fn a_level_of_the_config_is_not_picked_after_new(thinking_picked: bool, asked: Option<&str>) {
        let mut there = There::open(view_with(SessionConfig {
            thinking_picked,
            workflow: true,
            ..config()
        }));
        let actions = there.run("/new", "");
        let [Action::OpenElsewhere { request, .. }] = &actions[..] else {
            panic!("/new asks for one session: {:?}", there.flash());
        };
        let OpenSession::New { config, .. } = request.as_ref() else {
            panic!("a blank one");
        };
        assert_eq!(config.thinking.as_deref(), asked);
        assert_eq!(config.workflow, Some(true));
    }

    /// The tab asks for them and goes on as it is, since the session does too.
    #[test]
    fn a_new_session_and_a_fork_are_asked_of_the_host() {
        let told = SessionConfig {
            mode: Mode::Plan {
                path: Some(PLAN.into()),
            },
            context_window: Some(CAP),
            ..config()
        };
        let mut there = There::open(SessionView {
            root: maki_protocol::ThreadView {
                transcript: said(&[PROMPT, NEXT_PROMPT]),
                ..Default::default()
            },
            background: vec![moved()],
            ..view_with(told)
        });
        let asked = StartConfig {
            model: Some(HOSTS_MODEL.into()),
            mode: Some(Mode::Plan { path: None }),
            thinking: Some(HIGH.into()),
            fast: Some(false),
            workflow: Some(false),
            yolo: Some(false),
            context_window: Some(CAP),
        };
        let actions = there.run("/new", "");
        let [
            Action::OpenElsewhere {
                request,
                draft: None,
            },
        ] = &actions[..]
        else {
            panic!("/new asks for one session: {:?}", there.flash());
        };
        let OpenSession::New { cwd, config, .. } = request.as_ref() else {
            panic!("a blank one");
        };
        assert_eq!((cwd.as_path(), config), (Path::new(CWD), &asked));

        let entry = |turn_index| RewindEntry {
            turn_index,
            prompt_preview: NEXT_PROMPT.into(),
            prompt_text: NEXT_PROMPT.into(),
        };
        let actions = there.app.fork_session(Some(entry(1)));
        let [Action::OpenElsewhere { request, draft }] = &actions[..] else {
            panic!("a fork asks for one session");
        };
        let OpenSession::Fork { source, at, .. } = request.as_ref() else {
            panic!("a copy");
        };
        assert_eq!(source.0, SESSION);
        let at = at.as_ref().unwrap();
        assert_eq!(
            (at.message.0.as_str(), &at.side),
            ("m-1", &CursorSide::Before)
        );
        assert_eq!(draft.as_deref(), Some(NEXT_PROMPT));
        for keeps_nothing_or_is_gone in [0, 2] {
            let entry = entry(keeps_nothing_or_is_gone);
            assert!(there.app.fork_session(Some(entry)).is_empty());
        }

        // Another client may have said more by then, which this screen does not show.
        let actions = there.run("/fork", "");
        let [
            Action::OpenElsewhere {
                request,
                draft: None,
            },
        ] = &actions[..]
        else {
            panic!("a fork asks for one session");
        };
        let OpenSession::Fork { at, config, .. } = request.as_ref() else {
            panic!("a copy");
        };
        let at = at.as_ref().unwrap();
        assert_eq!(
            (at.message.0.as_str(), &at.side),
            ("m-1", &CursorSide::After)
        );
        assert_eq!(config, &asked);
        assert_eq!(there.files(), 0);
    }

    /// A copy of a message holds its pictures too. A long session that is copied at each
    /// change gets slow.
    #[test_case(There::open ; "on_another_host")]
    #[test_case(There::here ; "in_this_process")]
    fn a_change_of_config_copies_no_message(open: fn(SessionView) -> There) {
        let data: Arc<str> = PROMPT.into();
        // Of a call that has no row, or that would hold it as well.
        let picture = ContentBlock::Image {
            source: ImageSource::new(ImageMediaType::Png, Arc::clone(&data)),
            tool_use_id: Some(CALL.into()),
        };
        let message = Message {
            content: vec![ContentBlock::tool_result(CALL, PROMPT, false), picture],
            ..Message::default()
        };
        let told = CommittedMessage {
            id: MessageId(CALL.into()),
            message: message.into(),
        };
        let mut there = open(SessionView {
            root: maki_protocol::ThreadView {
                transcript: vec![told],
                ..Default::default()
            },
            ..view_with(config())
        });

        let config = SessionConfig {
            workflow: true,
            ..config()
        };
        there.tell(SessionEvent::Config { config });
        let _ = there.posts();

        let (own, folds) = (1, 1);
        assert_eq!(Arc::strong_count(&data), own + folds, "{COPIED}");
    }

    #[test_case(There::open ; "on_another_host")]
    #[test_case(There::here ; "in_this_process")]
    fn every_tab_reads_its_session_from_the_fold(open: fn(SessionView) -> There) {
        let mut there = open(SessionView {
            cwd: Some(MOVED_TO.into()),
            ..view_with(config())
        });
        assert_eq!(there.app.state.cwd, Path::new(MOVED_TO));
        assert_eq!(there.app.title(), DEFAULT_TITLE);
        assert!(!there.app.has_content());

        for told in said(&[PROMPT, NEXT_PROMPT]) {
            there.tell(SessionEvent::MessageCommitted(told));
        }
        let title = NAMED.into();
        there.tell(SessionEvent::Title { title });
        there.tell(SessionEvent::Cwd { cwd: CWD.into() });

        assert_eq!(there.app.state.cwd, Path::new(CWD));
        assert_eq!(there.app.title(), NAMED);
        assert!(there.app.has_content());
        for _ in 0..2 {
            there.app.update(Msg::Key(key(KeyCode::Esc)));
        }
        let screen = there.screen();
        for turn in [format!("1: {PROMPT}"), format!("2: {NEXT_PROMPT}")] {
            assert!(screen.contains(&turn), "{screen}");
        }
    }

    /// Nothing of the session ends with the tab, so it does not warn.
    #[test]
    fn a_quit_leaves_background_work_alone() {
        let mut there = There::open(SessionView {
            background: vec![moved()],
            ..view_with(config())
        });
        assert!(there.app.is_working());
        assert_eq!(there.app.awaited_tasks(), 1);
        assert!(matches!(&there.run("/exit", "")[..], [Action::ManualExit]));
        assert_eq!(there.files(), 0);
    }

    /// What the answers do is for the host to say, and its folder cannot be trusted from
    /// here yet, so nothing may suggest it.
    #[test_case(ProjectAnswers::Saved, "Always (project)" ; "a_trusted_folder")]
    #[test_case(ProjectAnswers::SessionOnly, "Project (this session)" ; "an_untrusted_one")]
    #[test_case(ProjectAnswers::SessionUntilTrusted, "Project (this session)" ; "one_with_nothing_to_load")]
    fn a_prompt_says_where_the_host_puts_the_answer(told: ProjectAnswers, shown: &str) {
        let mut there = There::open(view_with(config()));
        let permission = PermissionAsk {
            tool_call: ToolCallId(CALL.into()),
            tool: BASH.into(),
            raw_input: Default::default(),
            scopes: vec!["ls".into()],
            reason: None,
            project_answers: told,
        };
        there.raise(Ask::Permission(Box::new(permission)));
        let screen = there.screen();
        assert!(screen.contains(shown), "{screen}");
        let title = format!("Permission Required on {HOST}");
        assert!(screen.contains(&title), "{screen}");
        assert!(!screen.contains("/trust"), "{screen}");
        let actions = there.app.update(Msg::Key(key(KeyCode::Char('y'))));
        assert!(matches!(&actions[..], [Action::AnswerAsk { .. }]));
    }

    /// `/trust` helps here, and only where it loads nothing. Anywhere else that yes runs
    /// what the user was asked about already.
    #[test_case(ProjectAnswers::Saved, false, false ; "a_trusted_folder")]
    #[test_case(ProjectAnswers::SessionUntilTrusted, true, true ; "one_with_nothing_to_load")]
    #[test_case(ProjectAnswers::SessionOnly, true, false ; "an_untrusted_one")]
    fn a_prompt_in_this_process_goes_by_the_word_of_its_host(
        told: ProjectAnswers,
        warns: bool,
        suggests_trust: bool,
    ) {
        let mut tab = There::here(view_with(config()));
        let permission = PermissionAsk {
            tool_call: ToolCallId(CALL.into()),
            tool: BASH.into(),
            raw_input: Default::default(),
            scopes: vec!["ls".into()],
            reason: None,
            project_answers: told,
        };
        tab.raise(Ask::Permission(Box::new(permission)));
        let screen = tab.screen();
        assert_eq!(screen.contains("not trusted"), warns, "{screen}");
        assert_eq!(screen.contains("/trust"), suggests_trust, "{screen}");
    }

    fn finished_call() -> SessionView {
        let mut view = running_call();
        view.root.runs.clear();
        for state in view.root.calls.values_mut() {
            state.movable = false;
            state.call.status = ToolStatus::Done;
            state.call.raw_input = Some(Arc::default());
            state.call.output = Some(Arc::new(ToolOutput::Plain(PROMPT.into())));
        }
        view.root.transcript = vec![CommittedMessage {
            id: MessageId(CALL.into()),
            message: Message {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use(CALL, BASH, Value::Null)],
                ..Message::default()
            }
            .into(),
        }];
        view
    }

    fn running_call() -> SessionView {
        let call = ToolCall {
            id: ToolCallId(CALL.into()),
            tool: BASH.into(),
            status: ToolStatus::Running,
            summary: Some(BASH.into()),
            raw_input: None,
            annotation: None,
            allowed_by: None,
            written_path: None,
            backgrounded: false,
            parts: Vec::new(),
            output: None,
            header: None,
            duration_ms: None,
            moved_at: None,
            ended_at: None,
        };
        let state = CallState {
            call,
            body: None,
            part_bodies: BTreeMap::new(),
            movable: true,
        };
        let mut view = view_with(config());
        view.root.calls.insert(ToolCallId(CALL.into()), state);
        view.root.runs.push(maki_protocol::RunRecord {
            run: maki_protocol::RunId("r-1".into()),
            cause: maki_protocol::RunCause::Prompt { items: Vec::new() },
            by: None,
            ended: None,
        });
        view
    }

    /// The host asks the plugin that decides, and the user hears what it said.
    #[test_case(None, "Moved 1 call to the background", false ; "moved")]
    #[test_case(Some(PROMPT), PROMPT, false ; "not_movable")]
    #[test_case(None, "Moved 1 call to the background", true ; "moved_in_this_process")]
    #[test_case(Some(PROMPT), PROMPT, true ; "not_movable_in_this_process")]
    #[tokio::test]
    async fn the_host_moves_a_call(refusal: Option<&str>, told: &str, is_here: bool) {
        let refuses = refusal.map(|message| ApiError::Rejected {
            code: RejectCode::NotMovable,
            message: message.into(),
        });
        let mut view = running_call();
        view.config.as_mut().unwrap().model = KNOWN_MODEL.into();
        let there = There::on(refuses, view.clone());
        let mut there = match is_here {
            true => there.in_this_process(view),
            false => there,
        };
        assert_eq!(there.app.status, Status::Streaming);
        let press = KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert!(there.app.update(Msg::Key(press)).is_empty());
        let call = ToolCallId(CALL.into());
        assert_eq!(there.posts(), [Command::Background { call }]);
        let (mut app, _heard) = there.answers();
        let _ = app.tick();
        assert_eq!(app.flash_text(), Some(told));
    }

    /// Told as it begins and as it ends, whatever closed the form, and not on each pass.
    #[test]
    fn a_form_of_the_tab_holds_wakes_while_it_is_open() {
        let mut there = There::open(view_with(config()));
        let hold = |on| Command::HoldWakes { on };
        open_pack_review(&mut there.app);
        assert_eq!(there.posts(), [hold(true)]);
        assert_eq!(there.posts(), []);
        there.app.close_all_overlays();
        assert_eq!(there.posts(), [hold(false)]);
        assert_eq!(there.posts(), []);
    }

    /// The host says ahead that a result starts a run, so the tab never reads as idle
    /// before it. A user at a form of the tab is waited for, and no run comes.
    #[test]
    fn a_wake_that_is_due_is_work_unless_the_tab_holds_it() {
        let mut there = There::open(SessionView {
            wakes: true,
            ..view_with(config())
        });
        assert!(there.app.is_working());
        open_pack_review(&mut there.app);
        assert!(!there.app.is_working());
    }

    /// The tab knows no run it could name. A cancel of all would drop what another client
    /// has queued, so there Esc leaves the run alone.
    #[test_case(false ; "alone")]
    #[test_case(true ; "beside_the_prompt_of_another_client")]
    fn esc_stops_the_run_a_result_is_about_to_start(is_beside: bool) {
        let queued = QueueItem {
            id: QueueItemId(PROMPT.into()),
            by: None,
            work: QueuedWork::Compact { instructions: None },
        };
        let mut there = There::open(SessionView {
            wakes: true,
            queue: Vec::from_iter(is_beside.then_some(queued)),
            ..view_with(config())
        });
        for _ in 0..2 {
            there.app.update(Msg::Key(key(KeyCode::Esc)));
        }
        let target = CancelTarget::All;
        let stop = (!is_beside).then_some(Command::Cancel { target });
        assert_eq!(there.posts(), Vec::from_iter(stop));
    }

    /// The box has it back, so the tab does not wipe it on the host either.
    #[test]
    fn the_draft_comes_back_with_the_session() {
        let mut there = There::open(SessionView {
            draft: DRAFT.into(),
            ..view_with(config())
        });
        assert_eq!(there.app.input_box.buffer.value(), DRAFT);
        assert_eq!(there.posts(), [], "{SAYS_NOTHING}");
        assert_eq!(there.app.state.cwd, Path::new(CWD), "{BLANK}");
        assert!(Model::from_spec(HOSTS_MODEL).is_err());
    }

    fn one_of_each() -> Vec<Action> {
        let name = || CALL.to_owned();
        let tier = ModelTier::Medium;
        let request = OpenSession::New {
            id: None,
            cwd: CWD.into(),
            policy: policy(),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        let cursor = Cursor {
            message: MessageId(name()),
            side: CursorSide::Before,
        };
        vec![
            Action::SendMessage(QueuedMessage {
                text: name(),
                images: Vec::new(),
            }),
            Action::ManualExit,
            Action::ShellCommand {
                id: ShellId(name()),
                line: name(),
                command: name(),
                visible: true,
            },
            Action::CancelAgent,
            Action::CancelSubagent {
                tool_use_id: name(),
            },
            Action::StopTask(ToolCallId(name())),
            Action::Rewind(cursor),
            Action::AnswerAsk {
                ask: AskId(ASK.into()),
                answer: PermissionAnswer::AllowOnce,
            },
            Action::AnswerForm {
                ask: AskId(ASK.into()),
                answer: AskAnswer::Dismissed,
            },
            Action::OpenElsewhere {
                request: Box::new(request),
                draft: None,
            },
            Action::OpenSession {
                call: UiCallId(name()),
                session: SessionId(name()),
                focus: true,
            },
            Action::EditForPlugin {
                call: UiCallId(name()),
                path: CWD.into(),
                text: None,
            },
            Action::Flash(name()),
            Action::ListFiles {
                search: FileSearch {
                    cwd: CWD.into(),
                    query: name(),
                },
                reply: oneshot::channel().0,
            },
            Action::ChangeModel(name()),
            Action::RebuildModel,
            Action::RefreshProvider { slug: name() },
            Action::AssignTier(name(), tier),
            Action::UnassignTier(name(), tier),
            Action::Compact(None),
            Action::OpenUrl(name()),
            Action::EditInputInEditor,
            Action::Btw(name()),
            Action::PreparePack(PackCommand::parse("/packupdate", "", false).unwrap()),
            Action::RenewHost { trusts: true },
            Action::MoveThere(name()),
            Action::OpenTerminal {
                program: TerminalProgram::Shell,
                by_user: ByUser::in_a_test(),
            },
            Action::Suspend,
        ]
    }

    /// Without an own host the event loop does nothing but say so.
    #[test]
    fn whatever_acts_on_this_machine_is_refused() {
        let actions = one_of_each();
        let covered: HashSet<_> = actions.iter().map(ActionDiscriminants::from).collect();
        let missing = ActionDiscriminants::iter().filter(|it| !covered.contains(it));
        assert_eq!(missing.collect::<Vec<_>>(), [], "{NOT_COVERED}");
        for action in &actions {
            let mut there = There::open(view_with(config()));
            let is_refused = !there.app.meets(action.needs());
            let name = ActionDiscriminants::from(action);
            assert_eq!(is_refused, acts_here(action), "{name:?}");
            let said = if is_refused { NOT_HERE_MSG } else { "" };
            assert_eq!(there.flash(), said, "{name:?}");
        }
    }

    #[test]
    fn a_command_the_host_offers_goes_to_the_host() {
        let mut there = There::open(SessionView {
            commands: vec![CommandInfo {
                name: GREET.into(),
                ..CommandInfo::default()
            }],
            ..view_with(config())
        });
        let actions = there.run(&format!("/{GREET}"), "");
        assert!(matches!(&actions[..], [Action::SendMessage(_)]));
    }

    fn ago(time: Duration) -> Instant {
        Instant::now().checked_sub(time).unwrap()
    }

    #[test_case(There::here, "" ; "in_this_process")]
    #[test_case(There::open, &format!("{HOST}:") ; "on_another_host")]
    fn the_status_bar_has_the_branch_the_host_tells(open: fn(SessionView) -> There, ahead: &str) {
        let mut tab = open(view_with(config()));
        let shown = |branch: &str| format!(" {ahead}{SHOWN_FOLDER}:{branch} ");
        let screen = tab.screen();
        assert!(screen.contains(&shown(BRANCH)), "{screen}");

        tab.tell(SessionEvent::Location(on_branch(OTHER_BRANCH)));

        let screen = tab.screen();
        assert!(screen.contains(&shown(OTHER_BRANCH)), "{screen}");
    }

    #[test]
    fn the_status_bar_says_what_is_wrong_with_the_link() {
        let mut there = There::open(view_with(config()));
        let screen = there.screen();
        assert!(
            screen.contains(&format!("{HOST}:{SHOWN_FOLDER}")),
            "{screen}"
        );
        assert!(!screen.contains(&format!("{HOST} is")), "{screen}");

        let mut down = |why: Option<&str>, said: &str| {
            there.link.send_replace(LinkState::Down {
                since: ago(Duration::from_secs(150)),
                why: why.map(str::to_owned),
            });
            let screen = there.screen();
            assert!(screen.contains(said), "{screen}");
        };
        down(None, "box is out of reach for 2m");
        down(Some(REASON), "box is out of reach for 2m: No route to host");
        down(Some(SAID_BY_SSH), "reach for 2m: No route to host");

        there.link.send_replace(LinkState::Up);
        there.unanswered.note(Some(ago(Duration::from_secs(7))));
        let screen = there.screen();
        assert!(screen.contains("waiting for box for 7s"), "{screen}");
        there.unanswered.note(None);

        let gone = LinkState::Gone(refused(REASON));
        there.link.send_replace(gone);
        let screen = there.screen();
        assert!(
            screen.contains("box is gone. Enter: connect again"),
            "{screen}"
        );
        assert!(there.run("/new", "").is_empty());
        assert!(there.flash().contains("Enter"), "{}", there.flash());
        there.app.lose_session(REASON.into());
        assert!(there.run("/compact", "").is_empty());
        assert!(there.flash().contains("Enter"), "{}", there.flash());
    }

    /// It takes the plain terminal, so nothing of it happens by itself. What he typed stays.
    #[test_case("", ExitRequest::Redial(None) ; "with_nothing_typed")]
    #[test_case(PROMPT, ExitRequest::Redial(None) ; "with_a_prompt")]
    #[test_case(SHOWN_LINE, ExitRequest::Redial(None) ; "with_a_shell_line")]
    #[test_case("exit", ExitRequest::Success ; "a_quit_is_one")]
    fn enter_dials_a_host_that_is_gone(typed: &str, asked: ExitRequest) {
        let mut there = There::open(view_with(config()));
        let gone = LinkState::Gone(refused(REASON));
        there.link.send_replace(gone);
        there.app.input_box.set_input(typed);
        assert_eq!(there.app.exit_request, ExitRequest::None);

        let actions = there.app.update(Msg::Key(key(KeyCode::Enter)));

        assert!(matches!(&actions[..], [Action::ManualExit]));
        let is_kept = asked != ExitRequest::Success;
        assert_eq!(there.app.exit_request, asked);
        let boxed = there.app.input_box.buffer.value();
        assert_eq!(boxed, if is_kept { typed } else { "" });
    }

    #[test]
    fn a_reload_a_trust_and_a_cd_go_to_the_host() {
        let mut there = There::open(view_with(config()));
        let reload = there.run("/reload", "");
        assert!(matches!(&reload[..], [Action::RenewHost { trusts: false }]));
        let trust = there.run("/trust", "");
        assert!(matches!(&trust[..], [Action::RenewHost { trusts: true }]));
        let cd = there.run("/cd", "../lib");
        assert!(matches!(&cd[..], [Action::MoveThere(folder)] if folder == "../lib"));

        assert!(there.run("/reload!", "").is_empty());
        let said = there.flash();
        assert!(said.contains("maki serve stop"), "{said}");
        assert_eq!(there.app.exit_request, ExitRequest::None);
    }

    /// The host would cut the run, or do late what he asked for long ago.
    #[test_case(running_call(), LinkState::Up, &["/cd"] ; "at_work")]
    #[test_case(view_with(config()), LinkState::Down { since: Instant::now(), why: None }, &["/cd", "/reload", "/trust"] ; "out_of_reach")]
    fn no_host_is_let_go_of_at_a_bad_time(view: SessionView, link: LinkState, commands: &[&str]) {
        let mut there = There::open(view);
        there.link.send_replace(link);
        for command in commands {
            assert!(there.run(command, "").is_empty(), "{command}");
            assert!(!there.flash().is_empty(), "{command}");
        }
    }

    /// Only the user may say yes, and he may not have read what stands in his input.
    #[test]
    fn no_plugin_has_a_folder_trusted_there() {
        let mut there = There::open(view_with(config()));
        plugin_writes(&mut there.app, "/trust");
        assert!(there.app.update(Msg::Key(key(KeyCode::Enter))).is_empty());
        let reach = PluginReach::new(PluginPermissions::trusted());
        assert!(there.app.run_cmdline("/trust", 1, &reach).is_err());
    }

    fn asked_for(actions: &[Action]) -> Vec<TerminalProgram> {
        let asked = actions.iter().filter_map(|action| match action {
            Action::OpenTerminal { program, .. } => Some(program.clone()),
            _ => None,
        });
        asked.collect()
    }

    #[test_case("/terminal", TerminalProgram::Shell ; "a_shell")]
    #[test_case("/login", TerminalProgram::Login ; "a_login")]
    fn what_he_types_opens_a_terminal_there(line: &str, program: TerminalProgram) {
        let mut there = There::open(view_with(config()));
        assert_eq!(asked_for(&there.run(line, "")), [program]);

        let since = Instant::now();
        let away = LinkState::Down { since, why: None };
        there.link.send_replace(away);
        assert_eq!(asked_for(&there.run(line, "")), []);
        assert!(!there.flash().is_empty());
    }

    /// The bytes of the host would reach the real terminal, and the shell there has all rights
    /// of its user. So no grant is enough, whichever way a plugin takes.
    #[test_case("/terminal" ; "a_shell")]
    #[test_case("/login" ; "a_login")]
    fn no_plugin_opens_a_terminal(line: &str) {
        let reach = PluginReach::new(PluginPermissions::trusted());

        let mut there = There::open(view_with(config()));
        for depth in [0, 1] {
            let run = there.app.run_cmdline(line, depth, &reach);
            assert_eq!(asked_for(&run.unwrap_or_default()), []);
        }
    }

    /// He may not have read what stands in his input.
    #[test]
    fn no_plugin_has_him_open_a_terminal() {
        let mut there = There::open(view_with(config()));
        plugin_writes(&mut there.app, "/terminal");
        assert!(there.app.update(Msg::Key(key(KeyCode::Enter))).is_empty());
    }

    fn picture() -> ImageSource {
        ImageSource::new(ImageMediaType::Png, Arc::from(PROMPT))
    }

    /// Below the draft that the box gets or has by then.
    #[test_case(true ; "if_he_stays")]
    #[test_case(false ; "if_he_goes_on")]
    fn pictures_for_the_next_session_are_not_lost(stays: bool) {
        let view = SessionView {
            draft: DRAFT.into(),
            ..view_with(config())
        };
        let mut there = There::open(view.clone());
        there.app.awaits_next();
        there.app.input_box.set_input(PROMPT);
        there.app.input_box.attach_image(picture());

        if stays {
            there.app.no_next(REASON.into());
        } else {
            let typed = there.app.take_typed();
            there = There::open(view);
            drop(there.app.go_on_with(None, typed));
        }

        let boxed = there.app.input_box.swap_draft(Default::default());
        assert_eq!(boxed.text, format!("{DRAFT}\n{PROMPT}"));
        assert_eq!(boxed.images.len(), 1);
    }

    /// The way there was gone, and the session went on. The next tab finds it live.
    #[test]
    fn a_prompt_the_host_has_queued_is_not_in_the_box() {
        let mut before = There::open(view_with(config()));
        let item = QueueItemId(PROMPT.into());
        let queued = QueueItem {
            id: item.clone(),
            by: None,
            work: QueuedWork::Compact { instructions: None },
        };
        let mut next = There::open(SessionView {
            queue: vec![queued],
            ..view_with(config())
        });
        let unrun = [unrun(PROMPT), unrun(NEXT_PROMPT)].concat();

        next.app.go_on_from(before.app.input_left(unrun));

        assert_eq!(next.app.input_box.buffer.value().trim_end(), NEXT_PROMPT);
    }

    /// What ssh or the host says can be of any length.
    #[test]
    fn a_long_reason_leaves_room_for_the_rest_of_the_bar() {
        let mut there = There::open(view_with(config()));
        there.link.send_replace(LinkState::Down {
            since: Instant::now(),
            why: Some(REASON.repeat(20)),
        });
        let screen = there.screen();
        for shown in [HOST, REASON, "project", "secret-1"] {
            assert!(screen.contains(shown), "{shown}: {screen}");
        }
        there.run("/new", "");
        let flash = there.flash().to_owned();
        assert!(!flash.is_empty());
        let screen = there.screen();
        assert!(screen.contains(&flash), "{flash}: {screen}");
    }

    #[test]
    fn a_bad_key_says_where_to_log_in() {
        let mut there = There::open(running_call());
        there.app.lose_session(BAD_KEY.into());
        let screen = there.screen();
        assert!(screen.contains(&format!("{BAD_KEY} on {HOST}")), "{screen}");
    }

    /// The file is there, and a path to read here would be lost.
    #[test]
    fn a_pasted_path_of_the_host_stays_text() {
        let mut there = There::open(view_with(config()));
        there.app.update(Msg::Paste(HOSTS_IMAGE.into()));
        assert_eq!(there.app.input_box.buffer.value(), HOSTS_IMAGE);
    }

    /// Nobody reads what a tab posts then, so nothing may look sent.
    #[test_case(There::open ; "on_another_host")]
    #[test_case(There::here ; "in_this_process")]
    fn a_session_that_is_over_takes_nothing(open: fn(SessionView) -> There) {
        let mut there = open(running_call());
        there.app.lose_session(REASON.into());
        assert!(!there.app.is_working());
        assert!(there.app.link_trouble().is_some());
        assert!(there.screen().contains(REASON));
        for line in [PROMPT, "/compact", "/btw what"] {
            there.app.input_box.set_input(line);
            let _ = there.app.update(Msg::Key(key(KeyCode::Enter)));
            assert!(there.flash().contains("/new"), "{line}: {}", there.flash());
        }
        there.app.input_box.set_input(PROMPT);
        let _ = there.app.update(Msg::Key(key(KeyCode::Enter)));
        assert_eq!(there.app.input_box.buffer.value(), PROMPT);
        assert!(!there.app.is_working());
        let mut posts = there.posts().into_iter();
        assert!(posts.all(|post| matches!(post, Command::SetDraft { .. })));
        let opens = there.run("/new", "");
        assert!(matches!(&opens[..], [Action::OpenElsewhere { .. }]));
    }

    /// What he types goes along to the tab behind this one, and none of it is sent.
    #[test_case(There::open ; "on_another_host")]
    #[test_case(There::here ; "in_this_process")]
    fn a_tab_whose_host_ended_keeps_what_is_typed(open: fn(SessionView) -> There) {
        let mut there = open(running_call());
        there.app.awaits_reopen();
        assert!(!there.app.is_working());
        let why = there.app.link_trouble().unwrap();

        assert!(there.run("/new", "").is_empty());
        assert_eq!(there.flash(), why);
        there.app.input_box.set_input(PROMPT);
        assert!(there.app.update(Msg::Key(key(KeyCode::Enter))).is_empty());

        assert_eq!(there.flash(), why);
        assert_eq!(there.app.input_box.buffer.value(), PROMPT);
        let mut posts = there.posts().into_iter();
        assert!(posts.all(|post| matches!(post, Command::SetDraft { .. })));
    }

    fn unrun(text: &str) -> Vec<(QueueItemId, QueuedMessage)> {
        let message = QueuedMessage {
            text: text.into(),
            images: Vec::new(),
        };
        vec![(QueueItemId(text.into()), message)]
    }

    /// The box of the file first, then the prompt, then what stood in the box of the tab.
    #[test_case("half a", DRAFT, "half a thought" ; "a_draft_he_went_on_with")]
    #[test_case(DRAFT, DRAFT, DRAFT ; "a_draft_the_host_had")]
    #[test_case(DRAFT, "", DRAFT ; "a_draft_of_another_terminal")]
    #[test_case("run the build\n\n", "", "run the build\n\n" ; "a_queue")]
    #[test_case("run the build\n\n", DRAFT, "run the build\n\nhalf a thought" ; "a_queue_and_a_draft")]
    #[test_case("half a thought\n\nrun the build\n\n", DRAFT, "half a thought\n\nrun the build\n\n" ; "a_queue_behind_his_draft")]
    fn the_box_has_each_text_once(filed: &str, typed: &str, expected: &str) {
        let mut before = There::open(view_with(config()));
        before.app.input_box.set_input(typed);
        let mut next = There::open(SessionView {
            draft: filed.into(),
            ..view_with(config())
        });
        let waited = filed.contains(PROMPT).then(|| unrun(PROMPT));

        next.app
            .take_over(&mut before.app, waited.unwrap_or_default());

        assert_eq!(next.app.input_box.buffer.value(), expected);
    }

    /// The next host had what the tab knew of, or a draft that only another client saw.
    #[test_case(DRAFT, DRAFT, "half the thought", "half the thought" ; "one_he_changed")]
    #[test_case(DRAFT, DRAFT, "", "" ; "one_he_took_out")]
    #[test_case(DRAFT, "half a thought\n\nrun the build\n\n", "half the thought", "run the build\n\nhalf the thought" ; "one_ahead_of_a_queue")]
    #[test_case(DRAFT, "half a thought\n\nrun the build\n\n", "", "run the build\n\n" ; "one_he_took_out_ahead_of_a_queue")]
    #[test_case(DRAFT, "half a thought\n\nneither", LINE, "half a thought\n\nneither\n\nyes, and then" ; "one_another_client_went_on_with")]
    #[test_case("", TYPED, LINE, "neither\n\nyes, and then" ; "one_of_another_client")]
    fn a_draft_he_edited_since_does_not_come_back(
        told: &str,
        filed: &str,
        typed: &str,
        expected: &str,
    ) {
        let on = |draft: &str| {
            There::open(SessionView {
                draft: draft.into(),
                ..view_with(config())
            })
        };
        let mut before = on(told);
        before.app.input_box.set_input(typed);
        let mut next = on(filed);

        next.app.take_over(&mut before.app, Vec::new());

        assert_eq!(next.app.input_box.buffer.value(), expected);
    }

    /// A prompt that waits says the same, as his box was yet to be told empty.
    #[test]
    fn a_prompt_that_reads_like_the_draft_stays_in_the_box() {
        let input = PromptInput {
            text: PROMPT.into(),
            images: Vec::new(),
        };
        let work = QueuedWork::Prompt {
            input,
            mode: Mode::Build,
            workflow: false,
            command: None,
        };
        let queued = QueueItem {
            id: QueueItemId(PROMPT.into()),
            by: None,
            work,
        };
        let mut before = There::open(SessionView {
            draft: PROMPT.into(),
            queue: vec![queued],
            ..view_with(config())
        });
        before.app.input_box.set_input("");
        let filed = format!("{PROMPT}\n\n");
        let mut next = There::open(SessionView {
            draft: filed.clone(),
            ..view_with(config())
        });
        next.app.take_over(&mut before.app, Vec::new());
        assert_eq!(next.app.input_box.buffer.value(), filed);
    }

    /// Nothing else keeps it, neither the next tab nor the draft of the session.
    #[test_case(false ; "for_the_next_tab")]
    #[test_case(true ; "for_the_session")]
    fn what_he_typed_for_a_subagent_goes_into_the_box(is_left: bool) {
        let mut before = There::open(view_with(config()));
        before.app.input_box.set_input(DRAFT);
        let mut chat = Chat::new(Some(CALL), BASH.into(), UiConfig::default());
        chat.draft.text = LINE.into();
        chat.draft.images.push(picture());
        before.app.chats.push(chat);
        let both = format!("{DRAFT}\n\n{LINE}");

        if is_left {
            before.app.leave();
            let said = Command::SetDraft {
                text: both,
                writers: None,
            };
            assert!(before.posts().contains(&said));
            return;
        }
        let mut next = There::open(view_with(config()));
        next.app.go_on_from(before.app.input_left(Vec::new()));
        let boxed = next.app.input_box.swap_draft(Default::default());
        assert_eq!((boxed.text, boxed.images.len()), (both, 1));
    }

    /// The same words inside of another text are no prompt that waits.
    #[test]
    fn a_prompt_within_another_text_is_not_lost() {
        let mut before = There::open(view_with(config()));
        let mut next = There::open(SessionView {
            draft: format!("please {PROMPT}\n\n"),
            ..view_with(config())
        });
        next.app.take_over(&mut before.app, unrun(PROMPT));
        let boxed = next.app.input_box.buffer.value();
        assert_eq!(boxed, format!("please {PROMPT}\n\n{PROMPT}\n\n"));
    }

    /// The host has its message, though the tab never heard of its run.
    #[test]
    fn a_prompt_that_ran_unheard_is_not_in_the_box() {
        let mut before = There::open(view_with(config()));
        let mut view = view_with(config());
        view.root.transcript = said(&[PROMPT]);
        let item = QueueItemId(view.root.transcript[0].id.0.clone());
        let mut next = There::open(view);
        let message = unrun(PROMPT).remove(0).1;
        next.app.take_over(&mut before.app, vec![(item, message)]);
        assert!(next.app.input_box.is_empty());
    }

    /// A plugin may have sent it, and Enter would run it by now.
    #[test_case(SHOWN_LINE, true ; "a_shell_line")]
    #[test_case(PROMPT, false ; "a_message")]
    fn a_prompt_that_goes_into_the_box_says_who_may_have_written_it(text: &str, is_marked: bool) {
        let mut before = There::open(view_with(config()));
        let mut next = There::open(view_with(config()));
        next.app.take_over(&mut before.app, unrun(text));
        let buffer = &next.app.input_box.buffer;
        assert!(buffer.value().starts_with(text));
        assert_eq!(!buffer.writers().is_empty(), is_marked);
    }

    #[test]
    fn another_session_needs_the_host() {
        let mut there = There::open(view_with(config()));
        there.link.send_replace(LinkState::Down {
            since: Instant::now(),
            why: None,
        });
        assert!(there.run("/new", "").is_empty());
        assert!(there.flash().contains("offline"), "{}", there.flash());
    }

    fn type_text(app: &mut App, text: &str) -> Vec<Action> {
        let keys = text.chars().map(|typed| key(KeyCode::Char(typed)));
        keys.flat_map(|key| app.update(Msg::Key(key))).collect()
    }

    /// The host takes a while to open one, and what the user types by then is for that one.
    #[test_case(None, true, Some(LINE) ; "sent")]
    #[test_case(None, false, None ; "still_typing")]
    #[test_case(Some(DRAFT), false, None ; "below_the_draft_of_a_fork")]
    fn what_is_typed_behind_a_new_goes_to_the_next(
        draft: Option<&str>,
        enters: bool,
        sent: Option<&str>,
    ) {
        let mut there = There::open(view_with(config()));
        there.run("/new", "");
        there.app.awaits_next();
        assert!(type_text(&mut there.app, LINE).is_empty());
        assert_eq!(there.app.input_box.buffer.value(), LINE);
        if enters {
            let held = there.app.update(Msg::Key(key(KeyCode::Enter)));
            assert!(held.is_empty());
            assert_eq!(there.app.input_box.buffer.value(), LINE);
        }

        let mut next = There::open(view_with(config()));
        let typed = there.app.take_typed();
        let actions = next.app.go_on_with(draft.map(str::to_owned), typed);
        let messages: Vec<_> = actions
            .iter()
            .map(|action| match action {
                Action::SendMessage(message) => message.text.as_str(),
                _ => panic!("{SAYS_NOTHING}"),
            })
            .collect();
        assert_eq!(messages, sent.into_iter().collect::<Vec<_>>());
        let left = match (sent, draft) {
            (Some(_), _) => String::new(),
            (None, Some(draft)) => format!("{draft}\n{LINE}"),
            (None, None) => LINE.to_owned(),
        };
        assert_eq!(next.app.input_box.buffer.value(), left);
        assert_eq!(there.app.input_box.buffer.value(), "");
    }

    /// A session without a message is gone with its tab. What was typed for the next one goes
    /// below.
    #[test_case(&[], "half a thought\nyes, and then", "" ; "of_a_blank_session")]
    #[test_case(&[PROMPT], LINE, DRAFT ; "of_one_that_is_kept")]
    fn a_draft_outlives_its_tab(transcript: &[&str], next_has: &str, stays: &str) {
        let mut there = There::open(SessionView {
            draft: DRAFT.into(),
            root: maki_protocol::ThreadView {
                transcript: said(transcript),
                ..Default::default()
            },
            ..view_with(config())
        });
        there.app.awaits_next();
        type_text(&mut there.app, LINE);

        let mut typed = there.app.take_typed();
        there.app.hand_on_draft(&mut typed);
        let mut next = There::open(view_with(config()));
        assert!(next.app.go_on_with(None, typed).is_empty());

        assert_eq!(next.app.input_box.buffer.value(), next_has);
        assert_eq!(there.app.input_box.buffer.value(), stays);
    }

    /// A plugin may have sent the prompt, so a line that Enter runs asks for its rights.
    #[test_case(SHOWN_LINE, true ; "a_shell_line")]
    #[test_case(PROMPT, false ; "a_message")]
    fn a_prompt_a_fork_puts_back_says_who_may_have_written_it(prompt: &str, is_marked: bool) {
        let typed = There::open(view_with(config())).app.take_typed();
        let mut fork = There::open(view_with(config()));
        assert!(fork.app.go_on_with(Some(prompt.into()), typed).is_empty());
        let buffer = &fork.app.input_box.buffer;
        assert_eq!(buffer.value(), prompt);
        assert_eq!(!buffer.writers().is_empty(), is_marked);
    }

    #[test_case(KeyCode::Char('x') ; "typing_on")]
    #[test_case(KeyCode::Backspace ; "taking_it_back")]
    fn an_enter_the_user_typed_on_behind_sends_nothing(behind: KeyCode) {
        let mut there = There::open(view_with(config()));
        there.app.awaits_next();
        type_text(&mut there.app, LINE);
        there.app.update(Msg::Key(key(KeyCode::Enter)));
        there.app.update(Msg::Key(key(behind)));
        let mut next = There::open(view_with(config()));
        let typed = there.app.take_typed();
        assert!(next.app.go_on_with(None, typed).is_empty());
        assert!(next.app.input_box.buffer.value().starts_with(&LINE[..3]));
    }

    #[test]
    fn a_paste_behind_the_enter_stays_unsent_too() {
        let mut there = There::open(view_with(config()));
        there.app.awaits_next();
        type_text(&mut there.app, LINE);
        there.app.update(Msg::Key(key(KeyCode::Enter)));
        there.app.update(Msg::Paste(TYPED.into()));
        let mut next = There::open(view_with(config()));
        let typed = there.app.take_typed();
        assert!(next.app.go_on_with(None, typed).is_empty());
        let boxed = next.app.input_box.buffer.value();
        assert_eq!(boxed, format!("{LINE}{TYPED}"));
    }

    /// The box is for the session that is yet to come, and the plugin would send it here.
    #[test]
    fn no_plugin_sends_the_box_of_the_next_session() {
        let mut there = There::open(view_with(config()));
        there.app.awaits_next();
        type_text(&mut there.app, LINE);
        let snapshot = there.app.input_snapshot();
        let submit = InputSubmit {
            version: snapshot["version"].as_u64().unwrap(),
            session_id: snapshot["session_id"].as_str().unwrap().into(),
            caller: PluginReach::new(PluginPermissions::trusted()),
        };
        let area = Rect::new(0, 0, SCREEN.0, SCREEN.1);

        let sent = there.app.submit_input(submit, area).map(drop);

        assert_eq!(sent, Err(there.app.cannot_open().unwrap().to_owned()));
        assert_eq!(there.app.input_box.buffer.value(), LINE);
    }

    #[test]
    fn ctrl_c_takes_a_new_back() {
        let mut there = There::open(view_with(config()));
        there.app.awaits_next();
        type_text(&mut there.app, LINE);
        let quit = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(there.app.update(Msg::Key(quit)).is_empty());
        assert!(!there.app.is_awaiting_next());
        assert_eq!(there.app.input_box.buffer.value(), LINE);
        let actions = there.app.update(Msg::Key(key(KeyCode::Enter)));
        assert!(matches!(&actions[..], [Action::SendMessage(_)]));
    }

    fn question() -> Ask {
        let options = OPTIONS.map(|label| QuestionOption {
            label: label.into(),
            description: String::new(),
        });
        Ask::Question {
            questions: vec![Question {
                question: QUESTION.into(),
                header: String::new(),
                options: options.into(),
                multi_select: false,
            }],
            tool_call: None,
        }
    }

    fn ask() -> AskId {
        AskId(ASK.into())
    }

    fn another() -> SubscriptionId {
        SubscriptionId(ANOTHER.into())
    }

    /// It waited since before the tab opened. No login here would help, so the row
    /// names the machine to sign in on.
    #[test]
    fn a_lapsed_login_names_its_host() {
        let mut view = view_with(config());
        view.apply(&Sequenced {
            seq: maki_protocol::Seq(2),
            origin: None,
            by: None,
            event: SessionEvent::Ask {
                id: ask(),
                ask: Ask::Auth {
                    provider: HOSTS_MODEL.into(),
                },
            },
        });
        let mut there = There::open(view);
        assert_eq!(there.app.main_chat().last_message_text(), LOGIN_ON_HOST);
        assert!(there.app.awaiting_input());

        let actions = there.app.update(Msg::Key(key(KeyCode::Enter)));
        let [Action::AnswerForm { answer, .. }] = &actions[..] else {
            panic!("{SAYS_NOTHING}");
        };
        assert_eq!(*answer, AskAnswer::Auth);
        assert!(!there.app.awaiting_input());
    }

    /// As `maki -c` starts with one on a session whose login lapsed.
    #[test]
    fn a_prompt_behind_a_lapsed_login_goes_into_the_box() {
        let mut there = There::open(view_with(config()));
        there.raise(Ask::Auth {
            provider: HOSTS_MODEL.into(),
        });
        let actions = there.app.handle_submit(Submission {
            text: PROMPT.into(),
            images: Vec::new(),
        });
        assert!(matches!(&actions[..], [Action::AnswerForm { .. }]));
        assert_eq!(there.app.input_box.buffer.value(), PROMPT);
    }

    /// Put aside, a question leaves the keys to the chat and still waits.
    #[test]
    fn a_question_can_be_put_aside() {
        let mut there = There::open(view_with(config()));
        there.raise(question());
        assert!(there.screen().contains(QUESTION));
        let aside = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT);
        there.app.update(Msg::Key(aside));
        type_text(&mut there.app, LINE);
        let screen = there.screen();
        assert!(!screen.contains(QUESTION), "{screen}");
        assert!(screen.contains("Question waiting"), "{screen}");
        assert!(screen.contains(LINE), "{screen}");
        assert!(there.app.awaiting_input());

        there.app.update(Msg::Key(aside));
        assert!(there.screen().contains(QUESTION));
        let actions = there.app.update(Msg::Key(key(KeyCode::Enter)));
        let answers = vec![vec![OPTIONS[0].to_owned()]];
        let picked = AskAnswer::Question { answers };
        assert!(matches!(&actions[..], [Action::AnswerForm { answer, .. }] if *answer == picked));
    }

    /// Esc cuts the run, and the question of a task in the background still waits.
    #[test]
    fn an_esc_in_the_chat_keeps_a_question_put_aside() {
        let mut there = There::open(running_call());
        there.raise(question());
        let aside = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT);
        there.app.update(Msg::Key(aside));
        there.app.update(Msg::Key(key(KeyCode::Esc)));
        let actions = there.app.update(Msg::Key(key(KeyCode::Esc)));
        assert!(matches!(&actions[..], [Action::CancelAgent]));
        assert!(there.app.awaiting_input());
    }

    /// What he typed for it goes to the input.
    #[test_case(|there| there.hear_answer(another()) ; "answered_by_another_client")]
    #[test_case(There::fall_behind ; "gone_while_the_tab_was_away")]
    #[test_case(|there| there.app.awaits_reopen() ; "gone_with_its_host")]
    #[test_case(|there| there.app.lose_session(REASON.into()) ; "gone_with_the_session")]
    #[test_case(|there| there.app.leave() ; "left_by_the_tab")]
    fn an_answer_elsewhere_closes_the_form(settles: fn(&mut There)) {
        let mut there = There::open(view_with(config()));
        there.raise(question());
        for _ in OPTIONS {
            there.app.update(Msg::Key(key(KeyCode::Down)));
        }
        there.app.update(Msg::Key(key(KeyCode::Enter)));
        type_text(&mut there.app, TYPED);
        settles(&mut there);
        assert!(!there.app.awaiting_input());
        let screen = there.screen();
        assert!(!screen.contains(QUESTION), "{screen}");
        assert_eq!(there.app.input_box.buffer.value(), TYPED);
    }

    /// The answers of the tab come back under its subscription, and a plugin is no client.
    #[test_case(SubscriptionId(OWN.into()), "" ; "its_own")]
    #[test_case(SubscriptionId::plugins(), "" ; "of_a_plugin")]
    #[test_case(another(), ANSWERED_BY_ANOTHER ; "of_one_that_left_since")]
    fn only_the_answer_of_another_client_is_told(by: SubscriptionId, told: &str) {
        let mut there = There::open(view_with(config()));
        there.feed.subscribed(SubscriptionId(OWN.into()));
        there.raise(question());
        there.hear_answer(by);
        assert!(!there.app.awaiting_input());
        assert_eq!(there.flash(), told);
    }

    fn draws(click: Option<u32>, child: Option<SessionId>) -> Command {
        Command::DrawCall {
            call: ToolCallId(CALL.into()),
            child,
            click,
        }
    }

    /// The plugin that draws the row is on the host, which tells every client what the row
    /// shows from then on.
    #[test]
    fn a_click_unfolds_a_finished_call_on_a_remote_tab() {
        let drawn = |text: &str| SessionEvent::ToolBody {
            call: ToolCallId(CALL.into()),
            body: ToolBodyPatch::Replace {
                head: 0,
                lines: vec![SnapshotLine::plain(text.into())],
            },
        };
        let mut there = There::open(finished_call());
        there.screen();
        assert_eq!(there.posts(), [draws(None, None)]);

        there.tell(drawn(LINE));
        let screen = there.screen();
        let ahead = screen.split_once(LINE).expect(&screen).0;
        let row = (ahead.chars().count() / usize::from(SCREEN.0)) as u16;
        let button = MouseButton::Left;
        for kind in [MouseEventKind::Down(button), MouseEventKind::Up(button)] {
            there.app.update(Msg::Mouse(MouseEvent {
                kind,
                column: 5,
                row,
                modifiers: KeyModifiers::NONE,
            }));
        }
        assert_eq!(there.posts(), [draws(Some(1), None)]);

        there.tell(drawn(TYPED));
        let screen = there.screen();
        assert!(screen.contains(TYPED), "{screen}");
        assert!(there.posts().is_empty(), "{SAYS_NOTHING}");
    }

    /// The wheel and the thumb scroll the form, and not the chat behind it.
    #[test]
    fn the_mouse_scrolls_a_long_question() {
        let mut there = There::open(view_with(config()));
        let line = |nth| format!("option {nth}");
        let options = (0..80).map(|nth| QuestionOption {
            label: line(nth),
            description: String::new(),
        });
        let asked = Ask::Question {
            questions: vec![Question {
                question: QUESTION.into(),
                header: String::new(),
                options: options.collect(),
                multi_select: false,
            }],
            tool_call: None,
        };
        there.raise(asked);
        assert!(there.screen().contains(QUESTION));
        let (column, row) = (10, 30);
        there.app.update(Msg::Scroll {
            column,
            row,
            delta: -20,
        });
        let screen = there.screen();
        assert!(!screen.contains(QUESTION), "{screen}");

        let (x, y) = there.app.thumb_of_the_form().expect(NO_THUMB);
        let event = |kind, row| {
            Msg::Mouse(MouseEvent {
                kind,
                column: x,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        there
            .app
            .update(event(MouseEventKind::Down(MouseButton::Left), y));
        there
            .app
            .update(event(MouseEventKind::Drag(MouseButton::Left), 0));
        assert!(there.screen().contains(QUESTION));
    }
}
