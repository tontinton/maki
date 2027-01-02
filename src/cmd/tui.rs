use std::env;
use std::io::{self, IsTerminal, Read};
use std::path::Path;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use color_eyre::Result;
use color_eyre::eyre::Context;

use maki_agent::command::{self, CustomCommand};
use maki_agent::tools::ToolRegistry;
use maki_config::project::{self, ProjectDecision, TrustAnswer, TrustMode, policy_grant};
use maki_config::{
    Config, PermissionsConfig, ProjectConfig, install_model_settings, load_env_files,
    load_permissions,
};
use maki_lua::{InitFiles, Interaction, PackPlan, PackReport, PluginHost};
use maki_providers::model::Model;
use maki_storage::{StateDir, eprintln};
use maki_ui::{OpenSession, RunOutcome};

use crate::cli::Cli;
use crate::provider_scripts;
use crate::resume::{self, Resolved};
use crate::setup;

const FALLBACK_MODEL_SPEC: &str = "anthropic/claude-sonnet-4-20250514";
const CONFIG_FALLBACK_WARNING: &str = "config reload failed, using previous config";
const MODEL_FALLBACK_WARNING: &str = "model resolution failed, keeping previous model";
const POLICY_GRANT_NOTICE: &str = "folder trusted by trust.paths pattern";

/// One generation of the app: everything torn down and rebuilt on `/reload`.
/// Dropping it joins the Lua thread via `PluginHost::drop`.
struct Stack {
    plugin_host: PluginHost,
    config: Config,
    commands: Vec<CustomCommand>,
    model: Model,
    needs_login: bool,
}

impl Stack {
    fn timeouts(&self) -> maki_providers::Timeouts {
        maki_providers::Timeouts::from(&self.config.provider)
    }
}

/// Background teardown of the previous generation. `defer` keeps the slow
/// drop (a Lua thread join, capped at 2s in `PluginHost::drop`) off the
/// `/reload` hot path. Joining on replace and on drop covers every exit
/// path, including `?` unwinds, so no VM is abandoned mid-shutdown and at
/// most one teardown is ever in flight.
#[derive(Default)]
struct Teardown(Option<JoinHandle<()>>);

impl Teardown {
    fn defer(&mut self, work: impl FnOnce() + Send + 'static) {
        self.join();
        self.0 = Some(thread::spawn(work));
    }

    fn join(&mut self) {
        if let Some(handle) = self.0.take()
            && handle.join().is_err()
        {
            tracing::warn!("background teardown panicked");
        }
    }
}

impl Drop for Teardown {
    fn drop(&mut self) {
        self.join();
    }
}

fn discover_commands(disable: bool, cwd: &Path) -> Vec<CustomCommand> {
    if disable {
        return Vec::new();
    }
    command::discover_commands(cwd)
}

/// Without its permissions, see [`with_permissions`].
fn load_config(
    plugin_host: &PluginHost,
    cli: &Cli,
    init_files: InitFiles,
    names: &super::KnownNames<'_>,
    warnings: &mut Vec<String>,
) -> Result<Config> {
    let raw_config = plugin_host
        .load_init_files(init_files, warnings)
        .context("load init.lua files")?;

    let mut config = raw_config
        .unwrap_or_default()
        .into_config(&names(plugin_host)?)
        .context("invalid config")?;
    cli.apply_tool_flags(&mut config.agent)?;
    // A turn cap would cut an interactive session short, so
    // `Cli::check_run_path_flags` already refused it outside `-p` and SDK mode.
    config.agent.max_turns = cli.max_turns;
    config.agent.max_budget_usd = cli.max_budget_usd;
    config.validate()?;
    install_model_settings(
        config.context_window,
        config.provider.model_defaults.clone(),
    );
    Ok(config)
}

/// Also says whether it fell back.
fn config_or_fallback(
    loaded: Result<Config>,
    fallback: Option<Config>,
    warnings: &mut Vec<String>,
) -> Result<(Config, bool)> {
    match (loaded, fallback) {
        (Ok(config), _) => Ok((config, false)),
        (Err(e), Some(last_good)) => {
            warnings.push(format!("{CONFIG_FALLBACK_WARNING}: {e:#}"));
            Ok((last_good, true))
        }
        (Err(e), None) => Err(e),
    }
}

/// The rules are read again for the last good config too. One the user removed since
/// would count again there, and a deny added since would not. `last_good` is what
/// counted until a `/reload`, and `None` at the start.
///
/// Whoever hears that the last good config goes on relies on its denies, so there a
/// mistake keeps them too. After any other `/reload` a removed deny has to go.
fn with_permissions(
    (mut config, fell_back): (Config, bool),
    last_good: Option<PermissionsConfig>,
    cli: &Cli,
    project_config: &ProjectConfig,
) -> Config {
    let mut read = load_permissions(project_config);
    read.is_incomplete |= fell_back && !read.faults.is_empty();
    config.permissions = match last_good {
        Some(last_good) => read.keeping_denies_of(last_good),
        None => read,
    };
    config.permissions.yolo = cli.yolo || config.always_yolo;
    config
}

/// What every generation is built from, unchanged for the life of the process.
struct Launch<'a> {
    cli: &'a Cli,
    cwd: &'a Path,
    storage: &'a StateDir,
    interaction: Interaction,
}

/// The one construction path for a generation: first startup passes
/// `fallback: None` (fail-fast); `/reload` passes the last-good config and
/// model so a broken config reopens the UI with a warning instead of exiting.
async fn build_stack(
    launch: &Launch<'_>,
    trust: &ProjectDecision,
    fallback: Option<(Config, Model)>,
) -> Result<(Stack, Vec<String>)> {
    let cli = launch.cli;
    let mut plugin_host = PluginHost::start(
        Arc::clone(ToolRegistry::global_arc()),
        launch.interaction,
        !cli.no_jit,
    )
    .context("initialize lua plugin host")?;

    let (fallback_config, fallback_model) = fallback.unzip();
    let last_permissions = fallback_config
        .as_ref()
        .map(|config| config.permissions.clone());
    let (mut config, mut warnings) = super::load_plugins(
        &mut plugin_host,
        cli.no_plugins,
        if fallback_model.is_some() {
            super::BuiltinFailure::Warn
        } else {
            super::BuiltinFailure::Fatal
        },
        launch.interaction,
        |host, names, warnings| {
            warnings.extend(trust.warning.clone());
            let loaded = load_config(
                host,
                cli,
                InitFiles::resolve(&trust.project_config, cli.no_plugins),
                names,
                warnings,
            );
            let loaded = config_or_fallback(loaded, fallback_config, warnings)?;
            let project_config = &trust.project_config;
            Ok(with_permissions(
                loaded,
                last_permissions,
                cli,
                project_config,
            ))
        },
    )
    .await?;

    let commands = discover_commands(cli.no_commands, launch.cwd);

    setup::remember_thinking(&mut config.session_defaults, launch.storage);
    let model_result =
        setup::resolve_model(cli.model.as_deref(), &config.provider, launch.storage).await;
    let (model, needs_login) = match (model_result, fallback_model) {
        (Ok((m, warning)), _) => {
            warnings.extend(warning);
            (m, false)
        }
        (Err(e), Some(last_model)) => {
            warnings.push(format!("{MODEL_FALLBACK_WARNING}: {e:#}"));
            (last_model, false)
        }
        (Err(_), None) if !cli.print => {
            let placeholder = Model::from_spec(FALLBACK_MODEL_SPEC).expect("fallback model");
            (placeholder, true)
        }
        (Err(e), None) => return Err(e),
    };

    Ok((
        Stack {
            plugin_host,
            config,
            commands,
            model,
            needs_login,
        },
        super::sanitize_warnings(&warnings),
    ))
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

fn read_initial_prompt(cli_prompt: Option<String>) -> Result<Option<String>> {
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

/// A project `.env` is loaded exactly once, when a folder that was not trusted
/// becomes trusted. Every other rebuild must leave the process env alone.
fn should_load_project_env(was_trusted: bool, now_trusted: bool) -> bool {
    !was_trusted && now_trusted
}

/// Replaces a generation's stack. The only site in the binary that loads the
/// project environment, because the ordering is the whole safety argument: the
/// old plugin host's thread must be joined before `load_env_files` touches the
/// process env, and the env must be in place before the new host reads config.
async fn rebuild(
    launch: &Launch<'_>,
    mut stack: Stack,
    teardown: &mut Teardown,
    trust: &ProjectDecision,
    was_trusted: bool,
    pack: Option<PackPlan>,
    fallback: Option<(Config, Model)>,
) -> Result<(Stack, Vec<String>, Option<PackReport>)> {
    // Shut the old host down first so nothing can repopulate the registry after
    // the clear: its senders disconnect, the watchdog aborts in-flight
    // callbacks, and only this thread issues loads.
    stack.plugin_host.begin_shutdown();
    ToolRegistry::global().clear_lua();

    let load_env = should_load_project_env(was_trusted, trust.project_config.is_trusted());
    // A package plan has to wait for the old revision leases to close, and an
    // env load may not run beside a thread that can read the env; an ordinary
    // reload does neither and drops the stack in the background.
    if pack.is_some() || load_env {
        teardown.join();
        drop(stack);
    } else {
        teardown.defer(move || drop(stack));
    }
    let pack_report = match pack {
        Some(plan) => Some(maki_lua::apply_pack_plan(plan).await),
        None => None,
    };

    if load_env {
        // This calls `std::env::set_var`. On the startup grant path nothing
        // long-lived exists yet, so the join above is the whole story. The only
        // site that reaches it with threads alive is `/trust`, a rare explicit
        // action, and only after the join: tokio's worker threads and any
        // telemetry exporter may still be parked.
        load_env_files(&trust.project_config);
    }

    let (stack, warnings) = build_stack(launch, trust, fallback).await?;
    Ok((stack, warnings, pack_report))
}

pub async fn run(mut cli: Cli, mut legacy_notice: Option<String>) -> Result<()> {
    let storage = StateDir::resolve().context("resolve data directory")?;
    maki_providers::model_registry::load(&storage);

    let cwd = env::current_dir().unwrap_or_else(|_| ".".into());

    // Only the interactive UI can answer an install confirmation or a trust
    // prompt. The other modes refuse the install with its reason and skip
    // untrusted project config with a warning, terminal or not.
    let headless = cli.print || cli.is_sdk_mode();
    let interaction = if headless {
        Interaction::None
    } else {
        Interaction::Tty
    };
    // `--trust` answers the question up front, so it holds wherever Maki runs.
    // Without it the store is the only source of an answer this early.
    let mode = if cli.trust {
        TrustMode::Session
    } else {
        TrustMode::Consult
    };
    let mut trust = project::resolve(&storage, &cwd, mode);
    load_env_files(&trust.project_config);
    let mut teardown = Teardown::default();
    let launch = Launch {
        cli: &cli,
        cwd: &cwd,
        storage: &storage,
        interaction,
    };
    let (mut stack, mut startup_warnings) = build_stack(&launch, &trust, None).await?;

    // The card owns the terminal, so it is drawn before logging, telemetry and
    // the panic hook claim it, and while the process is still single-threaded.
    // Every mode settles the question here, so a policy grant reaches `-p` and
    // the SDK exactly as it reaches the UI; only the card is TUI-only.
    let can_ask = !headless && io::stdin().is_terminal() && io::stderr().is_terminal();
    // Declared before the early returns so a policy grant can name its pattern
    // in the UI's first frame. A headless run returns before the UI exists and
    // drops it; its grant is already visible through `maki trust list`.
    let mut notice = None;
    let answer = match policy_grant(&trust.state, &stack.config.trust) {
        Some(pattern) => {
            notice = Some(format!("{POLICY_GRANT_NOTICE} {pattern}"));
            Some(TrustAnswer::Trust)
        }
        // `prompt = false` silences the card only: a `paths` match is an
        // answer given in advance, not a prompt.
        None => trust
            .state
            .unanswered()
            .filter(|_| can_ask && stack.config.trust.prompt)
            .map(maki_ui::ask_trust),
    };
    match answer {
        Some(answer) => {
            let was_trusted = trust.project_config.is_trusted();
            trust = project::apply_answer(&storage, trust, answer);
            if should_load_project_env(was_trusted, trust.project_config.is_trusted()) {
                // The untrusted build's warnings describe a config this run no
                // longer uses, and `build_stack` reports `trust.warning` itself.
                (stack, startup_warnings, _) = rebuild(
                    &launch,
                    stack,
                    &mut teardown,
                    &trust,
                    was_trusted,
                    None,
                    None,
                )
                .await?;
            } else {
                startup_warnings.extend(trust.warning.clone());
            }
        }
        // A run that cannot ask says so instead of silently dropping the files.
        None => startup_warnings.extend(trust.state.restricted_warning()),
    }

    setup::init_logging(&stack.config.storage, trust.project_config.config_root());
    setup::init_telemetry(&stack.config.telemetry);
    setup::install_panic_log_hook();
    setup::warn_ignored_provider_fields();

    // Discovery runs before logging is initialized, so a package problem has
    // no log to reach either. The TUI shows these in its first generation; a
    // mode that never opens the UI has to report them here or a broken
    // package fails in complete silence.
    if cli.is_sdk_mode() || cli.print {
        for warning in startup_warnings
            .iter()
            .chain(&stack.config.permissions.faults)
            .chain(&provider_scripts::startup_warning())
        {
            eprintln!("warning: {warning}");
        }
    }

    // Resolved before the modes diverge, so `--print`, the SDK and the UI
    // cannot pick different sessions, different ids or a different cwd to look
    // in, and all three report the same start to telemetry.
    let cwd_str = cwd.to_string_lossy().into_owned();
    let resolved = resume::resolve(&cli, &cwd_str, &storage)?;
    setup::report_session_start(resolved.start_type, Some(&resolved.id));

    if cli.is_sdk_mode() {
        let prompt_slots = stack
            .plugin_host
            .event_handle()
            .collect_prompt_slots(Some(resolved.id.as_str()))
            .await;
        let (resumed, claim) = resolved.into_resumed();
        let timeouts = stack.timeouts();
        let interrupt = crate::sdk_mode::run(crate::sdk_mode::SdkParams {
            cli,
            resumed,
            claim,
            model: stack.model,
            config: stack.config.agent,
            permissions_config: stack.config.permissions,
            timeouts,
            state_dir: storage.clone(),
            prompt_slots,
            defaults: stack.config.session_defaults,
            model_policy: Arc::new(stack.config.provider.model_policy.clone()),
            plugin_rules: stack.plugin_host.plugin_rules(),
            lua_handle: stack.plugin_host.event_handle(),
            project_config: trust.project_config.clone(),
        })
        .await
        .context("run sdk mode")?;
        drop(stack.plugin_host);
        teardown.join();
        interrupt.exit_if_caught().await;
        return Ok(());
    }

    if cli.print {
        let (resumed, claim) = resolved.into_resumed();
        let timeouts = stack.timeouts();
        let background_wait = cli.background_wait();
        let host_prompt = cli.host_prompt();
        let finished = crate::print::run(crate::print::PrintParams {
            model: stack.model,
            prompt: cli.initial_prompt,
            image_paths: cli.images,
            format: cli.output_format,
            verbose: cli.verbose,
            config: stack.config.agent,
            permissions_config: stack.config.permissions,
            timeouts,
            state_dir: storage.clone(),
            lua_handle: stack.plugin_host.event_handle(),
            defaults: stack.config.session_defaults,
            model_policy: Arc::new(stack.config.provider.model_policy.clone()),
            plugin_rules: stack.plugin_host.plugin_rules(),
            project_config: trust.project_config.clone(),
            host_prompt,
            resumed,
            claim,
            background_wait,
        })
        .await
        .context("run print mode")?;
        drop(stack.plugin_host);
        teardown.join();
        finished.exit_if_failed().await;
        return Ok(());
    }

    let mut tabs = vec![open_tab(
        resolved,
        &stack.model.spec(),
        cli.model.is_some(),
        cli.exit_on_done,
        &cwd_str,
    )];
    let mut focused = 0;
    let mut handed_over = Vec::new();
    let mut warnings = startup_warnings;
    let mut initial_prompt = read_initial_prompt(cli.initial_prompt.take())?;
    let mut pick_session = matches!(cli.resume, Some(None));
    let launch = Launch {
        cli: &cli,
        cwd: &cwd,
        storage: &storage,
        interaction,
    };

    loop {
        for OpenSession { session, .. } in &mut tabs {
            // Seeding is idempotent apart from a level the user picked, and
            // `seed` leaves that alone, so a tab that has not spoken yet can be
            // seeded on every pass without a set of the ones already done.
            if session.messages().is_empty() {
                stack
                    .config
                    .session_defaults
                    .seed(&mut session.meta, &session.model);
            }
        }

        let outcome = maki_ui::run(
            maki_ui::EventLoopParams {
                // The startup default only (`--model`, then last-used, then
                // config). It seeds `ModelSlots` and catches a session whose
                // model will not resolve. Otherwise each tab runs on its own
                // recorded spec.
                model: stack.model.clone(),
                needs_login: stack.needs_login,
                commands: std::mem::take(&mut stack.commands),
                sessions: std::mem::take(&mut tabs),
                focused,
                startup_warnings: std::mem::take(&mut warnings),
                startup_notice: notice.take(),
                // The scripts are read per run: plugins have just (re)loaded,
                // and a script one of them now replaces is no longer worth a
                // word. An alert, not a status-bar flash: all of them say where
                // the user's files are, and a 1.5s flash is too short to read.
                startup_alert: [legacy_notice.take(), provider_scripts::startup_warning()]
                    .into_iter()
                    .flatten()
                    .chain(stack.config.permissions.faults.iter().cloned())
                    .reduce(|shown, next| format!("{shown}\n\n{next}")),
                pick_session: std::mem::take(&mut pick_session),
                storage: storage.clone(),
                config: stack.config.agent.clone(),
                ui_config: stack.config.ui.clone(),
                session_defaults: stack.config.session_defaults,
                input_history_size: stack.config.storage.input_history_size,
                max_log_bytes: stack.config.storage.max_log_bytes,
                permissions: Arc::new(maki_agent::permissions::PermissionManager::new(
                    stack.config.permissions.clone(),
                    cwd.clone(),
                    trust.project_config.clone(),
                    stack.plugin_host.plugin_rules(),
                )),
                timeouts: stack.timeouts(),
                exit_on_done: cli.exit_on_done,
                background_wait: cli.background_wait(),
                lua_command_reader: stack.plugin_host.command_reader(),
                keymap_reader: stack.plugin_host.keymap_reader(),
                hint_reader: stack.plugin_host.hint_reader(),
                input_rules_reader: stack.plugin_host.input_rules_reader(),
                ui_action_rx: stack
                    .plugin_host
                    .take_ui_action_rx()
                    .expect("the UI takes the plugin action queue once"),
                ui_waker: stack.plugin_host.ui_waker(),
                lua_event_handle: stack.plugin_host.event_handle(),
                model_policy: Arc::new(stack.config.provider.model_policy.clone()),
                project_config: trust.project_config.clone(),
                trust: trust.state.clone(),
                handed_over: std::mem::take(&mut handed_over),
                host_prompt: cli.host_prompt(),
            },
            initial_prompt.take(),
        )
        .await
        .context("run UI")?;

        match outcome {
            RunOutcome::Exit { session_id, code } => {
                if let Some(session_id) = session_id {
                    let argv0 = env::args_os().next().unwrap_or_default();
                    eprintln!(
                        "Resume session:\n\n  {} -r {session_id}",
                        argv0.to_string_lossy()
                    );
                }
                let started = Instant::now();
                drop(stack);
                let stack_ms = started.elapsed().as_millis() as u64;
                teardown.join();
                tracing::info!(
                    stack_ms,
                    teardown_ms = started.elapsed().as_millis() as u64 - stack_ms,
                    "plugin host and teardown joined"
                );
                if code != 0 {
                    crate::exit(code).await;
                }
                return Ok(());
            }
            RunOutcome::Reload {
                tabs: reloaded,
                focused: f,
                pack,
                mailboxes,
            } => {
                // Held across the rebuild: a result no run drained yet lives
                // only there.
                handed_over = mailboxes;
                let started = Instant::now();
                let last_good = (stack.config.clone(), stack.model.clone());
                let was_trusted = trust.project_config.is_trusted();
                // Re-read the store: a `/trust` grant, or a `maki trust add`
                // run in another terminal, only takes effect from here.
                trust = project::resolve(&storage, &cwd, mode);
                let (new_stack, new_warnings, pack_report) = rebuild(
                    &launch,
                    stack,
                    &mut teardown,
                    &trust,
                    was_trusted,
                    pack,
                    Some(last_good),
                )
                .await?;
                tabs = reloaded;
                if tabs.is_empty() {
                    let replacement = Resolved::fresh(&storage);
                    setup::report_session_start(replacement.start_type, Some(&replacement.id));
                    tabs.push(replacement.into_session(&new_stack.model.spec(), &cwd_str));
                }
                stack = new_stack;
                if let Some(report) = pack_report {
                    notice = report.changed().then(|| report.summary());
                    warnings = super::sanitize_warnings(&report.failures);
                }
                warnings.extend(new_warnings);
                focused = f.min(tabs.len() - 1);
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
    use color_eyre::eyre::eyre;
    use maki_agent::tools::ToolRegistry;
    use maki_config::{DefaultEffect, Effect, PROJECT_DIR, PermissionRule, RawConfig, ToolKey};
    use maki_providers::Message;
    use maki_providers::test_support::isolated_home;
    use maki_storage::id::MakiId;
    use maki_storage::paths;
    use maki_storage::sessions::SessionClaim;
    use maki_ui::AppSession;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tempfile::tempdir;
    use test_case::test_case;

    const STARTUP_SPEC: &str = "anthropic/claude-sonnet-4-5";
    const STORED_SPEC: &str = "zai/glm-4.6";
    const CWD: &str = "/project";
    const STORED_MESSAGE: &str = "the turn the stored session already had";
    const QUEUED_PROMPT: &str = "the prompt it never got to";

    fn no_names(_: &PluginHost) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    #[test_case(false, false, false ; "untrusted reload leaves the env alone")]
    #[test_case(true, true, false ; "ordinary reload of a trusted folder does not reload the env")]
    #[test_case(true, false, false ; "a revoked folder does not reload the env")]
    #[test_case(false, true, true ; "a fresh grant loads the project env")]
    fn project_env_loads_only_on_the_grant(was_trusted: bool, now_trusted: bool, expected: bool) {
        assert_eq!(should_load_project_env(was_trusted, now_trusted), expected);
    }

    /// `second_saw_first` requires both joins: `defer` joining the first
    /// closure before spawning the second, and `Drop` joining the second
    /// before the assert reads the flag.
    #[test]
    fn teardown_defer_joins_previous_and_drop_joins_last() {
        let first_done = Arc::new(AtomicBool::new(false));
        let second_saw_first = Arc::new(AtomicBool::new(false));
        let mut teardown = Teardown::default();

        let set = Arc::clone(&first_done);
        teardown.defer(move || set.store(true, Ordering::Release));

        let read = Arc::clone(&first_done);
        let record = Arc::clone(&second_saw_first);
        teardown.defer(move || record.store(read.load(Ordering::Acquire), Ordering::Release));

        drop(teardown);
        assert!(second_saw_first.load(Ordering::Acquire));
    }

    #[test]
    fn teardown_swallows_panic_and_keeps_working() {
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));

        let after_panic_ran = Arc::new(AtomicBool::new(false));
        let mut teardown = Teardown::default();
        teardown.defer(|| panic!("intentional"));
        let set = Arc::clone(&after_panic_ran);
        teardown.defer(move || set.store(true, Ordering::Release));
        drop(teardown);

        std::panic::set_hook(prev_hook);
        assert!(after_panic_ran.load(Ordering::Acquire));
    }

    fn test_config() -> Config {
        RawConfig::default()
            .into_config(&[])
            .expect("default config")
    }

    #[test]
    fn broken_config_with_fallback_uses_last_good_and_warns() {
        let mut last_good = test_config();
        last_good.session_defaults.fast = true;
        let mut warnings = Vec::new();

        let (config, fell_back) =
            config_or_fallback(Err(eyre!("boom")), Some(last_good), &mut warnings)
                .expect("fallback config");

        assert!(fell_back);
        assert!(config.session_defaults.fast);
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].starts_with(CONFIG_FALLBACK_WARNING),
            "{warnings:?}"
        );
        assert!(warnings[0].contains("boom"), "{warnings:?}");
    }

    /// The config is a new one here, as after a `/reload` with an `init.lua` that loads.
    /// A file that cannot be read now does not say that its denies are gone. Nor does a
    /// mistake while the last good config goes on.
    #[test_case(false, "[bash]\ndeny = [\"rm *\"]\n", &[(Effect::Deny, "rm *")] ; "the_file_of_now_counts")]
    #[test_case(false, "", &[] ; "a_removed_rule_is_gone")]
    #[test_case(false, "[bash\n", &[(Effect::Deny, "mv *")] ; "a_broken_file_takes_no_deny_away")]
    #[test_case(false, "[bash]\ndeny = 5\n", &[] ; "a_mistake_keeps_no_removed_deny")]
    #[test_case(true, "", &[] ; "a_removed_rule_is_gone_from_the_last_good_config")]
    #[test_case(true, "[bash]\ndeny = 5\n", &[(Effect::Deny, "mv *")] ; "a_wrong_value_beside_a_broken_init_lua")]
    #[test_case(true, "[bash]\ndenny = [\"mv *\"]\n", &[(Effect::Deny, "mv *")] ; "a_misspelled_key_beside_a_broken_init_lua")]
    fn a_reload_goes_by_the_rules_of_now(
        fell_back: bool,
        content: &str,
        expected: &[(Effect, &str)],
    ) {
        let dir = tempdir().expect("tempdir");
        let maki_dir = dir.path().join(PROJECT_DIR);
        fs::create_dir_all(&maki_dir).expect("mkdir .maki");
        fs::write(maki_dir.join("permissions.toml"), content).expect("write permissions");
        let project = project::resolve_noninteractive(dir.path(), TrustMode::Session);
        let mut last_good = PermissionsConfig::default();
        let old = [(Effect::Allow, "git *"), (Effect::Deny, "mv *")];
        let old = old.map(|(effect, scope)| PermissionRule {
            tool: ToolKey::native("bash"),
            scope: Some(scope.to_owned()),
            effect,
        });
        last_good.rules = old.to_vec();

        let cli = Cli::parse_from(["maki", "--yolo"]);
        let config = with_permissions(
            (test_config(), fell_back),
            Some(last_good),
            &cli,
            &project.project_config,
        );

        let rules = config.permissions.rules.iter();
        let rules = rules.map(|rule| (rule.effect, rule.scope.as_deref().unwrap_or_default()));
        assert_eq!(rules.collect::<Vec<_>>(), expected);
        assert!(config.permissions.yolo);
    }

    /// Nothing counted before, so the file of a repository that does not parse must not
    /// make `maki -p` refuse what the user allows for all.
    #[test]
    fn a_broken_file_at_the_start_leaves_the_default_alone() {
        const FILE: &str = "permissions.toml";
        let home = isolated_home();
        let global = paths::config_dir().expect("config dir");
        let maki_dir = home.path().join("repo").join(PROJECT_DIR);
        for (dir, content) in [(&global, "default = \"allow\"\n"), (&maki_dir, "[bash\n")] {
            fs::create_dir_all(dir).expect("mkdir");
            fs::write(dir.join(FILE), content).expect("write permissions");
        }
        let project =
            project::resolve_noninteractive(&home.path().join("repo"), TrustMode::Session);

        let cli = Cli::parse_from(["maki"]);
        let loaded = (test_config(), false);
        let config = with_permissions(loaded, None, &cli, &project.project_config);

        assert_eq!(config.permissions.default, DefaultEffect::Allow);
        assert_eq!(config.permissions.faults.len(), 1);
    }

    #[test]
    fn broken_config_without_fallback_is_fatal() {
        let mut warnings = Vec::new();
        let err = match config_or_fallback(Err(eyre!("boom")), None, &mut warnings) {
            Err(e) => e,
            Ok(_) => panic!("expected error without fallback"),
        };
        assert!(err.to_string().contains("boom"));
        assert!(warnings.is_empty());
    }

    /// `--no-plugins` keeps the Lua host live (tools + default keymap
    /// still load) but skips user `init.lua`, so a broken project
    /// `init.lua` must not be executed in that mode.
    #[test]
    fn no_plugins_skips_broken_init_lua_but_keeps_host_alive() {
        let dir = tempdir().expect("tempdir");
        let maki_dir: PathBuf = dir.path().join(".maki");
        fs::create_dir_all(&maki_dir).expect("mkdir .maki");
        fs::write(
            maki_dir.join("init.lua"),
            "error('broken init lua must not run')",
        )
        .expect("write init.lua");

        let cli = Cli::parse_from(["maki", "--no-plugins"]);
        assert!(cli.no_plugins);

        let mut plugin_host = PluginHost::new(Arc::new(ToolRegistry::new()))
            .expect("live host boots under --no-plugins");

        let config = load_config(
            &plugin_host,
            &cli,
            InitFiles::Disabled,
            &no_names,
            &mut Vec::new(),
        )
        .expect("no-plugins must skip the broken init.lua and still load defaults");
        assert!(
            !config.plugins.names.is_empty(),
            "default builtin plugins must still be enabled under --no-plugins"
        );

        plugin_host
            .load_builtins(&config.plugins)
            .expect("builtins load on the live host under --no-plugins");

        plugin_host.begin_shutdown();
    }

    /// Negative control for the test above: without `--no-plugins`, the
    /// same broken `init.lua` must surface as an error so the skip path
    /// cannot silently regress into a tautology.
    #[test]
    fn broken_init_lua_errors_without_no_plugins() {
        let dir = tempdir().expect("tempdir");
        let maki_dir: PathBuf = dir.path().join(".maki");
        fs::create_dir_all(&maki_dir).expect("mkdir .maki");
        fs::write(
            maki_dir.join("init.lua"),
            "error('broken init lua must not run')",
        )
        .expect("write init.lua");

        let cli = Cli::parse_from(["maki"]);
        assert!(!cli.no_plugins);

        let mut plugin_host =
            PluginHost::new(Arc::new(ToolRegistry::new())).expect("live host boots");

        match load_config(
            &plugin_host,
            &cli,
            InitFiles::GlobalAndProject(maki_dir.join("init.lua")),
            &no_names,
            &mut Vec::new(),
        ) {
            Err(_) => {}
            Ok(_) => panic!("broken init.lua must error without --no-plugins"),
        }

        plugin_host.begin_shutdown();
    }

    fn resumed_session(explicit_model: bool, exit_on_done: bool) -> (MakiId, AppSession) {
        let dir = tempdir().expect("tempdir");
        let storage = StateDir::from_path(dir.path().join("state"));
        let cwd = dir.path().to_string_lossy().into_owned();
        let mut stored = AppSession::new(STORED_SPEC, &cwd);
        stored.push_message(Message::user(STORED_MESSAGE.to_owned()));
        stored.meta.queued_messages = vec![QUEUED_PROMPT.to_owned()];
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
        let resolved = Resolved::fresh(&storage);
        let id = resolved.id.id();
        let session = open_tab(resolved, STARTUP_SPEC, false, false, CWD).session;

        assert_eq!(session.id, id);
        assert!(session.messages().is_empty());
        assert_eq!(session.model, STARTUP_SPEC);
    }
}
