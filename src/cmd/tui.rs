use std::env;
use std::io::{self, IsTerminal, Read};
use std::mem;
use std::sync::Arc;
use std::time::{Duration, Instant};

use color_eyre::Result;
#[cfg(not(unix))]
use color_eyre::eyre::bail;
use color_eyre::eyre::{Context, eyre};
use futures::future::{join, try_join_all};

use maki_agent::permissions::PermissionManager;
use maki_agent::session::StoredSession;
use maki_agent::{CancelToken, SessionEndReason, SessionMailbox};
use maki_otel::emit::START_FRESH;
use maki_protocol::{SameProcess, StartConfig};
use maki_server::persist::StorageWriter;
use maki_server::services::mcp::{McpStartup, SharedMcp};
use maki_server::services::models::Models;
use maki_server::{
    Fixed, HostParams, HostSettings, LocalHost, LuaHost, PluginUi, Shutdown, StackFactory,
    TerminalPrograms,
};
use maki_storage::id::MakiId;
use maki_storage::sessions::SAVE_FAILED;
use maki_storage::state_writer::StateWriter;
use maki_storage::{StateDir, eprintln};
use maki_ui::{EventLoopParams, Exit, LeftUi, OpenedTab, OwnHost, PluginEnds, TabLeft, TypedAhead};
use tokio::sync::mpsc::unbounded_channel;
use tokio::time::timeout;

use crate::FAILURE_EXIT_CODE;
#[cfg(unix)]
use crate::bootstrap::report_warnings;
use crate::bootstrap::{self, Bootstrap, Launch, Mode, Stack};
use crate::cli::Cli;
use crate::interrupt::Interrupt;
use crate::print;
use crate::provider_scripts;
use crate::remote::Target;
use crate::resume;
use crate::sdk_mode;
use crate::setup;

/// How long a quit waits for sessions that hang, and then for a disk that does.
pub(super) const QUIT_WAIT: Duration = Duration::from_secs(3);

/// A session the host just opened for a tab. What waited as the last process let go of it
/// stands in the box until the user presses Enter. With `--exit-on-done` nobody is there to do
/// that, and maki would never exit.
fn opened_tab(host: &LocalHost, tab: OpenedTab, exit_on_done: bool) -> OpenedTab {
    let waited = host.waited(&tab.session.id).filter(|_| exit_on_done);
    match waited {
        Some((draft, waiting)) => OpenedTab {
            draft: Some(draft),
            waiting,
            ..tab
        },
        None => tab,
    }
}

/// A session goes on with its own model, unless the user passed `--model`, which the stack
/// has resolved. A new one runs on that of the stack anyway. Without a login that is only a
/// placeholder, which nobody asked for.
fn names_model(cli: &Cli, is_placeholder: bool) -> bool {
    let goes_on = cli.continue_session || matches!(cli.resume, Some(Some(_)));
    goes_on && cli.model.is_some() && !is_placeholder
}

/// The tab maki starts with, and what the user has to hear of it.
async fn first_tab(
    host: &LocalHost,
    launch: &Launch,
    stack: &Stack,
) -> Result<(OpenedTab, Option<String>)> {
    let cli = &launch.cli;
    let config = StartConfig {
        model: names_model(cli, stack.model_error.is_some()).then(|| stack.model.spec()),
        ..StartConfig::default()
    };
    let opened = resume::open_here(host, cli, &launch.cwd, config, &launch.storage).await?;
    setup::report_session_start(opened.start_type, Some(&opened.info.id));
    let tab = opened_tab(host, opened.info.into(), cli.exit_on_done);
    Ok((tab, opened.notice))
}

/// The tabs of the UI before a `/reload`, all opened at once, and what the user has to hear of
/// them.
async fn reopen_tabs(
    host: &LocalHost,
    left: &[TabLeft],
    exit_on_done: bool,
) -> Result<(Vec<OpenedTab>, Vec<String>)> {
    let opening = left.iter().map(|tab| {
        resume::reopen(host, &SameProcess, tab, move || {
            host.open_again(tab.resume())
        })
    });
    let mut tabs = Vec::with_capacity(left.len());
    let mut lost = Vec::new();
    for (left, (tab, notice)) in left.iter().zip(try_join_all(opening).await?) {
        if tab.session.id.0 != left.id.to_string() {
            setup::report_session_start(START_FRESH, Some(&tab.session.id));
        }
        lost.extend(notice);
        tabs.push(opened_tab(host, tab, exit_on_done));
    }
    Ok((tabs, lost))
}

pub(super) fn read_initial_prompt(cli_prompt: Option<String>) -> Result<Option<String>> {
    match cli_prompt {
        Some(p) => Ok(Some(p)),
        None if !io::stdin().is_terminal() => {
            let mut buf = String::new();
            io::stdin().read_to_string(&mut buf).context("read stdin")?;
            Ok(Some(buf))
        }
        None => Ok(None),
    }
}

pub async fn run(cli: Cli, legacy_notice: Option<String>) -> Result<()> {
    if let Some(target) = cli.remote.clone() {
        return remote_ui(cli, target, legacy_notice).await;
    }
    let mode = if cli.print { Mode::Print } else { Mode::Tui };
    let boot = Bootstrap::start(cli, mode).await?;

    // The headless modes resolve the session flags through their host, with
    // the same meaning (`resume::open`), and report the start once it opened
    // the session, under the id it runs as.
    if boot.launch.cli.is_sdk_mode() {
        let answered = sdk_mode::run(&boot).await.context("run sdk mode");
        finish_headless(boot).await;
        exit_unless_answered(answered?).await;
    } else if boot.launch.cli.print {
        let answered = print::run(&boot).await.context("run print mode");
        finish_headless(boot).await;
        exit_unless_answered(answered?).await;
    } else {
        run_ui(boot, legacy_notice).await?;
    }
    Ok(())
}

/// `-p` exits with an error result as Claude Code does, and so does the SDK
/// on a stream cut off before its session ended.
async fn exit_unless_answered(answered: bool) {
    if !answered {
        crate::exit(FAILURE_EXIT_CODE).await;
    }
}

#[cfg(unix)]
async fn remote_ui(cli: Cli, target: Option<Target>, legacy_notice: Option<String>) -> Result<()> {
    // The plain terminal is still the user's, and ssh may ask on it next.
    report_warnings(legacy_notice);
    super::attach::tui(cli, target).await
}

#[cfg(not(unix))]
async fn remote_ui(
    _cli: Cli,
    _target: Option<Target>,
    _legacy_notice: Option<String>,
) -> Result<()> {
    bail!(super::HOSTS_UNIX_ONLY)
}

/// The plugin host goes once the session has ended, and a caught signal
/// then exits as the signal would have.
async fn finish_headless(boot: Bootstrap) {
    let Bootstrap {
        stack,
        teardown,
        interrupt,
        ..
    } = boot;
    teardown.finish(stack.plugin_host);
    if let Some(interrupt) = interrupt {
        interrupt.exit_if_caught().await;
    }
}

/// What a `/reload` leaves for the next host and its UI.
struct Reloaded {
    tabs: Vec<TabLeft>,
    focused: usize,
    /// What never got to the last host, which the user has to hear.
    unsent: Vec<String>,
    /// A result no run read yet is only in there, so they have to outlive the rebuild.
    mailboxes: Vec<SessionMailbox>,
}

/// A signal ends the UI and its host as a quit does, so each session is saved, whether a screen
/// is up, was not yet, or is away for a `/reload`.
async fn run_ui(mut boot: Bootstrap, legacy_notice: Option<String>) -> Result<()> {
    let prompt = read_initial_prompt(boot.launch.cli.initial_prompt.take())?;
    // Not sooner, or Ctrl+C would no longer end that read.
    let interrupt = Interrupt::for_tui();
    let ended = run_rounds(boot, prompt, legacy_notice, &interrupt.stop()).await;
    interrupt.exit_if_caught().await;
    ended
}

/// Each round has a stack of its own, a host that runs the sessions on it, and a UI that shows
/// them. The host outlives its UI, and ends before the next round.
async fn run_rounds(
    boot: Bootstrap,
    mut initial_prompt: Option<String>,
    mut legacy_notice: Option<String>,
    stop: &CancelToken,
) -> Result<()> {
    let Bootstrap {
        launch,
        mut trust,
        mut stack,
        mut teardown,
        mut warnings,
        mut notice,
        ..
    } = boot;
    // One for all rounds, so a session that no disk took yet outlives a `/reload`. Each
    // session tells what becomes of its own writes, and nobody is there for the rest.
    let storage_writer = Arc::new(StorageWriter::new(
        launch.storage.clone(),
        unbounded_channel().0,
    ));
    let state_writer = StateWriter::new(launch.storage.clone());
    let mut pick_session = matches!(launch.cli.resume, Some(None));
    let mut reloaded: Option<Reloaded> = None;

    loop {
        let permissions = Arc::new(PermissionManager::new(
            stack.config.permissions.clone(),
            launch.cwd.clone(),
            trust.project_config.clone(),
            stack.plugin_host.plugin_rules(),
        ));
        let factory = Arc::new(StackFactory {
            fixed: Some(Fixed {
                folder: launch.cwd.clone(),
                permissions: Arc::clone(&permissions),
            }),
            mcp: SharedMcp::new(McpStartup::Background).signing_in(),
            // The login picker is open by then, and switches the session itself.
            first_login: None,
            ..stack.session_factory(&launch, McpStartup::Background, CancelToken::none())
        });
        let model_policy = Arc::clone(&factory.model_policy);
        // It answers plugins too, but for what is about the input box and the terminal.
        let (direct, asks) = unbounded_channel();
        let host = Arc::new(LocalHost::new(HostParams {
            is_tui: true,
            models: Models::discover_later(Arc::clone(&model_policy)),
            lua: Some(LuaHost::shared(stack.plugin_host.event_handle())),
            ui: PluginUi::of(&mut stack.plugin_host, Some(direct)),
            writer: Some(Arc::clone(&storage_writer)),
            terminals: TerminalPrograms::of_this_process(),
            settings: HostSettings {
                ends_left: true,
                // A tab that falls behind draws from the fold, and no link here drops.
                retained_events: 0,
                custom_commands: !launch.cli.no_commands,
                ..HostSettings::default()
            },
            ..HostParams::new(Arc::clone(&factory) as _, launch.storage.clone())
        }));

        let focused = reloaded.as_ref().map_or(0, |last| last.focused);
        let opening = async {
            match reloaded.take() {
                Some(last) => {
                    let exit_on_done = launch.cli.exit_on_done;
                    let opened = reopen_tabs(&host, &last.tabs, exit_on_done).await;
                    drop(last.mailboxes);
                    let unsent = last.unsent.into_iter();
                    opened.map(|(tabs, lost)| (tabs, Vec::from_iter(unsent.chain(lost))))
                }
                None => {
                    let opened = first_tab(&host, &launch, &stack).await;
                    opened.map(|(tab, notice)| (vec![tab], Vec::from_iter(notice)))
                }
            }
        };
        let left = match until_stopped(stop, opening).await {
            Ok((tabs, notices)) => {
                let plugins = &stack.plugin_host;
                let own_host = OwnHost {
                    yolo: permissions.is_yolo(),
                    model_policy,
                    config: stack.config.agent.clone(),
                    trust: trust.state.clone(),
                    plugins: PluginEnds {
                        commands: plugins.command_reader(),
                        keymaps: plugins.keymap_reader(),
                        input_rules: plugins.input_rules_reader(),
                        events: plugins.event_handle(),
                    },
                };
                let params = EventLoopParams {
                    host: Arc::clone(&host) as _,
                    link: Arc::new(SameProcess),
                    host_name: None,
                    own_host: Some(own_host),
                    asks,
                    waker: plugins.ui_waker(),
                    tabs,
                    focused,
                    needs_login: stack.model_error.is_some(),
                    pick_session: mem::take(&mut pick_session),
                    exit_on_done: launch.cli.exit_on_done,
                    background_wait: launch.cli.background_wait(),
                    asked_yolo: false,
                    asked_model: None,
                    startup_warnings: mem::take(&mut warnings),
                    startup_notice: notice.take(),
                    // The scripts are read per run: plugins have just (re)loaded,
                    // and a script one of them now replaces is no longer worth a
                    // word. An alert, not a status-bar flash: all of them say where
                    // the user's files are, and a 1.5s flash is too short to read.
                    startup_alert: notices
                        .into_iter()
                        .chain(legacy_notice.take())
                        .chain(provider_scripts::startup_warning())
                        .chain(stack.config.permissions.faults.iter().cloned())
                        .reduce(|shown, next| format!("{shown}\n\n{next}")),
                    storage: launch.storage.clone(),
                    state_writer: state_writer.clone(),
                    on_started: |id| setup::report_session_start(START_FRESH, Some(id)),
                    ui_config: stack.config.ui.clone(),
                    input_history_size: stack.config.storage.input_history_size,
                    max_log_bytes: stack.config.storage.max_log_bytes,
                    stop: stop.clone(),
                };
                let left = maki_ui::run(params, initial_prompt.take(), TypedAhead::Keep).await;
                left.context("run UI")
            }
            Err(refused) => Err(refused),
        };

        let goes_on = matches!(&left, Ok(left) if !matches!(left.exit, Ok(Exit::Quit(_)) | Err(_)));
        let Shutdown {
            mailboxes,
            mut drafts,
            ..
        } = end_host(&host, &factory.mcp, goes_on).await;
        drop(host);
        if !goes_on {
            finish_writes(&storage_writer, &state_writer).await;
        }
        let LeftUi {
            mut tabs,
            focused,
            unsent,
            exit,
        } = left?;
        if !goes_on {
            for unsent in &unsent {
                eprintln!("{unsent}");
            }
        }
        let pack = match exit.context("run UI")? {
            Exit::Reload(pack) => pack,
            // No tab asks for it here. This would be how its host is made anew.
            Exit::Redial(_) => None,
            Exit::Quit(code) => {
                if let Some(session) = resumable(tabs.get(focused), &launch.storage) {
                    let argv0 = env::args_os().next().unwrap_or_default();
                    eprintln!(
                        "Resume session:\n\n  {} -r {session}",
                        argv0.to_string_lossy()
                    );
                }
                teardown.finish(stack.plugin_host);
                if code != 0 {
                    crate::exit(code).await;
                }
                return Ok(());
            }
        };
        let started = Instant::now();
        for tab in &mut tabs {
            tab.keep_draft(&mut drafts);
        }
        let mut last_good = stack.config.clone();
        // With what answers and removals changed since it was loaded.
        last_good.permissions = permissions.saved_config();
        let last_good = (last_good, stack.model.clone());
        let was_trusted = trust.project_config.is_trusted();
        // Re-read the store: a `/trust` grant, or a `maki trust add`
        // run in another terminal, only takes effect from here.
        trust = launch.resolve_trust();
        let rebuilding = bootstrap::rebuild(
            &launch,
            stack,
            &mut teardown,
            &trust,
            was_trusted,
            pack,
            Some(last_good),
        );
        let rebuilt = until_stopped(stop, rebuilding).await;
        if rebuilt.is_err() {
            // There is no next round to write what no disk took yet.
            finish_writes(&storage_writer, &state_writer).await;
        }
        let (new_stack, new_warnings, pack_report) = rebuilt?;
        stack = new_stack;
        if let Some(report) = pack_report {
            notice = report.changed().then(|| report.summary());
            warnings = bootstrap::sanitize_warnings(&report.failures);
        }
        warnings.extend(new_warnings);
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis() as u64,
            tabs = tabs.len(),
            "reload: rebuilt plugins and config"
        );
        reloaded = Some(Reloaded {
            tabs,
            focused,
            unsent,
            mailboxes,
        });
    }
}

/// Nobody reads the error of a stop, as maki exits by the signal.
async fn until_stopped<T>(stop: &CancelToken, work: impl Future<Output = Result<T>>) -> Result<T> {
    let done = stop.race(work).await;
    done.unwrap_or_else(|stopped| Err(eyre!(stopped)))
}

/// The last writes of the process, and what never got to a disk.
async fn finish_writes(sessions: &StorageWriter, state: &StateWriter) {
    let sessions = sessions.shutdown(QUIT_WAIT);
    let (unsaved, _) = join(sessions, timeout(QUIT_WAIT, state.flush())).await;
    for unsaved in unsaved {
        eprintln!("{SAVE_FAILED}{unsaved}");
    }
}

/// Ends every session, with the reason that plugins read, and then the MCP servers. Their
/// process groups die at once, so neither a quit nor a reload waits on one that hangs. Whoever
/// holds them has no session wait for them either.
async fn end_host(host: &LocalHost, mcp: &SharedMcp, goes_on: bool) -> Shutdown {
    let reason = match goes_on {
        true => SessionEndReason::Reload,
        false => SessionEndReason::Shutdown,
    };
    let servers = mcp.held();
    let ended = host.shutdown(reason, QUIT_WAIT).await;
    mcp.kill();
    mcp.shutdown().await;
    drop(servers);
    ended
}

/// The session of the tab on screen, if a later maki can go on with it.
fn resumable(tab: Option<&TabLeft>, storage: &StateDir) -> Option<MakiId> {
    let id = tab.filter(|tab| tab.is_worth_a_return)?.id;
    StoredSession::exists(id, storage).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use maki_protocol::{
        AskKinds, ClientInfo, ClientKind, Draft, Mode as SessionMode, OpenSession, SessionApi,
        SessionId, SessionInfo, SessionView, Subscriber,
    };
    use maki_providers::Message;
    use maki_server::testing::sessions::{block, log_in};
    use maki_server::testing::{ScriptedProvider, ScriptedStack, Watch};
    use maki_storage::sessions::SessionClaim;
    use tempfile::{TempDir, tempdir};
    use test_case::test_case;

    const STORED_SPEC: &str = "zai/glm-4.6";
    const STORED_MESSAGE: &str = "the turn the stored session already had";
    const QUEUED_PROMPT: &str = "the prompt it never got to";
    const DRAFT: &str = "half a thought";
    const LEVEL: &str = "high";
    const CAP: u32 = 50_000;
    const PLAN: &str = "a-plan-nobody-wrote-yet.md";
    const PLAN_GONE: &str = "the user would read that his plan file was deleted";
    const GONE_MODEL: &str = "a-package-that-went/its-model";
    const CLIENT: &str = "reload-tests";
    const CLAIMED: &str = "claim";
    const SAVED: &str = "save";
    const OPENS: &str = "the host opens a session";
    const NOT_BLOCKED: &str = "the disk still works";
    const LOST: &str = "no tab may lose its session";
    const OF_ANOTHER: &str = "a tab has the settings of another one";
    const NOT_PICKED: &str = "a reload makes `-c` go on with another session";

    #[test_case(&["maki", "-m", STORED_SPEC], false, false ; "a_new_session_runs_on_that_of_the_stack")]
    #[test_case(&["maki", "-r", "-m", STORED_SPEC], false, false ; "so_does_one_under_the_picker")]
    #[test_case(&["maki", "-c"], false, false ; "a_session_goes_on_with_its_own")]
    #[test_case(&["maki", "-c", "-m", STORED_SPEC], false, true ; "unless_the_user_names_another")]
    #[test_case(&["maki", "-c", "-m", STORED_SPEC], true, false ; "but_not_a_placeholder")]
    fn a_named_model_is_for_a_session_that_goes_on(
        args: &[&str],
        is_placeholder: bool,
        names: bool,
    ) {
        assert_eq!(names_model(&Cli::parse_from(args), is_placeholder), names);
    }

    /// What outlives the hosts of one process.
    struct Process {
        dir: TempDir,
        storage: StateDir,
        writer: Arc<StorageWriter>,
    }

    impl Process {
        fn new() -> Self {
            let dir = tempdir().expect("tempdir");
            let storage = StateDir::from_path(dir.path().to_path_buf());
            let writer = StorageWriter::new(storage.clone(), unbounded_channel().0);
            Self {
                dir,
                storage,
                writer: Arc::new(writer),
            }
        }

        fn host(&self) -> LocalHost {
            let stack = ScriptedStack::new(ScriptedProvider::new(Vec::new()));
            LocalHost::new(HostParams {
                is_tui: true,
                writer: Some(Arc::clone(&self.writer)),
                settings: HostSettings {
                    ends_left: true,
                    ..HostSettings::default()
                },
                ..HostParams::new(Arc::new(stack), self.storage.clone())
            })
        }

        fn claim(&self, id: MakiId) -> SessionClaim {
            SessionClaim::acquire(id, &self.storage).expect(CLAIMED)
        }

        fn cwd(&self) -> String {
            self.dir.path().to_string_lossy().into_owned()
        }

        fn session(&self) -> StoredSession {
            let mut stored = StoredSession::new(STORED_SPEC, &self.cwd());
            stored.push_message(Message::user(STORED_MESSAGE.to_owned()));
            stored.meta.queued_messages = vec![QUEUED_PROMPT.to_owned()];
            stored
        }

        /// On disk, and nobody has it open.
        fn stored(&self) -> MakiId {
            let mut stored = self.session();
            let claim = self.claim(stored.id);
            stored.save(&claim, &self.storage).expect(SAVED);
            stored.id
        }

        fn plain_tab(&self, id: MakiId) -> TabLeft {
            TabLeft {
                id,
                cwd: self.dir.path().to_path_buf(),
                config: StartConfig::default(),
                draft: Draft::default(),
                input: None,
                has_messages: false,
                is_worth_a_return: false,
            }
        }

        /// A tab whose user changed all there is.
        fn picky_tab(&self, id: MakiId) -> TabLeft {
            TabLeft {
                config: StartConfig {
                    model: Some(STORED_SPEC.to_owned()),
                    mode: Some(SessionMode::Plan {
                        path: Some(self.dir.path().join(PLAN)),
                    }),
                    thinking: Some(LEVEL.to_owned()),
                    fast: Some(true),
                    workflow: Some(true),
                    yolo: Some(true),
                    context_window: Some(CAP),
                },
                draft: Draft {
                    text: DRAFT.to_owned(),
                    writers: None,
                },
                ..self.plain_tab(id)
            }
        }

        fn check_picky(&self, tab: &OpenedTab, view: &SessionView) {
            let draft = tab.draft.as_ref().map(|draft| &*draft.text);
            assert_eq!(draft, Some(DRAFT));
            let config = view.config.clone().unwrap();
            let SessionMode::Plan { path: Some(plan) } = &config.mode else {
                panic!("{PLAN_GONE}");
            };
            assert_ne!(*plan, self.dir.path().join(PLAN), "{PLAN_GONE}");
            assert_eq!(config.model, STORED_SPEC);
            assert_eq!(config.thinking.as_deref(), Some(LEVEL));
            assert!(config.thinking_picked && config.fast && config.workflow && config.yolo);
            assert_eq!(config.context_window, Some(CAP));
            assert!(view.root.transcript.is_empty());
        }
    }

    async fn reload(host: &LocalHost, left: &[TabLeft]) -> (Vec<OpenedTab>, Vec<String>) {
        reopen_tabs(host, left, false).await.expect(OPENS)
    }

    async fn seen(host: &LocalHost, session: &SessionInfo) -> SessionView {
        let subscriber = Subscriber {
            asks: AskKinds::default(),
            client: ClientInfo {
                name: CLIENT.into(),
                version: CLIENT.into(),
                kind: ClientKind::Tui,
            },
        };
        Watch::attach(host, &session.id, subscriber).await.view
    }

    fn ids(tabs: &[OpenedTab]) -> Vec<String> {
        tabs.iter().map(|tab| tab.session.id.0.clone()).collect()
    }

    /// Prompts still queued wait for the user, unless nobody is there to press Enter.
    #[test_case(false, &[] ; "it_waits_for_enter")]
    #[test_case(true, &[QUEUED_PROMPT] ; "exit_on_done_sends_it")]
    #[tokio::test]
    async fn a_resumed_tab_has_what_waited(exit_on_done: bool, sends: &[&str]) {
        let process = Process::new();
        let host = process.host();
        let resume = OpenSession::Resume {
            id: SessionId(process.stored().to_string()),
            cwd: None,
            policy: maki_ui::tab_policy(),
            config: StartConfig::default(),
            mcp_servers: Vec::new(),
        };
        let session = host.open(resume).await.expect(OPENS);

        let tab = opened_tab(&host, session.into(), exit_on_done);

        assert_eq!(tab.waiting, sends);
        let draft = tab.draft.map(|draft| draft.text);
        assert_eq!(draft, exit_on_done.then(String::new));
        let told = seen(&host, &tab.session).await.draft;
        assert_eq!(told.trim_end(), QUEUED_PROMPT);
    }

    /// No file has any of it.
    #[tokio::test]
    async fn a_blank_tab_keeps_draft_mode_and_yolo_over_a_reload() {
        let process = Process::new();
        let blank = [MakiId::generate(), MakiId::generate()];
        let left = [process.picky_tab(blank[0]), process.plain_tab(blank[1])];
        let host = process.host();

        let (tabs, lost) = reload(&host, &left).await;

        assert!(lost.is_empty(), "{lost:?}");
        assert_eq!(ids(&tabs), blank.map(|id| id.to_string()));
        process.check_picky(&tabs[0], &seen(&host, &tabs[0].session).await);
        let plain = seen(&host, &tabs[1].session).await;
        let config = plain.config.unwrap();
        assert!(!config.yolo, "{OF_ANOTHER}");
        assert_eq!(config.mode, SessionMode::Build, "{OF_ANOTHER}");
        assert_eq!(tabs[1].draft, Some(Draft::default()), "{OF_ANOTHER}");
    }

    /// The one on screen goes by its place. Nobody picked any of them, so `-c` goes on with
    /// the same one as before. What waited runs on Enter.
    #[tokio::test]
    async fn the_tabs_come_back_in_their_order() {
        let process = Process::new();
        let (last, blank, first) = (process.stored(), MakiId::generate(), process.stored());
        let order = [first, blank, last];
        let latest = || StoredSession::latest_id(&process.cwd(), &process.storage).unwrap();
        process.claim(last).note_opened(&process.cwd()).unwrap();
        process.claim(first).note_opened(&process.cwd()).unwrap();
        let host = process.host();

        let left = order.map(|id| process.plain_tab(id));
        let (tabs, lost) = reload(&host, &left).await;

        assert!(lost.is_empty(), "{lost:?}");
        assert_eq!(ids(&tabs), order.map(|id| id.to_string()));
        assert_eq!(latest(), Some(first), "{NOT_PICKED}");
        let view = seen(&host, &tabs[0].session).await;
        assert_eq!(view.root.transcript.len(), 1, "{LOST}");
        assert!(view.queue.is_empty() && tabs[0].waiting.is_empty());
        assert_eq!(view.draft.trim_end(), QUEUED_PROMPT);
    }

    /// It still has to be written.
    #[tokio::test]
    async fn a_session_of_a_full_disk_comes_back_after_a_reload() {
        let process = Process::new();
        let stored = process.session();
        let id = stored.id;
        let claim = process.claim(id);
        assert!(block(&log_in(process.dir.path(), id)), "{NOT_BLOCKED}");
        process.writer.offer(Arc::new(stored), claim);
        assert_eq!(process.writer.flush().await, [id], "{NOT_BLOCKED}");
        let host = process.host();

        let (tabs, lost) = reload(&host, &[process.plain_tab(id)]).await;

        assert!(lost.is_empty(), "{lost:?}");
        assert_eq!(ids(&tabs), [id.to_string()]);
        let view = seen(&host, &tabs[0].session).await;
        assert_eq!(view.root.transcript.len(), 1, "{LOST}");
        assert!(
            !StoredSession::exists(id, &process.storage),
            "{NOT_BLOCKED}"
        );
    }

    /// Nobody holds it while the UI is away.
    #[tokio::test]
    async fn a_session_another_maki_took_says_so_after_a_reload() {
        let process = Process::new();
        let id = MakiId::generate();
        let _another_maki = process.claim(id);
        let host = process.host();

        let (tabs, lost) = reload(&host, &[process.picky_tab(id)]).await;

        assert!(matches!(&*lost, [said] if said.contains(&id.to_string())));
        assert_ne!(ids(&tabs), [id.to_string()]);
        process.check_picky(&tabs[0], &seen(&host, &tabs[0].session).await);
    }

    /// The tab keeps the rest, and maki does not look for the model in the network.
    #[tokio::test]
    async fn a_model_that_went_over_a_reload_is_told() {
        let process = Process::new();
        let id = MakiId::generate();
        let mut left = process.picky_tab(id);
        left.config.model = Some(GONE_MODEL.to_owned());
        let host = process.host();

        let (tabs, lost) = reload(&host, &[left]).await;

        assert!(matches!(&*lost, [said] if said.contains(GONE_MODEL)));
        assert_eq!(ids(&tabs), [id.to_string()]);
        let config = seen(&host, &tabs[0].session).await.config.unwrap();
        assert!(config.yolo && config.workflow);
    }
}
