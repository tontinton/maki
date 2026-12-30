//! A tab on a session of another host. All the app knows of it is what that host told,
//! so the read-only session every reader of [`SessionState::session`] sees is made from
//! the fold, and the host's settings lead.
//!
//! It has no file, no claim, no mailbox and no plugin here, and a folder, a plan or a
//! login of this machine is not the host's, however alike they are named. So whatever
//! would act on this machine is refused, see [`Reach`].
//!
//! [`SessionState::session`]: super::session_state::SessionState::session

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwapOption;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use maki_acp::LinkState;
use maki_agent::permissions::PermissionManager;
use maki_agent::tools::MAIN_TASK_ID;
use maki_agent::{McpConfigErrors, McpSnapshotReader};
use maki_config::project::ProjectConfig;
use maki_config::{PermissionsConfig, SessionDefaults, UiConfig};
use maki_lua::{
    BuiltinAction, EventHandle, HintReader, InputRulesReader, KeymapReader, LuaCommandReader,
};
use maki_protocol::{
    BackgroundMode, CommandInfo, CommittedMessage, ConfigChange, DraftWriters, ExcludedTools,
    Mode as SessionMode, OpenSession, PlanFile, Policy, ProjectAnswers as ToldAnswers,
    QuestionMode, Sequenced, SessionConfig, SessionEvent, SessionId, SessionTotals, SessionView,
    StartConfig,
};
use maki_providers::model::FastSupport;
use maki_providers::models_cache::ModelList;
use maki_providers::provider::ProviderStatus;
use maki_providers::{
    FactSources, Message, Model, ModelFamily, ModelPricing, ModelTier, ThinkingSupport, add_cost,
};
use maki_storage::StateDir;
use maki_storage::id::MakiId;
use maki_storage::input_history::{InputHistory, MAX_ENTRIES};
use maki_storage::sessions::StoredWriters;
use tokio::sync::watch;

use super::host_lists::{HostLists, provider_names};
use super::session::FORK_EMPTY_MSG;
use super::session_events::{counters, subsidised};
use super::{
    AUTH_EXPIRED_MSG, App, MAIN_CHAT, Msg, PlanState, QueuedMessage, Status,
    THINKING_UNSUPPORTED_MSG, session_has_content,
};
use crate::AppSession;
use crate::agent::{Resync, Unanswered};
use crate::chat::ChatEventResult;
use crate::components::command::{BUILTIN_COMMANDS, ParsedCommand};
use crate::components::input::{COMMAND_PREFIX, Draft};
use crate::components::keybindings::{Bind, key};
use crate::components::model_picker::ModelPickerAction;
use crate::components::permission_prompt::ProjectAnswers;
use crate::components::rewind_picker::RewindEntry;
#[cfg(test)]
use crate::components::scrollbar::ScrollOwner;
use crate::components::{Action, DisplayMessage, DisplayRole, Reach};
use crate::storage_writer::StorageWriter;

pub(crate) const NOT_HERE_MSG: &str = "not on a remote session yet";
/// These leave a session that is over behind.
const OPEN_ANOTHER: [&str; 2] = ["/new", "/fork"];
const OVER_MSG: &str = "this session is over, /new starts another";
const GONE_MSG: &str = "the host is gone for good, quit and start maki again";
const OFFLINE_MSG: &str = "offline, try again once the host is back";
const STILL_OPENING_MSG: &str = "the new session is still on its way";
const STAYED_MSG: &str = "stayed in this session";
pub(crate) const YOLO_NOT_TAKEN_MSG: &str =
    "--yolo did nothing, the session was already open. /yolo turns it on";
const THINKING: &str = "thinking";
const TASKS: &str = "tasks";
pub(crate) const NO_TASK_MSG: &str = "no task is running";
const THINKING_PREFIX: &str = "Thinking: ";
const SESSIONS: &str = "sessions";
/// The commands of the bundled plugins, by name and description. A worker tells of none,
/// as it has no window to draw. The tab does some itself and says so of the rest.
pub(crate) const PLUGIN_COMMANDS: [(&str, &str); 5] = [
    (THINKING, "Extended thinking: set an effort level"),
    (SESSIONS, "Browse and switch sessions"),
    ("rename", "Rename the current session"),
    (TASKS, "Go to the first running task"),
    ("memory", "View, edit, and delete memory files"),
];
/// Their keys, without those for `/thinking`, `/sessions` and `/tasks`.
const PLUGIN_KEYS: [Bind; 1] = [key::PLAN_TOGGLE];
const LEVELS_KEY: char = 't';
const LESS_KEY: char = ',';
const MORE_KEY: char = '.';
/// A link that went quiet reads as up until a probe of it failed, like after the machine
/// slept. No host in reach is this slow to take a command.
const UNANSWERED_AFTER: Duration = Duration::from_secs(3);
/// How ssh starts a line on a host it cannot reach. What is wrong comes last.
const SSH_PREFIX: &str = "ssh: ";
const REASON_SEPARATOR: &str = ": ";
/// A host that is not logged in to a provider says to run this.
const LOGIN_COMMAND: &str = "`maki auth login";
/// The part of `/context` that writes a model's window into a settings file.
const CONTEXT_OF_MODEL: &str = "model";
const SPEC_SEPARATOR: char = '/';

/// What of this machine a tab on another host runs with.
pub(crate) struct Client {
    pub(crate) storage: StateDir,
    pub(crate) storage_writer: Arc<StorageWriter>,
    pub(crate) ui_config: UiConfig,
    /// The host, as the status bar names it.
    pub(crate) host: Arc<str>,
    pub(crate) link: watch::Receiver<LinkState>,
}

/// What stands in for the stored session of a tab on another host.
pub(crate) struct Elsewhere {
    /// The settings the tab took over last, as the host has them.
    told: SessionConfig,
    /// What the app made of `told`. The two can differ, as for a level this build cannot
    /// read or a model its catalog knows less of. So only a setting that is no longer as
    /// in here was changed by the user, see [`App::session_config`].
    shown: SessionConfig,
    /// The fold moved on from the session made of it.
    is_stale: bool,
    /// The host's models, for the picker.
    models: Arc<ArcSwapOption<ModelList>>,
    host: Arc<str>,
    link: watch::Receiver<LinkState>,
    unanswered: Arc<Unanswered>,
    /// The tab hears no more of the session.
    is_over: bool,
    next: Option<Next>,
    pub(super) lists: HostLists,
}

/// The host opens the session this tab goes to, which takes a round trip at least. What
/// the user types until then is for that one.
#[derive(Default)]
struct Next {
    /// The last key was an Enter.
    submits: bool,
    /// What the box had before, which stays with the session it was typed for.
    left: Draft,
}

/// What a tab hands to the one that comes after it.
pub(crate) struct Typed {
    draft: Draft,
    submits: bool,
}

impl Elsewhere {
    /// What the tab says of its settings, which read as `now`. No default of this machine
    /// may look like a wish of the user, or the host would switch to it.
    pub(super) fn as_told(&self, now: SessionConfig) -> SessionConfig {
        fn pick<T: Clone + PartialEq>(now: T, shown: &T, told: &T) -> T {
            if now == *shown { told.clone() } else { now }
        }
        let Self { told, shown, .. } = self;
        SessionConfig {
            model: pick(now.model, &shown.model, &told.model),
            mode: pick(now.mode, &shown.mode, &told.mode),
            thinking: pick(now.thinking, &shown.thinking, &told.thinking),
            fast: pick(now.fast, &shown.fast, &told.fast),
            yolo: pick(now.yolo, &shown.yolo, &told.yolo),
            workflow: pick(now.workflow, &shown.workflow, &told.workflow),
            context_window: pick(
                now.context_window,
                &shown.context_window,
                &told.context_window,
            ),
        }
    }

    /// The user picked the level, also if that is the one shown for want of another. The
    /// app always shows one, so none is as it was.
    pub(super) fn picked_thinking(&mut self) {
        self.shown.thinking = None;
    }
}

/// As [`Action::reach`]. No wildcard, so a new one has to pick.
pub(super) fn reach(action: BuiltinAction) -> Reach {
    match action {
        // The host's plan is not on this disk.
        BuiltinAction::PlanToggle | BuiltinAction::PlanEditor => Reach::NotYet,
        BuiltinAction::FilePicker
        | BuiltinAction::ModelPicker
        | BuiltinAction::PopQueue
        | BuiltinAction::Background => Reach::Host,
        BuiltinAction::Search
        | BuiltinAction::Help
        | BuiltinAction::EditInput
        | BuiltinAction::PrevChat
        | BuiltinAction::NextChat
        | BuiltinAction::InputRaw
        | BuiltinAction::Undo
        | BuiltinAction::Redo
        | BuiltinAction::HistoryPrev
        | BuiltinAction::HistoryNext
        | BuiltinAction::Newline => Reach::Same,
    }
}

pub(crate) fn model_not_taken(asked: &str, runs_on: &str) -> String {
    format!(
        "--model {asked} did nothing, the session was already open on {runs_on}. /model switches it"
    )
}

/// Whole seconds up to a minute, then minutes, then hours.
fn for_how_long(time: Duration) -> String {
    match time.as_secs() {
        secs @ 0..60 => format!("{secs}s"),
        secs @ 60..3600 => format!("{}m", secs / 60),
        secs => format!("{}h", secs / 3600),
    }
}

/// Without the host, which the status bar names already.
fn reason(why: &str) -> &str {
    let of_ssh = why.strip_prefix(SSH_PREFIX);
    let last = of_ssh.and_then(|why| why.rsplit_once(REASON_SEPARATOR));
    last.map_or(why, |(_, last)| last)
}

/// Where the host puts a project answer, by its own word. Trusting its folder is not on
/// the wire, so the prompt must not suggest it.
pub(super) fn project_answers(told: &ToldAnswers) -> ProjectAnswers {
    match told {
        ToldAnswers::Saved => ProjectAnswers::Saved,
        ToldAnswers::SessionUntilTrusted | ToldAnswers::SessionOnly => ProjectAnswers::SessionOnly,
    }
}

/// What a tab opens a session of another host with. A result starts a run by itself, as in
/// a tab of this machine, also once everybody left.
pub fn policy() -> Policy {
    Policy {
        background: BackgroundMode::Wake,
        questions: QuestionMode::Ask,
        tools: ExcludedTools::default(),
    }
}

/// To open a session on the settings another one has, or had before its host restarted.
pub(crate) fn start_config(told: SessionConfig) -> StartConfig {
    StartConfig {
        model: Some(told.model),
        mode: Some(told.mode),
        thinking: told.thinking,
        fast: Some(told.fast),
        yolo: Some(told.yolo),
    }
}

/// A model no catalog of this machine has. What it can do only the host knows, so nothing
/// is ruled out, and a window of zero reads as unknown.
pub(crate) fn unknown_model(spec: &str) -> Model {
    let (provider, id) = spec.split_once(SPEC_SEPARATOR).unwrap_or(("", spec));
    Model {
        id: id.to_owned(),
        provider: Arc::from(provider),
        tier: ModelTier::Medium,
        family: ModelFamily::Generic,
        supports_tool_examples_override: None,
        thinking_override: Some(ThinkingSupport::Yes),
        supports_vision_override: Some(true),
        supports_fast_override: Some(FastSupport::Supported),
        pricing: ModelPricing::ZERO,
        subsidised_by: None,
        discovered_free: false,
        max_output_tokens: None,
        turn_output_tokens: None,
        context_window: 0,
        thinking_fields: None,
        sources: FactSources::default(),
    }
}

/// The host's list, which is whole: a provider that is not in there serves nothing.
fn model_list(view: &SessionView) -> ModelList {
    let specs = view.models.iter().map(|model| model.spec.clone());
    let specs: Vec<String> = specs.collect();
    let slugs = specs
        .iter()
        .filter_map(|spec| spec.split_once(SPEC_SEPARATOR));
    ModelList {
        providers: slugs
            .map(|(slug, _)| (slug.to_owned(), ProviderStatus::Live))
            .collect(),
        specs,
        loading: false,
    }
}

/// Under the name the host cuts by.
fn message_of(told: &CommittedMessage) -> Message {
    Message {
        message_id: Some(told.id.0.clone()),
        ..told.message.clone()
    }
}

impl App {
    /// A tab on `session` of another host, which runs it in `cwd`. Blank until
    /// [`Self::show_told`].
    pub(crate) fn elsewhere(
        session: MakiId,
        cwd: &Path,
        client: Client,
        unanswered: Arc<Unanswered>,
    ) -> Self {
        let Client {
            storage,
            storage_writer,
            ui_config,
            host,
            link,
        } = client;
        let mut blank = AppSession::new("", &cwd.to_string_lossy());
        blank.id = session;
        // Or a switch of the model would move the level by the settings of this machine.
        blank.meta.thinking_explicit = true;
        let permissions = PermissionManager::new(
            PermissionsConfig::default(),
            PathBuf::new(),
            ProjectConfig::discover(Path::new("")),
            Arc::default(),
        );
        let models = Arc::new(ArcSwapOption::empty());
        let mut app = Self::new(
            &unknown_model(""),
            blank,
            storage,
            Arc::clone(&models),
            Arc::default(),
            McpSnapshotReader::empty(),
            McpConfigErrors::new(PathBuf::new()),
            LuaCommandReader::empty(),
            KeymapReader::empty(),
            HintReader::empty(),
            InputRulesReader::empty(),
            storage_writer,
            ui_config,
            SessionDefaults::default(),
            MAX_ENTRIES,
            Arc::new(permissions),
            Arc::from([]),
            EventHandle::detached(),
        );
        // Those of the folder the process runs in, which has nothing to do with this one.
        app.input_box.set_history(InputHistory::default());
        app.permission_prompt.name_host(&host);
        app.main_chat().show_tips_for_another_host();
        let config = app.session_config();
        app.elsewhere = Some(Elsewhere {
            told: config.clone(),
            shown: config,
            is_stale: false,
            models,
            host,
            link,
            unanswered,
            is_over: false,
            next: None,
            lists: HostLists::default(),
        });
        app.show_hosts_folder();
        #[cfg(test)]
        {
            app.alone.is_hosted = true;
        }
        app
    }

    /// Draws the session as its host told it when the tab opened. The host's settings
    /// come first, so the tab has nothing to say about them. The draft is the user's own
    /// from before.
    pub(crate) fn show_told(&mut self, view: SessionView) {
        if let Some(PlanFile { path, shown, .. }) = view.plan_file.clone() {
            self.state.plan = match shown {
                true => PlanState::Ready {
                    path,
                    revision: None,
                },
                false => PlanState::Drafting(path),
            };
        }
        if let Some(config) = &view.config {
            self.adopt_config(config);
        }
        let writers = view.draft_writers.as_ref().map(|writers| match writers {
            DraftWriters::Agent => StoredWriters::Agent,
            DraftWriters::Unvouched => StoredWriters::Unknown,
        });
        let draft = view.draft.clone();
        self.resync(Resync {
            view: Box::new(view),
            run: None,
            attached: false,
            missed_end: false,
            rewind_taken: None,
        });
        if !draft.is_empty() {
            self.restore_input(&draft, writers);
        }
    }

    /// The host has `told`, and what the app shows for it is no wish of the user.
    pub(super) fn takes_as_told(&mut self, told: SessionConfig) {
        let shown = self.shown_config();
        if let Some(elsewhere) = &mut self.elsewhere {
            elsewhere.told = told;
            elsewhere.shown = shown;
        }
    }

    /// What `told` means for the session made of the fold. A message goes in at once, as
    /// making all of it anew copies every other one.
    pub(super) fn note_told(&mut self, told: &Sequenced) {
        let Some(elsewhere) = &mut self.elsewhere else {
            return;
        };
        let origin = told.origin.as_ref();
        let task = origin.map_or(MAIN_TASK_ID, |it| it.parent_tool_call.0.as_str());
        elsewhere.lists.todos.follow(task, &told.event);
        match &told.event {
            _ if told.origin.is_some() => {}
            SessionEvent::MessageCommitted(committed) if !elsewhere.is_stale => {
                let session = Arc::make_mut(&mut self.state.session);
                session.push_message(message_of(committed));
                if self.view.title.is_none() {
                    session.update_title_if_default(None);
                }
            }
            SessionEvent::MessageCommitted(_)
            | SessionEvent::HistoryReset { .. }
            | SessionEvent::Title { .. }
            | SessionEvent::Cwd { .. }
            | SessionEvent::Config { .. }
            | SessionEvent::Commands { .. }
            | SessionEvent::Models { .. } => elsewhere.is_stale = true,
            _ => {}
        }
    }

    /// The fold came anew, see [`Self::resync`].
    pub(super) fn note_resync(&mut self) {
        if let Some(elsewhere) = &mut self.elsewhere {
            elsewhere.is_stale = true;
            elsewhere.lists.todos.resync(&self.view);
        }
    }

    /// The session as the fold has it by now. What of it the host does not tell stays
    /// blank: the outputs of earlier processes, the spend by model, the frame.
    pub(super) fn retell(&mut self) {
        let Some(elsewhere) = self.elsewhere.as_mut().filter(|it| it.is_stale) else {
            return;
        };
        elsewhere.is_stale = false;
        let view = &self.view;
        let names = provider_names(&view.models);
        self.model_picker.name_providers(names);
        if elsewhere
            .models
            .load()
            .as_ref()
            .is_none_or(|list| !list.specs.iter().eq(view.models.iter().map(|it| &it.spec)))
        {
            elsewhere.models.store(Some(Arc::new(model_list(view))));
        }
        let offered = self.offered_commands();
        self.command_palette.offer(&offered, &self.input_box.buffer);
        let messages = view.root.transcript.iter().map(message_of);
        let session = Arc::make_mut(&mut self.state.session);
        session.replace_messages(messages.collect());
        match &view.title {
            Some(title) => session.set_title(title.clone()),
            // The host tells none it takes from the first prompt.
            None => session.update_title_if_default(None),
        }
        if let Some(config) = &view.config {
            session.set_model(config.model.clone());
        }
        if let Some(cwd) = &view.cwd {
            session.set_cwd(cwd.to_string_lossy().into_owned());
            self.show_hosts_folder();
        }
    }

    fn show_hosts_folder(&mut self) {
        if let Some(Elsewhere { host, .. }) = &self.elsewhere {
            let folder = &self.state.session.cwd;
            self.status_bar.show_folder(format!("{host}:{folder}"));
        }
    }

    /// What is wrong with the way to the host, for the status bar. `None` if nothing is.
    pub(crate) fn link_trouble(&self) -> Option<String> {
        let Elsewhere {
            host,
            link,
            unanswered,
            is_over,
            ..
        } = self.elsewhere.as_ref()?;
        match &*link.borrow() {
            LinkState::Gone(_) => Some(format!("{host} is gone for good")),
            _ if *is_over => Some(OVER_MSG.to_owned()),
            LinkState::Down { since, why } => {
                let away = for_how_long(since.elapsed());
                let why = why.as_ref().map(|why| format!(": {}", reason(why)));
                let why = why.unwrap_or_default();
                Some(format!("{host} is out of reach for {away}{why}"))
            }
            LinkState::Up => {
                let waits = unanswered.for_how_long()?;
                (waits >= UNANSWERED_AFTER)
                    .then(|| format!("waiting for {host} for {}", for_how_long(waits)))
            }
        }
    }

    /// The tab hears no more of the session, for `why`.
    pub(crate) fn lose_session(&mut self, why: String) {
        if let Some(elsewhere) = &mut self.elsewhere {
            elsewhere.is_over = true;
            self.end_main_turn(ChatEventResult::Error(why), false);
            // The bar says it for good, and needs the room to answer the user.
            self.status = Status::Idle;
        }
    }

    /// The host never got a prompt. In the chat, as a flash is gone too soon.
    pub(crate) fn show_lost(&mut self, note: &str) {
        let row = DisplayMessage::new(DisplayRole::Error, note.to_owned());
        self.main_chat().push(row);
    }

    /// The user passed `--yolo`, and a host goes on with a session that is open as it is.
    /// Unsaid, he would believe that nothing asks him.
    pub(crate) fn check_yolo_taken(&mut self) {
        if !self.permissions.is_yolo() {
            self.say_not_taken(YOLO_NOT_TAKEN_MSG.into());
        }
    }

    /// The same for `--model`. Whoever else is on the session chose the model it runs on, and
    /// a switch reads the whole transcript again at full price, so it takes a `/model`.
    pub(crate) fn check_model_taken(&mut self, asked: &str) {
        if let Some(config) = &self.view.config
            && config.model != asked
        {
            let told = model_not_taken(asked, &config.model);
            self.say_not_taken(told);
        }
    }

    fn say_not_taken(&mut self, told: String) {
        let row = DisplayMessage::new(DisplayRole::Notice, told);
        self.main_chat().push(row);
    }

    /// Nobody is there to do what the user asked for.
    pub(crate) fn refuse_as_over(&mut self) {
        // One he was still waiting to hear of included.
        self.rewind_skipped(self.why_over().into());
    }

    /// Why the session takes nothing any more.
    pub(super) fn why_over(&self) -> &'static str {
        let link = self.elsewhere.as_ref().map(|it| it.link.borrow());
        match link.as_deref() {
            Some(LinkState::Gone(_)) => GONE_MSG,
            _ => OVER_MSG,
        }
    }

    /// The row of a run that waits on a login, with where to renew it.
    pub(super) fn login_expired(&self) -> String {
        let Some(Elsewhere { host, .. }) = &self.elsewhere else {
            return AUTH_EXPIRED_MSG.to_owned();
        };
        format!("Token expired. Run `maki auth login` on {host}, then press Enter to retry.")
    }

    /// `message`, and the machine to log in on if it asks for that.
    pub(super) fn name_login_host(&self, message: String) -> String {
        match &self.elsewhere {
            Some(Elsewhere { host, .. }) if message.contains(LOGIN_COMMAND) => {
                format!("{message} on {host}")
            }
            _ => message,
        }
    }

    pub(crate) fn is_over(&self) -> bool {
        self.elsewhere.as_ref().is_some_and(|it| it.is_over)
    }

    /// Why the host cannot open another session now.
    pub(super) fn cannot_open(&self) -> Option<&'static str> {
        match self.is_awaiting_next() {
            true => Some(STILL_OPENING_MSG),
            false => self.out_of_reach(),
        }
    }

    pub(super) fn out_of_reach(&self) -> Option<&'static str> {
        let elsewhere = self.elsewhere.as_ref()?;
        match &*elsewhere.link.borrow() {
            LinkState::Up => None,
            LinkState::Down { .. } => Some(OFFLINE_MSG),
            LinkState::Gone(_) => Some(GONE_MSG),
        }
    }

    /// From here on what the user types is for the session the host opens.
    pub(crate) fn awaits_next(&mut self) {
        if let Some(elsewhere) = &mut self.elsewhere {
            elsewhere.next = Some(Next {
                submits: false,
                left: self.input_box.swap_draft(Draft::default()),
            });
        }
    }

    /// The user stays in this session. The box has its draft again, and below that what he
    /// typed for the next one.
    pub(crate) fn stay(&mut self) {
        let next = self.elsewhere.as_mut().and_then(|it| it.next.take());
        let Some(Next { left, .. }) = next else {
            return;
        };
        if left.text.is_empty() && left.images.is_empty() {
            return;
        }
        let typed = self.input_box.swap_draft(left);
        if !typed.text.is_empty() {
            self.keep_draft(&typed.text);
        }
    }

    pub(crate) fn is_awaiting_next(&self) -> bool {
        self.elsewhere.as_ref().is_some_and(|it| it.next.is_some())
    }

    /// The host opened none. What was typed for it stays where it is, unsent.
    pub(crate) fn no_next(&mut self, why: String) {
        self.stay();
        self.flash(why);
    }

    /// The tab of the next session is here, and gets what was typed for it.
    pub(crate) fn take_typed(&mut self) -> Typed {
        let next = self.elsewhere.as_mut().and_then(|it| it.next.take());
        let Next { submits, left } = next.unwrap_or_default();
        Typed {
            draft: self.input_box.swap_draft(left),
            submits,
        }
    }

    /// Goes on with what the user `typed` in the tab before, below the `draft` the session
    /// starts with, or the one the host kept of it. That one he may have forgotten, so
    /// nothing is sent along with it.
    pub(crate) fn go_on_with(&mut self, draft: Option<String>, typed: Typed) -> Vec<Action> {
        let Typed {
            draft: typed,
            submits,
        } = typed;
        let submits = submits && (draft.is_some() || self.input_box.is_empty());
        if let Some(draft) = draft {
            self.input_box.set_input(&draft);
        }
        if self.input_box.is_empty() {
            drop(self.input_box.swap_draft(typed));
        } else if !typed.text.is_empty() {
            self.keep_draft(&typed.text);
        }
        self.input_box.buffer.move_to_end();
        match submits {
            true => self.update(Msg::Key(KeyCode::Enter.into())),
            false => vec![],
        }
    }

    /// Keeps `key` from the session the user is about to leave. Only what sends has to
    /// wait, so typing shows at once.
    pub(super) fn holds_for_next(&mut self, key: KeyEvent) -> bool {
        let Some(elsewhere) = &mut self.elsewhere else {
            return false;
        };
        let Some(next) = &mut elsewhere.next else {
            return false;
        };
        if key::QUIT.matches(key) {
            self.no_next(STAYED_MSG.into());
            return true;
        }
        // Whatever comes behind the Enter was not meant to go with it.
        next.submits = key.code == KeyCode::Enter && key.modifiers.is_empty();
        next.submits
    }

    /// The keys of the bundled plugins, whose windows a tab on another host lacks.
    pub(super) fn plugin_key(&mut self, key: KeyEvent) -> Option<Vec<Action>> {
        self.elsewhere.as_ref()?;
        if key::SESSIONS.matches(key) {
            return Some(self.open_sessions());
        }
        if self.starts_mention(key) || (key::PLAN_TOGGLE.matches(key) && self.toggle_todos()) {
            return Some(vec![]);
        }
        if key::TASKS.matches(key) {
            self.go_to_next_task();
            return Some(vec![]);
        }
        if PLUGIN_KEYS.iter().any(|bind| bind.matches(key)) {
            self.flash(NOT_HERE_MSG.into());
            return Some(vec![]);
        }
        match (key.code, key.modifiers) {
            (KeyCode::Char(LEVELS_KEY), KeyModifiers::ALT) => self.pick_level(""),
            (KeyCode::Char(LESS_KEY), KeyModifiers::ALT) => self.step_level(false),
            (KeyCode::Char(MORE_KEY), KeyModifiers::ALT) => self.step_level(true),
            _ => return None,
        }
        Some(vec![])
    }

    /// `/tasks` without the list of its plugin: the tab of the next task that runs, and
    /// behind the last one the main chat, where every command starts. Esc is no way back,
    /// as it stops the task.
    fn go_to_next_task(&mut self) {
        let mut behind = self.chats.iter().enumerate().skip(self.active_chat + 1);
        let next = behind.find(|(_, chat)| !chat.is_finished());
        let next = next.map_or(MAIN_CHAT, |(idx, _)| idx);
        if next == self.active_chat {
            self.flash(NO_TASK_MSG.into());
        }
        self.set_active_chat(next);
    }

    /// `/thinking`, which the `thinking` plugin draws a window for on this machine.
    fn pick_level(&mut self, level: &str) {
        let shown = match level {
            "" => {
                let options = self.state.model.thinking_options();
                let names: Vec<_> = options.iter().map(|option| option.name).collect();
                let now = self.state.thinking.shown(&self.state.model);
                match names.is_empty() {
                    true => THINKING_UNSUPPORTED_MSG.to_owned(),
                    false => format!(
                        "{THINKING_PREFIX}{now}. /{THINKING} takes {}",
                        names.join(", ")
                    ),
                }
            }
            level => match self.set_thinking(level) {
                Ok(level) => {
                    let shown = level.shown(&self.state.model);
                    format!("{THINKING_PREFIX}{shown}")
                }
                Err(refusal) => refusal,
            },
        };
        self.flash(shown);
    }

    fn step_level(&mut self, up: bool) {
        let options = self.state.model.thinking_options();
        let now = self.state.thinking.shown(&self.state.model).to_string();
        let at = options.iter().position(|option| option.name == now);
        let next = at.and_then(|at| match up {
            true => at.checked_add(1),
            false => at.checked_sub(1),
        });
        let next = next.and_then(|at| options.get(at));
        // At either end it says where the session is.
        self.pick_level(next.map_or(&now, |option| option.name));
    }

    /// Whether `name`, without its slash, is a command of a plugin the host says nothing of.
    fn is_of_a_plugin(&self, name: &str) -> bool {
        PLUGIN_COMMANDS.iter().any(|(plugins, _)| *plugins == name)
            && self.view.commands.iter().all(|told| told.name != name)
    }

    /// The host's commands, and those of [`PLUGIN_COMMANDS`] it leaves out.
    fn offered_commands(&self) -> Vec<CommandInfo> {
        let missing = PLUGIN_COMMANDS
            .iter()
            .filter(|(name, _)| self.is_of_a_plugin(name))
            .map(|(name, description)| CommandInfo {
                name: (*name).to_owned(),
                description: (*description).to_owned(),
                // Says that it takes any, so the line never goes to the model.
                hint: Some(String::new()),
            });
        self.view.commands.iter().cloned().chain(missing).collect()
    }

    /// The host counts what subagents spend only with the next turn of the session itself,
    /// so the tab adds a `turn` of theirs until then.
    pub(super) fn show_child_spend(&mut self, turn: &SessionTotals) {
        if self.elsewhere.is_none() {
            return self.show_spend();
        }
        self.state.token_usage += counters(turn);
        add_cost(&mut self.state.cost, turn.cost);
        add_cost(&mut self.state.subsidised_list_cost, subsidised(turn));
    }

    /// The window the host measures against, which goes by its catalog and its settings.
    pub(super) fn take_told_window(&mut self) {
        if self.elsewhere.is_some()
            && let Some(context) = &self.view.context
        {
            self.state.take_window(context.window);
        }
    }

    /// The user picks a model of the host, which says itself what level goes with it.
    fn pick_told_model(&mut self, spec: String) {
        let told = SessionConfig {
            model: spec.clone(),
            ..self.session_config()
        };
        let known = Model::from_spec(&told.model);
        let model = known.unwrap_or_else(|_| unknown_model(&told.model));
        self.state.update_model(&model);
        self.takes_as_told(told);
        self.tell_pick(ConfigChange::Model { model: spec });
    }

    /// Tiers and logins are the host's own. Which providers are folded stays with the
    /// tab, or its host's would replace those of this machine.
    pub(super) fn pick_elsewhere(&mut self, action: ModelPickerAction) -> Vec<Action> {
        match action {
            ModelPickerAction::Select(spec) => self.pick_told_model(spec),
            ModelPickerAction::AssignTier(..)
            | ModelPickerAction::UnassignTier(..)
            | ModelPickerAction::Login(_) => self.flash(NOT_HERE_MSG.into()),
            ModelPickerAction::Consumed | ModelPickerAction::Folded | ModelPickerAction::Close => {}
        }
        vec![]
    }

    /// What a command does on a tab of another host. `None` for one that does the same on
    /// any tab.
    pub(super) fn execute_elsewhere(&mut self, cmd: &ParsedCommand) -> Option<Vec<Action>> {
        self.elsewhere.as_ref()?;
        let name = cmd.name.trim_start_matches(COMMAND_PREFIX);
        if self.is_of_a_plugin(name) {
            match name {
                THINKING => self.pick_level(&cmd.args),
                TASKS => self.go_to_next_task(),
                SESSIONS => return Some(self.open_sessions()),
                _ => self.flash(NOT_HERE_MSG.into()),
            }
            return Some(vec![]);
        }
        // The host expands it, as it does what any other client typed.
        let is_offered = self.command_palette.is_offered(&cmd.name);
        if is_offered && self.is_over() {
            self.flash(self.why_over().into());
            return Some(vec![]);
        }
        if is_offered {
            return Some(self.submit_or_queue(QueuedMessage {
                text: cmd.line(),
                images: Vec::new(),
            }));
        }
        let mut builtins = BUILTIN_COMMANDS.iter();
        let builtin = builtins.find(|builtin| builtin.name == cmd.name);
        let reach = builtin.map_or(Reach::NotYet, |builtin| builtin.reach);
        let names_model = cmd.args.split_whitespace().next() == Some(CONTEXT_OF_MODEL);
        match cmd.name.as_str() {
            _ if reach == Reach::NotYet => {
                self.flash(NOT_HERE_MSG.into());
                Some(vec![])
            }
            name if self.is_over() && reach == Reach::Host && !OPEN_ANOTHER.contains(&name) => {
                self.flash(self.why_over().into());
                Some(vec![])
            }
            "/context" if names_model => {
                self.flash(NOT_HERE_MSG.into());
                Some(vec![])
            }
            "/context" => {
                let _ = self.cmd_context(&cmd.args);
                let model = self.state.catalog_model().clone();
                self.state.update_model(&model);
                Some(vec![])
            }
            "/new" => Some(self.new_elsewhere()),
            "/fork" => Some(self.fork_elsewhere(None)),
            _ => None,
        }
    }

    pub(super) fn new_elsewhere(&mut self) -> Vec<Action> {
        if let Some(why) = self.cannot_open() {
            self.flash(why.into());
            return vec![];
        }
        vec![self.open_elsewhere(|cwd, config| OpenSession::New {
            id: None,
            cwd,
            policy: policy(),
            config,
            mcp_servers: Vec::new(),
        })]
    }

    /// The copy stops right before the prompt of `entry` and has it as its draft.
    pub(super) fn fork_elsewhere(&mut self, entry: Option<RewindEntry>) -> Vec<Action> {
        if let Some(why) = self.cannot_open() {
            self.flash(why.into());
            return vec![];
        }
        self.refresh();
        let at = entry
            .as_ref()
            .and_then(|entry| self.cursor_before(entry.turn_index));
        // Another client may have cut the prompt while the picker was open, and a fork
        // without a cursor is one of all there is.
        let is_empty = entry
            .as_ref()
            .is_some_and(|entry| entry.turn_index == 0 || at.is_none());
        if is_empty || !session_has_content(&self.state.session) {
            self.flash(FORK_EMPTY_MSG.into());
            return vec![];
        }
        let source = SessionId(self.state.session.id.to_string());
        let mut action = self.open_elsewhere(|_, config| OpenSession::Fork {
            source,
            id: None,
            cwd: None,
            at,
            policy: policy(),
            config,
            mcp_servers: Vec::new(),
        });
        if let Action::OpenElsewhere { draft, .. } = &mut action {
            *draft = entry.map(|entry| entry.prompt_text);
        }
        vec![action]
    }

    /// Another session of the same host, on the settings of this one. This one goes on.
    fn open_elsewhere(&self, request: impl FnOnce(PathBuf, StartConfig) -> OpenSession) -> Action {
        let mut config = start_config(self.session_config());
        if let Some(SessionMode::Plan { path }) = &mut config.mode {
            // It gets a file of its own.
            *path = None;
        }
        Action::OpenElsewhere {
            request: Box::new(request(self.state.session.cwd.clone().into(), config)),
            draft: None,
        }
    }
}

#[cfg(test)]
impl App {
    pub(crate) fn thumb_of_the_form(&self) -> Option<(u16, u16)> {
        let mut targets = self.scroll_targets.iter();
        let form = targets.find(|target| target.owner == ScrollOwner::Form)?;
        let mut rows = form.area.rows().map(|row| row.y);
        Some((form.area.x, rows.find(|row| form.holds_thumb(*row))?))
    }
}
