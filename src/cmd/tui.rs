use std::env;
use std::io::{self, IsTerminal, Read};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use color_eyre::Result;
use color_eyre::eyre::Context;
#[cfg(not(unix))]
use color_eyre::eyre::bail;

use maki_agent::CancelToken;
use maki_agent::command::{self, CustomCommand};
use maki_agent::permissions::PermissionManager;
use maki_otel::emit::START_FRESH;
use maki_server::persist::StorageWriter;
use maki_server::services::mcp::{McpStartup, SharedMcp};
use maki_server::services::models::Models;
use maki_server::{
    AttachedStack, AttachingHost, Fixed, HostParams, HostSettings, LuaHost, PluginUi, StackFactory,
};
use maki_storage::{StateDir, eprintln};
use maki_ui::{OpenSession, RunOutcome, TabLeft};
use tokio::sync::mpsc::unbounded_channel;

use crate::FAILURE_EXIT_CODE;
#[cfg(unix)]
use crate::bootstrap::report_warnings;
use crate::bootstrap::{self, Bootstrap, Mode};
use crate::cli::Cli;
use crate::print;
use crate::provider_scripts;
use crate::remote::Target;
use crate::resume::{self, Resolved};
use crate::sdk_mode;
use crate::setup;

fn discover_commands(disable: bool, cwd: &Path) -> Arc<[CustomCommand]> {
    if disable {
        return Arc::default();
    }
    command::discover_commands(cwd).into()
}

/// The tab a run opens on. Which session that is lives in [`crate::resume`],
/// and only the TUI-only steps are left here. Prompts still queued wait for the
/// user, but with `--exit-on-done` nobody is there to press Enter, and maki
/// would never exit. An explicit `--model` is a choice about the session being
/// opened, and a session's own spec is what every later switch reads.
fn open_tab(
    resolved: Resolved,
    model: &str,
    explicit_model: bool,
    exit_on_done: bool,
    cwd: &str,
) -> OpenSession {
    let mut tab = resolved.into_session(model, cwd);
    if !exit_on_done {
        tab.hold_queued_prompts();
    }
    if explicit_model {
        tab.session.set_model(model.to_owned());
    }
    tab
}

/// The tabs of the UI before a `/reload`, and what the user has to hear of them. What waited
/// in one is held as in [`open_tab`], so the two cannot differ.
fn reopen_tabs(
    left: Vec<TabLeft>,
    writer: &StorageWriter,
    storage: &StateDir,
    exit_on_done: bool,
) -> (Vec<OpenSession>, Vec<String>) {
    let mut tabs = Vec::with_capacity(left.len());
    let mut lost = Vec::new();
    for left in left {
        let (mut tab, notice) = resume::reopen(left, writer, storage);
        if !exit_on_done {
            tab.hold_queued_prompts();
        }
        if notice.is_some() {
            setup::report_session_start(START_FRESH, Some(tab.session.id));
        }
        lost.extend(notice);
        tabs.push(tab);
    }
    (tabs, lost)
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
        let cwd_str = boot.launch.cwd.to_string_lossy().into_owned();
        let resolved =
            resume::resolve_here(&boot.launch.cli, &cwd_str, &boot.launch.storage).await?;
        setup::report_session_start(resolved.start_type, Some(&resolved.id));
        run_ui(boot, resolved, &cwd_str, legacy_notice).await?;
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

async fn run_ui(
    boot: Bootstrap,
    mut resolved: Resolved,
    cwd_str: &str,
    mut legacy_notice: Option<String>,
) -> Result<()> {
    let Bootstrap {
        mut launch,
        mut trust,
        mut stack,
        mut teardown,
        mut warnings,
        mut notice,
        ..
    } = boot;
    let mut not_opened = Vec::from_iter(resolved.notice.take());
    let mut tabs = vec![open_tab(
        resolved,
        &stack.model.spec(),
        launch.cli.model.is_some(),
        launch.cli.exit_on_done,
        cwd_str,
    )];
    let mut focused = 0;
    let mut handed_over = Vec::new();
    // One for all generations, so a session that no disk took yet outlives a `/reload`. Each
    // session tells what becomes of its own writes, and nobody is there for the rest.
    let storage_writer = Arc::new(StorageWriter::new(
        launch.storage.clone(),
        unbounded_channel().0,
    ));
    let mut initial_prompt = read_initial_prompt(launch.cli.initial_prompt.take())?;
    let mut pick_session = matches!(launch.cli.resume, Some(None));

    loop {
        for OpenSession { session, .. } in &mut tabs {
            // `seed` leaves a level the user picked alone, so a tab that has not
            // spoken yet can be seeded on every pass.
            if session.messages().is_empty() {
                stack
                    .config
                    .session_defaults
                    .seed(&mut session.meta, &session.model);
            }
        }

        // The host runs what the tabs ask for on this generation's stack:
        // the models, the MCP servers and the commands typed with `!`. A
        // reload builds the next one from the rebuilt stack.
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
            ..stack.session_factory(&launch, McpStartup::Background, CancelToken::none())
        });
        // The first tabs and those the host opens share the servers, which stay up while this
        // is held.
        let servers = factory
            .mcp
            .join(&launch.cwd, &[], trust.project_config.clone());
        let (mcp, mcp_error) = servers.await;
        let model_policy = Arc::clone(&factory.model_policy);
        // It answers plugins too, but for what is about the input box and the terminal.
        let (direct, ui_action_rx) = unbounded_channel();
        let params = HostParams {
            is_tui: true,
            models: Models::discover_later(Arc::clone(&model_policy)),
            lua: Some(LuaHost::shared(stack.plugin_host.event_handle())),
            ui: PluginUi::of(&mut stack.plugin_host, Some(direct)),
            writer: Some(Arc::clone(&storage_writer)),
            settings: HostSettings {
                has_plugin_ui: true,
                ends_left: true,
                earlier_bytes: None,
                custom_commands: !launch.cli.no_commands,
                ..HostSettings::default()
            },
            ..HostParams::new(Arc::clone(&factory) as _, launch.storage.clone())
        };
        let host = Arc::new(AttachingHost::new(
            params,
            AttachedStack {
                config: stack.config.agent.clone(),
                tool_output_lines: stack.config.ui.tool_output_lines,
                permissions,
                trust: trust.state.clone(),
                mcp: mcp.as_deref().cloned(),
                mcp_error,
                timeouts: stack.timeouts(),
                model_policy,
                defaults: stack.config.session_defaults,
                host_prompt: launch.cli.host_prompt(),
                commands: discover_commands(launch.cli.no_commands, &launch.cwd),
            },
        ));

        let outcome = maki_ui::run(
            maki_ui::EventLoopParams {
                // The startup default only (`--model`, then last-used, then
                // config). It catches a session whose model will not resolve.
                // Otherwise each tab runs on its own recorded spec.
                model: stack.model.clone(),
                needs_login: stack.model_error.is_some(),
                sessions: std::mem::take(&mut tabs),
                focused,
                startup_warnings: std::mem::take(&mut warnings),
                startup_notice: notice.take(),
                // The scripts are read per run: plugins have just (re)loaded,
                // and a script one of them now replaces is no longer worth a
                // word. An alert, not a status-bar flash: all of them say where
                // the user's files are, and a 1.5s flash is too short to read.
                startup_alert: std::mem::take(&mut not_opened)
                    .into_iter()
                    .chain(legacy_notice.take())
                    .chain(provider_scripts::startup_warning())
                    .chain(stack.config.permissions.faults.iter().cloned())
                    .reduce(|shown, next| format!("{shown}\n\n{next}")),
                pick_session: std::mem::take(&mut pick_session),
                storage: launch.storage.clone(),
                storage_writer: Arc::clone(&storage_writer),
                ui_config: stack.config.ui.clone(),
                input_history_size: stack.config.storage.input_history_size,
                max_log_bytes: stack.config.storage.max_log_bytes,
                host: Arc::clone(&host),
                exit_on_done: launch.cli.exit_on_done,
                background_wait: launch.cli.background_wait(),
                lua_command_reader: stack.plugin_host.command_reader(),
                keymap_reader: stack.plugin_host.keymap_reader(),
                input_rules_reader: stack.plugin_host.input_rules_reader(),
                ui_action_rx,
                ui_waker: stack.plugin_host.ui_waker(),
                lua_event_handle: stack.plugin_host.event_handle(),
                trust: trust.state.clone(),
                handed_over: std::mem::take(&mut handed_over),
            },
            initial_prompt.take(),
        )
        .await;
        // The UI ended every session first. The process groups die at once,
        // so a quit or a reload never waits on a server that hangs, and
        // the reap follows. A reload starts the next generation's servers.
        factory.mcp.kill();
        factory.mcp.shutdown().await;
        drop(mcp);
        let outcome = outcome.context("run UI")?;

        match outcome {
            RunOutcome::Exit { session_id, code } => {
                if let Some(session_id) = session_id {
                    let argv0 = env::args_os().next().unwrap_or_default();
                    eprintln!(
                        "Resume session:\n\n  {} -r {session_id}",
                        argv0.to_string_lossy()
                    );
                }
                teardown.finish(stack.plugin_host);
                if code != 0 {
                    crate::exit(code).await;
                }
                return Ok(());
            }
            RunOutcome::Reload {
                tabs: left,
                focused: last_focused,
                pack,
                mailboxes,
            } => {
                // Held across the rebuild: a result no run drained yet lives
                // only there.
                handed_over = mailboxes;
                let started = Instant::now();
                // Ahead of the rebuild, which takes longer than another maki needs to
                // open one of the sessions.
                (tabs, not_opened) = reopen_tabs(
                    left,
                    &storage_writer,
                    &launch.storage,
                    launch.cli.exit_on_done,
                );
                focused = last_focused;
                let mut last_good = stack.config.clone();
                // With what answers and removals changed since it was loaded.
                last_good.permissions = host.permissions().saved_config();
                let last_good = (last_good, stack.model.clone());
                let was_trusted = trust.project_config.is_trusted();
                // Re-read the store: a `/trust` grant, or a `maki trust add`
                // run in another terminal, only takes effect from here.
                trust = launch.resolve_trust();
                let (new_stack, new_warnings, pack_report) = bootstrap::rebuild(
                    &launch,
                    stack,
                    &mut teardown,
                    &trust,
                    was_trusted,
                    pack,
                    Some(last_good),
                )
                .await?;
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
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use maki_protocol::{Mode as SessionMode, StartConfig};
    use maki_providers::Message;
    use maki_server::persist::Draft;
    use maki_server::testing::sessions::{block, log_in};
    use maki_storage::id::MakiId;
    use maki_storage::sessions::{Effort, SessionClaim, StoredMode, StoredThinking};
    use maki_ui::AppSession;
    use tempfile::{TempDir, tempdir};
    use test_case::test_case;

    const STARTUP_SPEC: &str = "anthropic/claude-sonnet-4-5";
    const STORED_SPEC: &str = "zai/glm-4.6";
    const CWD: &str = "/project";
    const STORED_MESSAGE: &str = "the turn the stored session already had";
    const QUEUED_PROMPT: &str = "the prompt it never got to";
    const DRAFT: &str = "half a thought";
    const LEVEL: &str = "high";
    const CAP: u32 = 50_000;
    const PLAN: &str = "/project/a-plan-nobody-wrote-yet.md";
    const PLAN_GONE: &str = "the user would read that his plan file was deleted";
    const CLAIMED: &str = "claim";
    const NOT_BLOCKED: &str = "the disk still works";
    const LOST: &str = "no tab may lose its session";
    const OF_ANOTHER: &str = "a tab has the settings of another one";

    fn stored_session(cwd: &str) -> AppSession {
        let mut stored = AppSession::new(STORED_SPEC, cwd);
        stored.push_message(Message::user(STORED_MESSAGE.to_owned()));
        stored.meta.queued_messages = vec![QUEUED_PROMPT.to_owned()];
        stored
    }

    fn resumed_session(explicit_model: bool, exit_on_done: bool) -> (MakiId, AppSession) {
        let dir = tempdir().expect("tempdir");
        let storage = StateDir::from_path(dir.path().join("state"));
        let cwd = dir.path().to_string_lossy().into_owned();
        let mut stored = stored_session(&cwd);
        let stored_id = stored.id;
        stored
            .save(
                &SessionClaim::acquire(stored_id, &storage).expect("claim"),
                &storage,
            )
            .expect("write session to disk");
        let resolved = resume::resolve(&Cli::parse_from(["maki", "-c"]), &cwd, &storage)
            .expect("continue resolves");
        let session = open_tab(resolved, STARTUP_SPEC, explicit_model, exit_on_done, &cwd).session;
        (stored_id, session)
    }

    #[test]
    fn a_resumed_tab_does_not_send_its_queue() {
        let (_, session) = resumed_session(false, false);

        assert!(session.meta.queued_messages.is_empty());
        let draft = session.meta.input_draft.as_deref().map(str::trim_end);
        assert_eq!(draft, Some(QUEUED_PROMPT));
    }

    #[test]
    fn exit_on_done_still_sends_the_queue() {
        let (_, session) = resumed_session(false, true);

        assert_eq!(session.meta.queued_messages, [QUEUED_PROMPT]);
        assert_eq!(session.meta.input_draft, None);
    }

    /// A session's recorded spec is the single source of truth for the model
    /// its tab runs on, so both directions matter. An explicit `--model` used
    /// to be ignored on a resumed session, and without one the startup default
    /// must not overwrite the recorded spec, or per tab models die on every
    /// restart.
    #[test_case(false, STORED_SPEC ; "a resumed tab keeps its own spec")]
    #[test_case(true, STARTUP_SPEC ; "explicit model wins over a resumed spec")]
    fn explicit_model_overrides_only_a_resumed_spec(explicit_model: bool, expected_spec: &str) {
        let (stored_id, session) = resumed_session(explicit_model, false);

        assert_eq!(session.id, stored_id);
        assert_eq!(
            session
                .messages()
                .iter()
                .filter_map(|m| m.user_text())
                .collect::<Vec<_>>(),
            vec![STORED_MESSAGE]
        );
        assert_eq!(session.model, expected_spec);
    }

    /// A fresh tab opens on the startup spec, which already folded in
    /// `--model`, and under the id the resolver picked, so what the run
    /// reports is what it writes.
    #[test]
    fn a_fresh_tab_opens_on_the_resolved_id_and_the_startup_spec() {
        let dir = tempdir().expect("tempdir");
        let storage = StateDir::from_path(dir.path().join("state"));
        let cli = Cli::parse_from(["maki"]);
        let resolved = resume::resolve(&cli, CWD, &storage).expect("a fresh session");
        let id = resolved.id.id();
        let session = open_tab(resolved, STARTUP_SPEC, false, false, CWD).session;

        assert_eq!(session.id, id);
        assert!(session.messages().is_empty());
        assert_eq!(session.model, STARTUP_SPEC);
    }

    /// What outlives the UIs of one process.
    struct Process {
        dir: TempDir,
        storage: StateDir,
        writer: StorageWriter,
    }

    impl Process {
        fn new() -> Self {
            let dir = tempdir().expect("tempdir");
            let storage = StateDir::from_path(dir.path().to_path_buf());
            let writer = StorageWriter::new(storage.clone(), unbounded_channel().0);
            Self {
                dir,
                storage,
                writer,
            }
        }

        fn claim(&self, id: MakiId) -> SessionClaim {
            SessionClaim::acquire(id, &self.storage).expect(CLAIMED)
        }

        fn reload(&self, tabs: Vec<TabLeft>) -> (Vec<OpenSession>, Vec<String>) {
            reopen_tabs(tabs, &self.writer, &self.storage, false)
        }
    }

    fn plain_tab(id: MakiId) -> TabLeft {
        TabLeft {
            id,
            cwd: CWD.into(),
            config: StartConfig::default(),
            draft: Draft::default(),
        }
    }

    /// A tab whose user changed all there is.
    fn picky_tab(id: MakiId) -> TabLeft {
        TabLeft {
            config: StartConfig {
                model: Some(STORED_SPEC.to_owned()),
                mode: Some(SessionMode::Plan {
                    path: Some(PLAN.into()),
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
            ..plain_tab(id)
        }
    }

    fn check_picky(session: &AppSession) {
        let meta = &session.meta;
        let level = StoredThinking::Effort {
            level: Effort::High,
        };
        assert_eq!((&*session.model, &*session.cwd), (STORED_SPEC, CWD));
        assert_eq!(meta.input_draft.as_deref(), Some(DRAFT));
        assert_eq!(meta.mode, Some(StoredMode::Plan));
        assert_eq!((meta.thinking, meta.thinking_explicit), (Some(level), true));
        assert_eq!(
            (meta.fast, meta.workflow, meta.yolo),
            (true, true, Some(true))
        );
        assert_eq!(meta.context_window, Some(CAP));
        assert_eq!(meta.plan_path, None, "{PLAN_GONE}");
        assert!(session.messages().is_empty());
    }

    /// No file has any of it.
    #[tokio::test]
    async fn a_blank_tab_keeps_draft_mode_and_yolo_over_a_reload() {
        let process = Process::new();
        let ids = [MakiId::generate(), MakiId::generate()];

        let (tabs, lost) = process.reload(vec![picky_tab(ids[0]), plain_tab(ids[1])]);

        assert!(lost.is_empty(), "{lost:?}");
        let sessions: Vec<_> = tabs.iter().map(|tab| &tab.session).collect();
        assert_eq!([sessions[0].id, sessions[1].id], ids);
        check_picky(sessions[0]);
        let plain = &sessions[1].meta;
        assert_eq!((plain.yolo, plain.mode), (None, None), "{OF_ANOTHER}");
        assert_eq!(plain.input_draft, None, "{OF_ANOTHER}");
    }

    /// Nothing runs by itself after a `/reload`, as after a start.
    #[tokio::test]
    async fn what_waited_stands_in_the_box_after_a_reload() {
        let process = Process::new();
        let mut stored = stored_session(CWD);
        let id = stored.id;
        let claim = process.claim(id);
        stored.save(&claim, &process.storage).expect("save");
        drop(claim);

        let (tabs, lost) = process.reload(vec![plain_tab(id)]);

        assert!(lost.is_empty(), "{lost:?}");
        let session = &tabs[0].session;
        assert_eq!((session.id, session.messages().len()), (id, 1), "{LOST}");
        assert!(session.meta.queued_messages.is_empty());
        let draft = session.meta.input_draft.as_deref().map(str::trim_end);
        assert_eq!(draft, Some(QUEUED_PROMPT));
    }

    /// As on a full disk. It still has to be written.
    #[tokio::test]
    async fn a_session_without_a_file_comes_back_after_a_reload() {
        let process = Process::new();
        let stored = stored_session(CWD);
        let id = stored.id;
        let claim = process.claim(id);
        assert!(block(&log_in(process.dir.path(), id)), "{NOT_BLOCKED}");
        process.writer.send(Arc::new(stored), claim);
        assert_eq!(process.writer.flush().await, [id], "{NOT_BLOCKED}");

        let (tabs, lost) = process.reload(vec![plain_tab(id)]);

        assert!(lost.is_empty(), "{lost:?}");
        let OpenSession {
            session,
            is_on_disk,
            ..
        } = &tabs[0];
        assert_eq!((session.id, session.messages().len()), (id, 1), "{LOST}");
        assert!(!is_on_disk);
    }

    /// Nobody holds it while the UI is away.
    #[tokio::test]
    async fn a_session_another_maki_took_says_so_after_a_reload() {
        let process = Process::new();
        let id = MakiId::generate();
        let _another_maki = process.claim(id);

        let (tabs, lost) = process.reload(vec![picky_tab(id)]);

        assert!(matches!(&*lost, [said] if said.contains(&id.to_string())));
        assert_ne!(tabs[0].session.id, id);
        check_picky(&tabs[0].session);
    }
}
