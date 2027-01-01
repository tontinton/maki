//! `--remote`: the TUI on a session that runs in a host.

use std::env;
use std::fs::File;
use std::io::{self, IsTerminal as _};
use std::mem;
use std::path::Path;
use std::sync::Arc;

use color_eyre::Result;
use color_eyre::eyre::{Context, bail, eyre};
use futures::future::try_join_all;
use maki_acp::RemoteHost;
use maki_acp::daemon::canonical;
use maki_agent::{CancelToken, UiWaker};
use maki_otel::emit::START_FRESH;
use maki_protocol::{
    LinkState, ListFilter, LiveState, SessionApi, SessionId, StartConfig, plain_line,
};
use maki_storage::id::MakiId;
use maki_storage::last_remote::{persist_last_remote, read_last_remote};
use maki_storage::paths;
use maki_storage::state_writer::StateWriter;
use maki_ui::{EventLoopParams, Exit, LeftUi, TypedAhead};
use rustix::termios::{OptionalActions, Termios, tcgetattr, tcsetattr};
use tokio::sync::mpsc::unbounded_channel;
use tokio::time::timeout;

use super::attach::{CWD_GONE, Client};
use super::link::{hang_up, said_by, say};
use super::port::TTY;
use super::serve::ClientSettings;
use super::tui::{QUIT_WAIT, read_initial_prompt};
use crate::cli::Cli;
use crate::interrupt::Interrupt;
use crate::remote::{MAKI, Machine, Target};
use crate::{resume, setup};

const OPEN_FAILED: &str = "open the session on";
const RESUME_WITH: &str = "\
    The session goes on there. Results of its background tasks go on to the model and\n\
    cost money. `maki serve stop` on that machine ends it. Resume it:\n\n";
const NO_LAST_TARGET: &str =
    "no session was opened with --remote yet. Name a host, like `maki --remote box`";
const NO_HOME: &str = "maki does not know the home of a container, name the folder in full";
const WORKS_AGAIN: &str = "the session works again, so it stays in its folder";

/// `--remote`: the TUI on a session of `target`, or of the last one. However it ends, the
/// session and its run go on there. It comes up again as often as the user dials anew from it
/// or moves it to another folder.
pub async fn run(mut cli: Cli, target: Option<Target>) -> Result<()> {
    let target = match target {
        Some(target) => target,
        None => last_target()?,
    };
    // A refused open names it.
    cli.remote = Some(Some(target.clone()));
    let mut prompt = read_initial_prompt(cli.initial_prompt.take())?;
    let client = Client::load(cli.no_jit).await?;
    let here = env::current_dir().context(CWD_GONE)?;
    client.log_to(&here);
    let interrupt = Interrupt::for_tui();
    let modes = TerminalModes::now();
    let mut rounds = Rounds {
        target,
        host: None,
        moves: None,
        left: None,
    };
    let result = loop {
        // ssh ignores Ctrl+C, so a stop during its login ends the dial here.
        let opening = rounds.open(&client, &cli, &here, interrupt.stop());
        let params = match interrupt.stop().race(opening).await {
            Ok(Ok(params)) => params,
            Ok(Err(error)) => break Err(error),
            Err(_) => {
                rounds.hang_up();
                modes.restore();
                break Ok(());
            }
        };
        let writer = params.state_writer.clone();
        let left = maki_ui::run(params, prompt.take(), typed_ahead(&rounds.target)).await;
        let _ = timeout(QUIT_WAIT, writer.flush()).await;
        match left.map(|left| rounds.follow(left)) {
            Ok(Ok(Exit::Redial(_))) => {}
            Ok(exit) => break exit.map(drop),
            Err(error) => break Err(error),
        }
    };
    rounds.hang_up();
    if let Some(left) = &rounds.left {
        say(&farewell(&rounds.target, left));
    }
    interrupt.exit_if_caught().await;
    result
}

/// What goes on from one TUI of this process to the next.
struct Rounds {
    target: Target,
    /// The way to the host of `target`. `None` if it takes a dial with the plain terminal.
    host: Option<Arc<RemoteHost>>,
    /// Where `/cd` goes next, as the user typed it.
    moves: Option<String>,
    /// The last TUI, which still has all that the user has to hear if no other one comes up.
    left: Option<LeftUi>,
}

impl Rounds {
    /// The client goes first, or it would dial again as its command ends.
    fn hang_up(&mut self) {
        self.host = None;
        hang_up();
    }

    /// Takes in how a TUI `left`, and returns why. One that never came up changes nothing.
    fn follow(&mut self, mut left: LeftUi) -> Result<Exit> {
        let mut exit = mem::replace(&mut left.exit, Ok(Exit::Quit(0)));
        if !left.tabs.is_empty() {
            self.left = Some(left);
        }
        if let Ok(Exit::Redial(folder)) = &mut exit {
            self.moves = folder.take();
        }
        exit
    }

    async fn open(
        &mut self,
        client: &Client,
        cli: &Cli,
        here: &Path,
        stop: CancelToken,
    ) -> Result<EventLoopParams> {
        let is_first = self.left.is_none();
        let mut alerts = Vec::new();
        if let Some(folder) = self.moves.take()
            && let Err(error) = self.move_to(client, &folder).await
        {
            alerts.push(plain_line(&format!("/cd {folder}: {error:#}")));
        }
        // One that is gone is for good. Any other one is kept over a `/cd` that failed.
        let is_gone = |host: &Arc<RemoteHost>| matches!(*host.link().borrow(), LinkState::Gone(_));
        let host = match self.host.take().filter(|host| !is_gone(host)) {
            Some(host) => host,
            None => self.dial(client, here).await?,
        };
        self.host = Some(Arc::clone(&host));
        let host_name = self.target.host().to_owned();
        let failed = || format!("{OPEN_FAILED} {host_name}");
        let cwd = host.folder().await.with_context(failed)?;
        let (tabs, focused) = match &self.left {
            Some(left) => {
                let tabs = left.tabs.iter();
                let there = &*host;
                let opening = tabs
                    .map(|tab| resume::reopen(there, there, tab, move || there.open(tab.resume())));
                let opened = try_join_all(opening).await.with_context(failed)?;
                let (tabs, lost): (Vec<_>, Vec<_>) = opened.into_iter().unzip();
                alerts.extend(left.unsent.iter().cloned());
                alerts.extend(lost.into_iter().flatten());
                (tabs, left.focused)
            }
            None => {
                let config = StartConfig {
                    model: cli.model.clone(),
                    yolo: cli.yolo.then_some(true),
                    ..StartConfig::default()
                };
                let opened = resume::open(&*host, cli, &cwd, maki_ui::tab_policy(), config, None);
                let opened = opened.await.with_context(failed)?;
                alerts.extend(opened.notice);
                (vec![opened.info.into()], 0)
            }
        };
        self.target = self.target.at(&cwd);
        let state = setup::state_dir()?;
        persist_last_remote(&state, &self.target.to_string());
        let ClientSettings { storage, ui, .. } = &client.settings;
        Ok(EventLoopParams {
            link: Arc::clone(&host) as _,
            host,
            host_name: Some(host_name),
            own_host: None,
            asks: unbounded_channel().1,
            waker: UiWaker::default(),
            tabs,
            focused,
            needs_login: false,
            pick_session: is_first && matches!(cli.resume, Some(None)),
            exit_on_done: false,
            background_wait: None,
            asked_yolo: is_first && cli.yolo,
            asked_model: cli.model.clone().filter(|_| is_first),
            startup_warnings: Vec::new(),
            startup_notice: None,
            startup_alert: alerts
                .into_iter()
                .reduce(|shown, next| format!("{shown}\n\n{next}")),
            state_writer: StateWriter::new(state.clone()),
            storage: state,
            on_started: |id| setup::report_session_start(START_FRESH, Some(id)),
            ui_config: ui.clone(),
            input_history_size: storage.input_history_size,
            max_log_bytes: storage.max_log_bytes,
            stop,
        })
    }

    async fn dial(&self, client: &Client, here: &Path) -> Result<Arc<RemoteHost>> {
        if self.left.is_some() {
            let target = plain_line(&self.target.to_string());
            say(&format!("{MAKI}: connecting to {target} again\n"));
        }
        // `here` has its links resolved, so the home needs that too.
        let home = paths::home().and_then(|home| canonical(&home).ok());
        let folder = self.target.folder(here, home.as_deref());
        let host = client.connect_to_stay(&self.target, &folder, can_answer());
        Ok(Arc::new(host.await?))
    }

    /// `/cd`, which the UI lets through with one tab only. The host of the other folder has to
    /// answer before the one here lets go of the session, so on an error nothing changed.
    async fn move_to(&mut self, client: &Client, folder: &str) -> Result<()> {
        let tab = self.left.as_mut().and_then(|left| left.tabs.first_mut());
        let (Some(tab), Some(host)) = (tab, &self.host) else {
            return Ok(());
        };
        let there = self.target.moved(&tab.cwd, folder);
        let there = there.ok_or_else(|| eyre!(NO_HOME))?;
        let named = there.folder(&tab.cwd, None);
        let next = client.connect_to_stay(&there, &named, can_answer()).await?;
        let cwd = next.folder().await?;
        if cwd == tab.cwd {
            return Ok(());
        }
        let live = ListFilter {
            live_only: true,
            ..ListFilter::default()
        };
        let mut live = host.list(live).await?.into_iter();
        let is_it = |id: &SessionId| id.0.parse::<MakiId>().is_ok_and(|id| id == tab.id);
        if let Some(session) = live.find(|session| is_it(&session.id)) {
            // Another client had the time for it, as the login can take long.
            if session.state.is_some_and(|state| state != LiveState::Idle) {
                bail!(WORKS_AGAIN);
            }
            host.close(session.id).await?;
        }
        tab.cwd.clone_from(&cwd);
        self.target = there.at(&cwd);
        self.host = Some(Arc::new(next));
        Ok(())
    }
}

/// The terminal as maki found it. An ssh that is killed while it asks for a password
/// leaves it without an echo.
struct TerminalModes(Option<(File, Termios)>);

impl TerminalModes {
    fn now() -> Self {
        let terminal = File::open(TTY).ok();
        Self(terminal.and_then(|terminal| {
            let modes = tcgetattr(&terminal).ok()?;
            Some((terminal, modes))
        }))
    }

    fn restore(self) {
        if let Some((terminal, modes)) = self.0 {
            let _ = tcsetattr(terminal, OptionalActions::Now, &modes);
        }
    }
}

/// Whether the trust question can be asked, where a local start would ask it.
fn can_answer() -> bool {
    io::stdin().is_terminal() && io::stderr().is_terminal()
}

/// A host of this machine has no word on the plain terminal. Any other one can ask for a
/// password there, by the banner of ssh, the stderr of a container or what a port warns of, and
/// in the input it would get the answer. A kept login or secret does not change that.
fn typed_ahead(target: &Target) -> TypedAhead {
    match target.machine {
        Machine::Local => TypedAhead::Keep,
        Machine::Ssh(_) | Machine::Container(..) | Machine::Port(_) => TypedAhead::Forget,
    }
}

/// Says which one it is, as the user did not.
fn last_target() -> Result<Target> {
    let state = setup::state_dir()?;
    let last = read_last_remote(&state).and_then(|target| target.parse::<Target>().ok());
    let Some(target) = last else {
        bail!(NO_LAST_TARGET);
    };
    // The host named the folder.
    let opening = plain_line(&target.to_string());
    say(&format!("{MAKI}: opening {opening}\n"));
    Ok(target)
}

/// What the user reads once the screen is his again.
fn farewell(target: &Target, left: &LeftUi) -> String {
    let mut said: String = left.untold().map(|untold| said_by(MAKI, &untold)).collect();
    let commands = left.worth_a_return().map(|tab| {
        let command = target.resume_command(&tab.id.to_string(), &tab.cwd);
        format!("  {command}\n")
    });
    let commands: String = commands.collect();
    if !commands.is_empty() {
        said += RESUME_WITH;
        said += &commands;
    }
    said
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use maki_protocol::Draft;
    use maki_ui::TabLeft;
    use test_case::test_case;

    use super::*;

    const HOST: &str = "box";
    const SESSION: &str = "3n1JkqdKt4wRBXkNUyC5Ev";

    fn target() -> Target {
        HOST.parse().unwrap()
    }

    #[test]
    fn the_user_reads_how_to_come_back_and_what_never_left() {
        let left = |is_worth_a_return, unsent: &[&str]| LeftUi {
            tabs: vec![TabLeft {
                id: SESSION.parse().unwrap(),
                cwd: PathBuf::from("/srv/\x1b'; reboot #"),
                config: StartConfig::default(),
                draft: Draft::default(),
                input: None,
                has_messages: is_worth_a_return,
                is_worth_a_return,
            }],
            focused: 0,
            unsent: unsent.iter().map(|&unsent| unsent.to_owned()).collect(),
            exit: Ok(Exit::Quit(0)),
        };
        assert_eq!(farewell(&target(), &left(false, &[])), "");
        let said = farewell(&target(), &left(true, &["Not sent: \x1b[2Jhi"]));
        assert_eq!(
            said,
            format!(
                "maki: Not sent: hi\n{RESUME_WITH}  maki --remote '{HOST}:/srv/; reboot #' -r {SESSION}\n"
            )
        );
    }

    #[test_case("local", TypedAhead::Keep ; "here")]
    #[test_case("local:/srv/app", TypedAhead::Keep ; "here_in_another_folder")]
    #[test_case(HOST, TypedAhead::Forget ; "over_ssh")]
    #[test_case("docker://box", TypedAhead::Forget ; "in_a_container")]
    #[test_case("maki://box", TypedAhead::Forget ; "at_a_port")]
    fn another_machine_gets_nothing_typed_ahead(target: &str, expected: TypedAhead) {
        assert_eq!(typed_ahead(&target.parse().unwrap()), expected);
    }
}
