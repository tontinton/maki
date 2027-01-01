//! The host of a tab: which one it is, the way there, and what only one in this process allows.
//!
//! Without an [`OwnHost`] a tab has no file, no plugin and no login here. A folder or a login of
//! this machine is not the host's then, however alike they are named, so whatever would act on
//! this machine is refused, see [`App::meets`].
//!
//! The way to a host in this process is always up, so nothing is said of it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use maki_agent::AgentConfig;
use maki_agent::permissions::PermissionManager;
use maki_config::project::{ProjectConfig, TrustState};
use maki_config::{ModelPolicy, PermissionsConfig, UiConfig};
use maki_lua::{EventHandle, InputRulesReader, KeymapReader, LuaCommandReader};
use maki_protocol::{HostLink, LinkState, SameProcess, SessionView};
use maki_storage::StateDir;
use maki_storage::id::MakiId;
use maki_storage::input_history::InputHistory;
use maki_storage::paths::project_root;
use tokio::sync::watch;

use super::mode::unknown_model;
use super::{AUTH_EXPIRED_MSG, App, Sending, Status};
use crate::AppSession;
use crate::agent::{Resync, Unanswered};
use crate::chat::ChatEventResult;
use crate::components::command::ParsedCommand;
use crate::components::model_picker::PickerMemory;
use crate::components::{Action, DisplayMessage, DisplayRole, Needs};
use crate::storage_writer::StorageWriter;

pub(crate) const NOT_HERE_MSG: &str = "not on a remote session yet";
const OVER_MSG: &str = "this session is over, /new starts another";
const REOPENING_MSG: &str = "the host ended, opening the session again";
const GONE_MSG: &str = "the way to the host is gone, press Enter to connect again";
const CONNECT_AGAIN: &str = "Enter: connect again";
const NO_FORCE_MSG: &str =
    "others may work on that host. `maki serve stop` there ends it whatever it does";
const CD_BUSY_MSG: &str = "the session still works, so it cannot go to another folder yet";
const OFFLINE_MSG: &str = "offline, try again once the host is back";
/// A link that went quiet reads as up until a probe of it failed, like after the machine
/// slept. No host in reach is this slow to take a command.
const UNANSWERED_AFTER: Duration = Duration::from_secs(3);
/// How ssh starts a line on a host it cannot reach. What is wrong comes last.
const SSH_PREFIX: &str = "ssh: ";
const REASON_SEPARATOR: &str = ": ";
/// A host that is not logged in to a provider says to run this.
const LOGIN_COMMAND: &str = "`maki auth login";
pub(crate) const YOLO_NOT_TAKEN_MSG: &str =
    "--yolo did nothing, the session was already open. /yolo turns it on";

/// What a UI shares with a host in its own process.
pub struct OwnHost {
    /// What every session starts with. Each tab goes by a fork.
    pub permissions: Arc<PermissionManager>,
    pub model_policy: Arc<ModelPolicy>,
    pub config: AgentConfig,
    /// The folder trust state this run was started with. Frozen at startup on
    /// purpose: a kind the project adds mid-session is not something the user
    /// was shown, so `/trust` must not cover it and the next start asks.
    pub trust: TrustState,
    pub plugins: PluginEnds,
}

/// How the UI reaches the plugins of its process.
#[derive(Clone)]
pub struct PluginEnds {
    pub commands: LuaCommandReader,
    pub keymaps: KeymapReader,
    pub input_rules: InputRulesReader,
    pub events: EventHandle,
}

impl PluginEnds {
    pub(crate) fn none() -> Self {
        Self {
            commands: LuaCommandReader::empty(),
            keymaps: KeymapReader::empty(),
            input_rules: InputRulesReader::empty(),
            events: EventHandle::detached(),
        }
    }
}

/// What all tabs share.
#[derive(Clone)]
pub(crate) struct Client {
    pub(crate) storage: StateDir,
    pub(crate) storage_writer: Arc<StorageWriter>,
    pub(crate) ui_config: UiConfig,
    pub(crate) input_history_size: usize,
    pub(crate) picker_memory: Arc<PickerMemory>,
    /// As the screen names the host. `None` if it is in this process.
    pub(crate) host: Option<Arc<str>>,
    pub(crate) link: watch::Receiver<LinkState>,
    /// Everything that only a host in this process allows hangs on this.
    pub(crate) own_host: Option<Arc<OwnHost>>,
}

fn no_rules() -> PermissionManager {
    PermissionManager::new(
        PermissionsConfig::default(),
        PathBuf::new(),
        ProjectConfig::discover(Path::new("")),
        Arc::default(),
    )
}

/// The tab hears no more of its session.
#[derive(Clone, Copy, PartialEq)]
enum Over {
    ForGood,
    /// Its host ended, and the next one is asked for it.
    UntilReopened,
}

/// The way from a tab to its host.
pub(super) struct Link {
    /// As the user knows the host. `None` for one in this process, which he need not know of.
    host: Option<Arc<str>>,
    state: watch::Receiver<LinkState>,
    unanswered: Arc<Unanswered>,
    over: Option<Over>,
}

impl Link {
    pub(super) fn new(
        host: Option<Arc<str>>,
        state: watch::Receiver<LinkState>,
        unanswered: Arc<Unanswered>,
    ) -> Self {
        Self {
            host,
            state,
            unanswered,
            over: None,
        }
    }

    pub(super) fn always_up() -> Self {
        Self::new(None, SameProcess.state(), Arc::default())
    }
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

pub(crate) fn model_not_taken(asked: &str, runs_on: &str) -> String {
    format!(
        "--model {asked} did nothing, the session was already open on {runs_on}. /model switches it"
    )
}

impl App {
    /// The app of a tab on `session`, which its host runs in `cwd`. Blank until
    /// [`Self::show_told`].
    pub(crate) fn on(
        session: MakiId,
        cwd: &Path,
        client: Client,
        unanswered: Arc<Unanswered>,
    ) -> Self {
        let Client {
            storage,
            storage_writer,
            ui_config,
            input_history_size,
            picker_memory,
            host,
            link,
            own_host,
        } = client;
        // Nobody can look here for the project of a folder there.
        let project = match &host {
            Some(host) => PathBuf::from(format!("{host}:{}", cwd.display())),
            None => project_root(cwd).to_path_buf(),
        };
        let history = InputHistory::load(&storage, &project, input_history_size);
        let mut blank = AppSession::new("", &cwd.to_string_lossy());
        blank.id = session;
        let own = own_host.as_deref();
        let permissions = own.map_or_else(no_rules, |own| own.permissions.fork());
        let plugins = own.map_or_else(PluginEnds::none, |own| own.plugins.clone());
        let mut app = Self::new(
            &unknown_model(""),
            &mut blank,
            storage,
            picker_memory,
            plugins.commands,
            plugins.keymaps,
            plugins.input_rules,
            storage_writer,
            ui_config,
            history,
            Arc::new(permissions),
            plugins.events,
        );
        if let Some(host) = &host {
            app.permission_prompt.name_host(host);
            app.host_windows.name_host(host);
            app.status_bar.name_host(host);
            app.mcp_picker.name_host(host);
        }
        if own.is_none() {
            // Nobody here knows the flags of the host, and the next session would go by those
            // if this one did not say that its yolo is off.
            app.permissions.set_session_yolo(Some(false));
        }
        app.link = Link::new(host, link, unanswered);
        app.own_host = own_host;
        app
    }

    /// Draws the session as its host told it when the tab opened. The host's settings
    /// come first, as the tab starts from them. The draft is the user's own
    /// from before.
    pub(crate) fn show_told(&mut self, view: SessionView) {
        #[cfg(test)]
        {
            self.alone.is_hosted = true;
        }
        if let Some(config) = &view.config {
            self.show_config(config);
        }
        self.resync(Resync {
            view: Box::new(view),
            run: None,
            attached: false,
            missed_end: false,
            rewind_taken: None,
        });
        self.restore_draft();
    }

    /// Whether the tab has what a command or an action `needs`. If not, the user hears why and
    /// nothing may happen. The one place that asks.
    pub(crate) fn meets(&mut self, needs: Needs) -> bool {
        match needs {
            Needs::OwnHost if self.own_host.is_none() => self.flash(NOT_HERE_MSG.into()),
            // A rewind he was still waiting to hear of goes too.
            Needs::Session if self.is_over() => self.rewind_skipped(self.why_over().into()),
            Needs::Nothing | Needs::Session | Needs::OwnHost => return true,
        }
        false
    }

    /// What is wrong with the way to the host, for the status bar. `None` if nothing is.
    pub(crate) fn link_trouble(&self) -> Option<String> {
        let Link {
            host,
            state,
            unanswered,
            over,
        } = &self.link;
        // It looks at the link too, and nobody may do that twice at a time.
        let over = over.map(|_| self.why_over().to_owned());
        let Some(host) = host else {
            return over;
        };
        match &*state.borrow() {
            LinkState::Gone(_) => Some(format!("{host} is gone. {CONNECT_AGAIN}")),
            _ if over.is_some() => over,
            LinkState::Down { since, why } => {
                let away = for_how_long(since.elapsed());
                let why = why.as_ref().map(|why| format!(": {}", reason(why)));
                let why = why.unwrap_or_default();
                Some(format!("{host} is out of reach for {away}{why}"))
            }
            LinkState::Up => {
                let waits = unanswered.for_how_long();
                let waits = waits.filter(|waits| *waits >= UNANSWERED_AFTER);
                let waits = waits.or_else(|| self.waits_for_host())?;
                Some(match waits.as_secs() {
                    0 => format!("waiting for {host}"),
                    _ => format!("waiting for {host} for {}", for_how_long(waits)),
                })
            }
        }
    }

    /// The host ended, and the next one is asked for the session. Until that has it the tab
    /// takes nothing, and the user can type on in the box.
    pub(crate) fn awaits_reopen(&mut self) {
        self.link.over = Some(Over::UntilReopened);
        self.status = Status::Idle;
        // What was typed for the windows of its plugins goes into the box.
        self.view.ui.clear();
        self.view.picks.clear();
        self.remake_host_windows();
    }

    pub(super) fn is_awaiting_reopen(&self) -> bool {
        self.link.over == Some(Over::UntilReopened)
    }

    /// The tab hears no more of the session, for `why`.
    pub(crate) fn lose_session(&mut self, why: String) {
        self.link.over = Some(Over::ForGood);
        self.end_main_turn(ChatEventResult::Error(why), false);
        // The bar says it for good, and needs the room to answer the user.
        self.status = Status::Idle;
        self.lose_copies();
    }

    /// The host never got a prompt. In the chat, as a flash is gone too soon.
    pub(crate) fn show_lost(&mut self, note: &str) {
        let row = DisplayMessage::new(DisplayRole::Error, note.to_owned());
        self.main_chat().push(row);
    }

    /// Whether Enter dials the host anew, with the plain terminal. Commands go ahead of that.
    pub(super) fn connects_again(&self) -> bool {
        let is_gone = matches!(*self.link.state.borrow(), LinkState::Gone(_));
        is_gone && !matches!(self.input_sending(), Sending::Exit)
    }

    /// `/cd`, `/reload` or `/trust` on a host of another process. It has one folder, and reads
    /// the config of that as it starts.
    pub(super) fn run_there(&mut self, name: &str, cmd: &ParsedCommand) -> Vec<Action> {
        let is_cd = name == "/cd";
        let is_at_work = self.is_working() || self.attention().is_some();
        let refusal = match self.cannot_open() {
            Some(why) => Some(why),
            None if cmd.bang => Some(NO_FORCE_MSG),
            None if is_cd && self.is_over() => Some(self.why_over()),
            None if is_cd && is_at_work => Some(CD_BUSY_MSG),
            None => None,
        };
        if let Some(why) = refusal {
            self.flash(why.into());
            return vec![];
        }
        vec![match is_cd {
            true => Action::MoveThere(cmd.args.clone()),
            false => Action::RenewHost {
                trusts: name == "/trust",
            },
        }]
    }

    /// Why the session takes nothing any more.
    pub(super) fn why_over(&self) -> &'static str {
        match &*self.link.state.borrow() {
            LinkState::Gone(_) => GONE_MSG,
            _ if self.is_awaiting_reopen() => REOPENING_MSG,
            LinkState::Up | LinkState::Down { .. } => OVER_MSG,
        }
    }

    /// The row of a run that waits on a login, with where to renew it.
    pub(super) fn login_expired(&self) -> String {
        let Some(host) = &self.link.host else {
            return AUTH_EXPIRED_MSG.to_owned();
        };
        format!("Token expired. Run `maki auth login` on {host}, then press Enter to retry.")
    }

    /// `message`, and the machine to log in on if it asks for that.
    pub(super) fn name_login_host(&self, message: String) -> String {
        match &self.link.host {
            Some(host) if message.contains(LOGIN_COMMAND) => format!("{message} on {host}"),
            _ => message,
        }
    }

    pub(crate) fn is_over(&self) -> bool {
        self.link.over.is_some()
    }

    pub(super) fn out_of_reach(&self) -> Option<&'static str> {
        match &*self.link.state.borrow() {
            LinkState::Up => None,
            LinkState::Down { .. } => Some(OFFLINE_MSG),
            LinkState::Gone(_) => Some(GONE_MSG),
        }
    }

    /// The user passed `--yolo`, and a host goes on with a session that is open as it is.
    /// Unsaid, he would believe that nothing asks him.
    pub(crate) fn check_yolo_taken(&mut self) {
        if !self.permissions.is_yolo() {
            self.show_notice(YOLO_NOT_TAKEN_MSG.into());
        }
    }

    /// The same for `--model`. Whoever else is on the session chose the model it runs on, and
    /// a switch reads the whole transcript again at full price, so it takes a `/model`.
    pub(crate) fn check_model_taken(&mut self, asked: &str) {
        if let Some(config) = &self.view.config
            && config.model != asked
        {
            let told = model_not_taken(asked, &config.model);
            self.show_notice(told);
        }
    }

    pub(crate) fn show_notice(&mut self, told: String) {
        let row = DisplayMessage::new(DisplayRole::Notice, told);
        self.main_chat().push(row);
    }
}
